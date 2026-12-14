//! `keel restore` — generate a self-contained `RESTORE.sh` for one backup day.
//!
//! The generated script is the deliverable that actually gets run: on a live
//! USB image, with no keel and no internet. It wipes the chosen disk,
//! recreates the captured GPT layout (original partition GUIDs via `sfdisk`),
//! rebuilds the filesystems with their original labels and UUIDs, restores
//! the captured content (btrfs stream / squashfs / tar), puts back the
//! credentials snapshot, replays the EFI NVRAM boot entries, and does the
//! chroot post-provisioning (initramfs + boot config — distro-aware; SELinux relabel).
//!
//! Everything the script needs is read from the day dir at *generation* time
//! and inlined (the sfdisk layout as a heredoc, the partition table as
//! literal `mkfs_one` calls), so the result is one portable bash file that
//! only needs stock live-image tools (plus the optional `tools-portable`
//! bundle, per the standing offline requirement).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

// ---------------------------------------------------------------------------
// Read model for manifest.yaml (keel/2) and the gpt info sidecar.
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct MMethod {
    engine: String,
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    stream_rel: Option<String>,
    #[serde(default)]
    extra: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Deserialize)]
struct MFsMember {
    device: String,
    #[serde(default)]
    serial: Option<String>,
}

/// The manifest's stable filesystem identity (keel/3 `fs:` block).
#[derive(Debug, Clone, Deserialize)]
struct MFsIdentity {
    fstype: String,
    uuid: String,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    members: Vec<MFsMember>,
    #[serde(default)]
    data_raid: Option<String>,
    #[serde(default)]
    meta_raid: Option<String>,
}

#[derive(Debug, Deserialize)]
struct MSource {
    name: String,
    source: String,
    category: String,
    /// keel/3: source kind (`gpt`, `efi`, `creds`, `tree`, …). keel/2
    /// manifests lack it (default "") — the legacy lookup then falls back to
    /// the engine name in the method entries.
    #[serde(default)]
    kind: String,
    /// keel/3: stable filesystem identity of the source. keel/2 manifests
    /// lack it (default None).
    #[serde(default)]
    fs: Option<MFsIdentity>,
    /// keel/3: subvolume the source lives in, relative to the FS top
    /// (`root`, `home`, …); None = top-level or non-btrfs. keel/2 lacks it.
    #[serde(default)]
    subvol: Option<String>,
    methods: Vec<MMethod>,
}

#[derive(Debug, Deserialize)]
struct MManifest {
    host: String,
    completed_utc: String,
    #[serde(default)]
    complete: bool,
    entries: Vec<MSource>,
}

#[derive(Debug, Deserialize)]
struct InfoPart {
    num: u32,
    #[serde(default)]
    uuid: Option<String>,
    #[serde(default)]
    fstype: String,
    #[serde(default)]
    role: String,
}

#[derive(Debug, Deserialize)]
struct PartitionInfo {
    disk: String,
    #[serde(default)]
    size_bytes: Option<u64>,
    partitions: Vec<InfoPart>,
}

/// First successful method with artifacts for `engine` (keel/2 manifests,
/// where gpt/efi/creds were engine names; in keel/3 the engines are the
/// packagers — use `find_kind` for the source kind).
fn find_method<'a>(entries: &'a [MSource], engine: &str) -> Option<(&'a MSource, &'a MMethod)> {
    for s in entries {
        for m in &s.methods {
            if m.ok && m.engine == engine && m.stream_rel.is_some() {
                return Some((s, m));
            }
        }
    }
    None
}

/// First source entry of `kind` with at least one successful method (keel/3).
fn find_kind<'a>(entries: &'a [MSource], kind: &str) -> Option<&'a MSource> {
    entries
        .iter()
        .find(|s| s.kind == kind && s.methods.iter().any(|m| m.ok))
}

/// Capture dir (day-dir relative) recorded on any successful method's extras.
fn capture_rel_of(s: &MSource) -> Option<String> {
    s.methods
        .iter()
        .find(|m| m.ok)
        .and_then(|m| m.extra.get("capture_rel").cloned())
}

/// (engine, artifact-rel) of the first successful packaged method.
fn first_ok_artifact(s: &MSource) -> Option<(String, String)> {
    s.methods
        .iter()
        .find(|m| m.ok && m.stream_rel.is_some())
        .map(|m| (m.engine.clone(), m.stream_rel.clone().unwrap()))
}

/// (engine, artifact-rel) of the first successful method whose engine is in
/// `engines` — checked in *priority order*, so `[squashfs, tar]` in the
/// manifest still yields tar when both succeeded.
fn pick_artifact(s: &MSource, engines: &[&str]) -> Option<(String, String)> {
    for e in engines {
        if let Some(m) = s
            .methods
            .iter()
            .find(|m| m.ok && m.stream_rel.is_some() && m.engine == *e)
        {
            return Some((m.engine.clone(), m.stream_rel.clone().unwrap()));
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Aux-source placement planning (step 7): where does each captured tree
// source go on a scratch restore?
// ---------------------------------------------------------------------------

/// What the generated RESTORE.sh should do with one captured tree source
/// beyond the OS root itself (which `generate` handles separately).
#[derive(Debug, Clone, PartialEq)]
pub enum AuxPlan {
    /// Same filesystem as the OS root, single-level subvolume → receive the
    /// stream on the OS disk and rename the received subvolume to `subvol`
    /// (fstab mounts it by that name; a stream left under the snapshot's
    /// name silently breaks the first boot).
    IntoRoot {
        name: String,
        source: String,
        artifact: String,
        subvol: String,
    },
    /// Same filesystem as the OS root, but the day has no btrfs stream —
    /// only a packaged artifact (TODO #19). The script creates the
    /// subvolume on the OS disk and unpacks the archive into it, so a
    /// squashfs/tar-only capture is still placed fully automatically.
    IntoRootPackaged {
        name: String,
        source: String,
        artifact: String,
        /// Packager of the artifact: `tar` or `squashfs`.
        engine: String,
        subvol: String,
    },
    /// Different filesystem → build a fresh FS on user-selected target
    /// disk(s) (`--fs-disk <name>=/dev/…`, one per member), recreate the
    /// captured RAID profile, stamp the captured UUID, receive the stream.
    /// A top-level capture (subvol None) is flattened so the FS top holds
    /// the data — fstab mounts subvol=/ by default.
    FreshFs {
        name: String,
        source: String,
        artifact: String,
        uuid: String,
        fstype: String,
        label: Option<String>,
        members: usize,
        data_raid: Option<String>,
        meta_raid: Option<String>,
        /// Captured subvolume name (None = top-level capture → flatten).
        subvol: Option<String>,
        /// TODO #19: when the day has no btrfs stream, this carries the
        /// packaged engine (`tar`/`squashfs`) of `artifact` — the script
        /// creates the subvolume (or unpacks straight in, top-level) and
        /// unpacks the archive instead of receiving a stream.
        packaged: Option<String>,
    },
    /// Same filesystem as the OS root, non-btrfs (ext4/xfs directory tree):
    /// the tree belongs inside the restored root, not on its own disk — the
    /// whole-tree archive is unpacked into `$MROOT/<target>` after the OS
    /// restore (`target` = source path without the leading `/`).
    IntoRootFs {
        name: String,
        source: String,
        artifact: String,
        /// Packager of the artifact: `tar` or `squashfs`.
        engine: String,
        fstype: String,
        /// Path relative to `$MROOT` (e.g. `/srv` → `srv`).
        target: String,
    },
    /// Separate non-btrfs filesystem (ext4/xfs) → build a fresh single-device
    /// FS on a user-selected target disk (`--fs-disk <name>=/dev/…`), stamp
    /// the captured UUID + label, then unpack the tar (or unsquashfs) artifact
    /// into it. The tree capture is whole-tree (tar from the mount root), so
    /// no flattening/renaming is needed — the archive unpacks straight in.
    FreshGeneric {
        name: String,
        source: String,
        artifact: String,
        /// Packager of the artifact: `tar` or `squashfs`.
        engine: String,
        fstype: String,
        uuid: String,
        label: Option<String>,
    },
    /// Cannot be placed automatically — the script prints a manual hint.
    Manual {
        name: String,
        source: String,
        reason: String,
    },
}

/// Classify every capturable tree source (other than the OS root and the
/// /boot* trees, which `generate` handles) into a restore placement.
///
/// `root_uuid` is the filesystem UUID of the OS-root entry's `fs` identity
/// (None on keel/2 manifests or when resolution failed) — it is what tells
/// a same-fs subvolume (rename in place) from a separate filesystem (fresh
/// target disks).
pub fn plan_aux(entries: &[MSource], root_uuid: Option<&str>) -> Vec<AuxPlan> {
    let mut out = Vec::new();
    for s in entries {
        // bare-metal kinds and the OS/boot trees have their own sections
        if matches!(s.kind.as_str(), "gpt" | "efi" | "creds") {
            continue;
        }
        if s.source == "/" || s.source.starts_with("/boot") {
            continue;
        }
        // keel/2 manifests have kind "" — fall back to "has a packager".
        let is_tree = s.kind == "tree"
            || (s.kind.is_empty()
                && s.methods
                    .iter()
                    .any(|m| matches!(m.engine.as_str(), "btrfs-send" | "tar" | "squashfs")));
        if !is_tree {
            continue;
        }

        let fs = match &s.fs {
            Some(f) => f,
            None => {
                out.push(AuxPlan::Manual {
                    name: s.name.clone(),
                    source: s.source.clone(),
                    reason: "no filesystem identity in the manifest (keel/2 day?) — place the stream manually".into(),
                });
                continue;
            }
        };

        // A btrfs subvolume name can never be empty, so `Some("")` / whitespace
        // is a data error meaning "top-level / unknown". Normalize to None so we
        // never emit an empty `subvol=` mount option or an empty rename target.
        let subvol = s.subvol.as_deref().map(str::trim).filter(|v| !v.is_empty());

        if fs.fstype == "btrfs" {
            // The btrfs planner places btrfs streams; a packaged-only day
            // (squashfs/tar, TODO #19) is still auto-placeable — the
            // subvolume gets created and the archive unpacked into it.
            // Borg-only (and other non-packaged) sources get a manual hint.
            let packaged = pick_artifact(s, &["squashfs", "tar"]);
            let (artifact, pack_engine) = match pick_artifact(s, &["btrfs-send"]) {
                Some((_, a)) => (a, None),
                None => match &packaged {
                    Some((e, a)) => (a.clone(), Some(e.clone())),
                    None => {
                        let reason = if s.methods.iter().any(|m| m.ok && m.engine == "borg") {
                            "only a borg archive — offsite by design; extract it from the repo manually (borg extract <repo>::<archive>)".to_string()
                        } else if s.methods.iter().any(|m| m.ok) {
                            let found: Vec<&str> = s.methods.iter().filter(|m| m.ok).map(|m| m.engine.as_str()).collect();
                            format!("btrfs source but this day only has {} artifact(s) — re-capture with a btrfs stream, or place {} manually", found.join(", "), found.join(", "))
                        } else {
                            "no successful method produced a restorable artifact".to_string()
                        };
                        out.push(AuxPlan::Manual { name: s.name.clone(), source: s.source.clone(), reason });
                        continue;
                    }
                },
            };
            let root_uuid = match root_uuid {
                Some(u) => u,
                None => {
                    out.push(AuxPlan::Manual {
                        name: s.name.clone(),
                        source: s.source.clone(),
                        reason: "no root filesystem UUID in the manifest — cannot tell same-fs subvolume from separate filesystem".into(),
                    });
                    continue;
                }
            };

            if fs.uuid == root_uuid {
                // Same filesystem as the OS root: a named single-level subvolume
                // can be renamed into place after receiving (or, for a
                // packaged-only day, created + unpacked into — TODO #19).
                match subvol {
                    Some(sv) if !sv.contains('/') => {
                        if let Some(eng) = pack_engine {
                            out.push(AuxPlan::IntoRootPackaged {
                                name: s.name.clone(),
                                source: s.source.clone(),
                                artifact,
                                engine: eng,
                                subvol: sv.to_string(),
                            });
                        } else {
                            out.push(AuxPlan::IntoRoot {
                                name: s.name.clone(),
                                source: s.source.clone(),
                                artifact,
                                subvol: sv.to_string(),
                            });
                        }
                    }
                    Some(sv) => out.push(AuxPlan::Manual {
                        name: s.name.clone(),
                        source: s.source.clone(),
                        reason: format!("nested subvolume path '{sv}' — create the subvolume chain manually after receiving"),
                    }),
                    None => out.push(AuxPlan::Manual {
                        name: s.name.clone(),
                        source: s.source.clone(),
                        reason: "top-level capture on the OS filesystem — its content is already part of the rootfs stream".into(),
                    }),
                }
            } else {
                // Separate filesystem → fresh target disks, captured UUID stamped.
                let members = fs.members.len().max(1);
                out.push(AuxPlan::FreshFs {
                    name: s.name.clone(),
                    source: s.source.clone(),
                    artifact,
                    uuid: fs.uuid.clone(),
                    fstype: fs.fstype.clone(),
                    label: fs.label.clone(),
                    members,
                    data_raid: fs.data_raid.clone(),
                    meta_raid: fs.meta_raid.clone(),
                    subvol: subvol.map(|v| v.to_string()),
                    packaged: pack_engine,
                });
            }
        } else if matches!(fs.fstype.as_str(), "ext4" | "xfs") {
            // Separate single-device ext4/xfs → fresh target disk, UUID +
            // label stamped, tar/squashfs artifact unpacked straight in.
            let (engine, artifact) = match pick_artifact(s, &["tar", "squashfs"]) {
                Some(pair) => pair,
                None => {
                    let reason = if s.methods.iter().any(|m| m.ok && m.engine == "borg") {
                        "only a borg archive — offsite by design; extract it from the repo manually (borg extract <repo>::<archive>)".to_string()
                    } else if s.methods.iter().any(|m| m.ok) {
                        let found: Vec<&str> = s.methods.iter().filter(|m| m.ok).map(|m| m.engine.as_str()).collect();
                        format!("{} filesystem — restore needs a tar/squashfs archive, this day only has: {}", fs.fstype, found.join(", "))
                    } else {
                        format!("{} filesystem — no successful method produced a restorable artifact", fs.fstype)
                    };
                    out.push(AuxPlan::Manual { name: s.name.clone(), source: s.source.clone(), reason });
                    continue;
                }
            };
            // Same filesystem as the OS root: the tree belongs inside the
            // restored root, not on its own disk — unpack the whole-tree
            // archive into $MROOT<source> after the OS restore.
            if let Some(ru) = root_uuid {
                if fs.uuid == ru {
                    out.push(AuxPlan::IntoRootFs {
                        name: s.name.clone(),
                        source: s.source.clone(),
                        artifact,
                        engine,
                        fstype: fs.fstype.clone(),
                        target: s.source.trim_start_matches('/').to_string(),
                    });
                    continue;
                }
            }
            // ext4/xfs are single-device; >1 member means a stacked array
            // (mdraid/LVM/zpool) under the FS — assembly is out of scope.
            if fs.members.len() != 1 {
                out.push(AuxPlan::Manual {
                    name: s.name.clone(),
                    source: s.source.clone(),
                    reason: format!("{} devices under a {} filesystem — a stacked array (mdraid/LVM/zpool); assemble it manually, then re-run restore with --fs-disk {}=<assembled device>", fs.members.len(), fs.fstype, s.name),
                });
                continue;
            }
            out.push(AuxPlan::FreshGeneric {
                name: s.name.clone(),
                source: s.source.clone(),
                artifact,
                engine,
                fstype: fs.fstype.clone(),
                uuid: fs.uuid.clone(),
                label: fs.label.clone(),
            });
        } else {
            // zfs / f2fs / ufs / … — no generator yet; give the exact manual
            // path (create + mount the FS on the target, then unpack).
            let reason = match pick_artifact(s, &["tar", "squashfs"]) {
                Some((eng, a)) => format!(
                    "{} filesystem — no automatic generator; on the target create/mount the {} filesystem, then unpack {a} ({eng}) into it",
                    fs.fstype, fs.fstype
                ),
                None => {
                    if s.methods.iter().any(|m| m.ok && m.engine == "borg") {
                        "only a borg archive — offsite by design; extract it from the repo manually (borg extract <repo>::<archive>)".to_string()
                    } else {
                        format!("{} filesystem — no successful method produced a restorable artifact", fs.fstype)
                    }
                }
            };
            out.push(AuxPlan::Manual { name: s.name.clone(), source: s.source.clone(), reason });
        }
    }
    out
}

/// Unpack a packaged artifact into `tmp` (tar / btrfs-stream / squashfs).
/// Borg archives are offsite by design — the generator refuses them with a
/// clear message instead.
fn unpack_artifact(engine: &str, art: &Path, tmp: &Path) -> Result<()> {
    std::fs::create_dir_all(tmp)
        .with_context(|| format!("creating {}", tmp.display()))?;
    let a = art.to_string_lossy().to_string();
    let t = tmp.to_string_lossy().to_string();
    let sh = match engine {
        "tar" => format!("zstd -dc \"{a}\" | tar -x -C \"{t}\""),
        "btrfs-send" => format!("zstd -dc \"{a}\" | btrfs receive \"{t}\""),
        "squashfs" => format!("unsquashfs -d \"{t}\" \"{a}\" -quiet"),
        other => bail!(
            "cannot unpack a `{other}` artifact offline — the RESTORE.sh generator needs a tar, squashfs or btrfs-stream artifact"
        ),
    };
    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg(&sh)
        .output()
        .with_context(|| format!("unpacking {a} ({engine})"))?;
    if !out.status.success() {
        bail!(
            "unpacking {} failed: {}",
            a,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Pure: extract the boot loader paths (e.g. `EFI/fedora/shimx64.efi`) from
/// `efibootmgr -v` text. Returns (GPT-partition-uuid-or-None, loader) pairs.
///
/// Handles both forms seen in the wild:
///   Boot0001* x  HD(1,GPT,<uuid>,…)/File(\EFI\FEDORA\GRUBX64.EFI)
///   Boot0005* Fedora  HD(1,GPT,<uuid>,0x800,0x12c000)/\EFI\fedora\shimx64.efi0000424f
///   (the trailing hex run is the entry's data blob, whose byte count the
///   following `data:` line gives — it is not part of the path)
pub fn nvram_loaders(text: &str) -> Vec<(Option<String>, String)> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let t = lines[i].trim_start();
        if t.starts_with("Boot") && lines[i].contains("HD(") {
            // trailing hex blob length from this entry's `data:` line
            let mut hex_chars = 0usize;
            for j in i + 1..lines.len().min(i + 4) {
                let dt = lines[j].trim_start();
                if dt.starts_with("Boot") {
                    break;
                }
                if let Some(rest) = dt.strip_prefix("data:") {
                    hex_chars = rest.split_whitespace().count() * 2;
                }
            }
            if let Some((gpt, loader)) = nvram_loader_line(t, hex_chars) {
                out.push((gpt, loader));
            }
        }
        i += 1;
    }
    out
}

/// Pure: one `efibootmgr -v` Boot line → (GPT uuid, normalized loader).
fn nvram_loader_line(line: &str, trailing_hex: usize) -> Option<(Option<String>, String)> {
    // GPT partition uuid: HD(1,GPT,<uuid>,…)
    let gpt = line
        .find("HD(1,GPT,")
        .and_then(|i| {
            let rest = &line[i + "HD(1,GPT,".len()..];
            let j = rest.find(',')?;
            Some(rest[..j].to_ascii_lowercase())
        });

    // 1) File(…) node form
    if let Some(i) = line.find("File(") {
        if let Some(j) = line[i + 5..].find(')') {
            let raw = &line[i + 5..i + 5 + j];
            let norm: String = raw
                .trim_start_matches('\\')
                .chars()
                .map(|c| if c == '\\' { '/' } else { c })
                .collect();
            let norm = norm.trim_matches('/');
            if !norm.is_empty() {
                return Some((gpt, norm.to_string()));
            }
        }
    }
    // 2) bare path after the last HD(…) device node
    let last_hd = line.rfind("HD(")?;
    let close = line[last_hd..].find(')')?;
    let after = line[last_hd + close + 1..].to_string();
    let after = if after.len() > trailing_hex {
        after[..after.len() - trailing_hex].to_string()
    } else {
        String::new()
    };
    let norm: String = after
        .trim()
        .chars()
        .map(|c| if c == '\\' { '/' } else { c })
        .collect();
    let norm = norm.trim_matches('/');
    if norm.is_empty() {
        None
    } else {
        Some((gpt, norm.to_string()))
    }
}

/// Pure: pick the partition for a role (fallback: fstype scan).
fn pick_role<'a>(parts: &'a [InfoPart], role: &str, fallback_fs: &[&str]) -> Option<&'a InfoPart> {
    parts
        .iter()
        .find(|p| p.role == role)
        .or_else(|| parts.iter().find(|p| fallback_fs.iter().any(|fs| p.fstype == *fs)))
}

/// Build the RESTORE.sh text for the day directory.
/// Bash helper (pushed verbatim into the generated script): receive a btrfs
/// stream into a top-level mount and "rename" the newly-created subvolume to
/// the captured name. btrfs-progs has NO `subvolume rename` subcommand — the
/// idiom is an instant CoW snapshot to the target name, then delete the
/// received copy (the snapshot keeps every extent via shared refs). The new
/// subvolume is identified by diffing `btrfs subvolume list` before/after, so
/// it is robust even when the top level already holds other subvolumes (e.g.
/// the OS root placed just before it).
const RECV_HELPER: &str = r#"
# receive a btrfs stream into a top-level mount, then place the new subvolume
# under its captured name (snapshot+delete — btrfs-progs cannot rename)
keel_recv_rename() {
    # $1=artifact  $2=top-level mountpoint  $3=target subvolume name
    local art="$1" topmnt="$2" target="$3" before after new
    before=$(btrfs subvolume list "$topmnt" 2>/dev/null | awk '{print $NF}' | sort)
    keel_pv "$art" | zstd -dc | btrfs receive "$topmnt"
    after=$(btrfs subvolume list "$topmnt" 2>/dev/null | awk '{print $NF}' | sort)
    new=$(comm -13 <(printf '%s\n' "$before") <(printf '%s\n' "$after") | awk -F/ 'NF==1' | head -n1)
    if [ -n "$new" ]; then
        # multi-level target names (mnt/data) need their parent to exist
        mkdir -p "$(dirname "$topmnt/$target")"
        btrfs subvolume snapshot "$topmnt/$new" "$topmnt/$target"
        # a leftover received copy is harmless; never abort the restore over it
        btrfs subvolume delete "$topmnt/$new" || echo "  WARN: received subvolume '$new' kept as leftover" >&2
        step "received $(basename "$art") -> subvolume '$target'"
    else
        echo "  WARN: could not identify the received subvolume for '$target'" >&2
    fi
}
"#;

/// Progress pipe for stream restores, in the exact pv format the old backup
/// restore scripts used. `-f` matters: pv ≥1.12 prints NOTHING when stderr is
/// not a tty — and RESTORE.sh output is routinely piped/tee'd into a log.
/// Falls back to a plain cat when pv is unavailable (pv is in BASE_TOOLS, so
/// the dependency bootstrap installs it before the first destructive step).
const PV_HELPER: &str = r#"
# stream an artifact through pv with the old backup scripts' progress format
keel_pv() {
    if command -v pv >/dev/null 2>&1; then
        pv -f -u shaded "$1" -F "%b %r %a %{bar-shaded} %{progress-amount-only} %e %I"
    else
        cat -- "$1"
    fi
}
"#;

/// Tools the generated RESTORE.sh always needs (safety checks, wipe, layout,
/// finish). The script's dependency bootstrap `command -v`-checks these and
/// installs what's missing BEFORE the first destructive step (#16).
const BASE_TOOLS: &[&str] = &[
    "findmnt", "lsblk", "blockdev", "wipefs", "sfdisk", "partprobe",
    "mount", "umount", "mountpoint", "sync", "mktemp", "pv",
];

/// Extra tools a captured filesystem type needs (mkfs + uuid tuning).
fn tools_for_fstype(fs: &str) -> &'static [&'static str] {
    match fs {
        "btrfs" => &["btrfs", "mkfs.btrfs", "btrfstune"],
        "ext4" => &["mkfs.ext4", "tune2fs"],
        "xfs" => &["mkfs.xfs", "xfs_admin"],
        "vfat" => &["mkfs.vfat"],
        "swap" => &["mkswap"],
        _ => &[],
    }
}

/// Tools a successful stream's engine needs at restore time.
fn engine_tools(engine: &str) -> &'static [&'static str] {
    match engine {
        "btrfs-send" => &["btrfs", "zstd"],
        "tar" => &["tar", "zstd"],
        "squashfs" => &["unsquashfs"],
        _ => &[],
    }
}

/// Partition number from a member device path (`/dev/nvme0n1p3` → 3,
/// `/dev/sda3` → 3). Whole-disk paths (`/dev/sda`, `/dev/nvme0n1`) yield
/// None — their trailing digits are the disk instance, not a partition.
fn part_num_from_device(dev: &str) -> Option<u32> {
    let base = dev.rsplit('/').next().unwrap_or(dev);
    let digits_start = base.rfind(|c: char| !c.is_ascii_digit()).map_or(0, |i| i + 1);
    if digits_start >= base.len() {
        return None;
    }
    let num: u32 = base[digits_start..].parse().ok()?;
    let prefix = &base[..digits_start];
    // "<disk>p<N>" (nvme0n1p3, mmcblk0p2, loop0p1) or "<disk><N>"
    // (sda3, vdb2, hda1, xvda1).
    if prefix.ends_with('p')
        || prefix.starts_with("sd")
        || prefix.starts_with("vd")
        || prefix.starts_with("hd")
        || prefix.starts_with("xvd")
    {
        Some(num)
    } else {
        None
    }
}

/// Everything `generate` reads out of the day dir, handed to each `bash_*`
/// section builder. Pure data: all I/O happens in `collect`, the builders
/// only assemble the script text.
struct GenCtx {
    day_dir: PathBuf,
    m: MManifest,
    layout: String,
    info: PartitionInfo,
    nvram: Option<String>,
    creds_restore: Option<(String, String)>,
    os_engine: String,
    os_rel: String,
    root_subvol: Option<String>,
    /// how many nested OS subvolume streams the day carries (placement
    /// strings for both btrfs shapes are precomputed below)
    os_nested_count: usize,
    nested_recv_top: String,
    nested_recv_mroot: String,
    aux_plans: Vec<AuxPlan>,
    boot_blocks: String,
    root_num: u32,
    efi_num: Option<u32>,
    boot_num: Option<u32>,
    disk_dev: String,
    size_str: String,
}

/// Read + validate everything the restore script needs from one backup day.
///
/// Three-tier lookup per artifact (capture dir -> keel/2 legacy stream ->
/// unpacked packaged artifact), then classification of the OS root and every
/// aux source. The section builders downstream do zero I/O.
fn collect(day_dir: &Path) -> Result<GenCtx> {
    let manifest_path = day_dir.join("manifest.yaml");
    let mtext = std::fs::read_to_string(&manifest_path)
        .with_context(|| format!("reading {}", manifest_path.display()))?;
    let m: MManifest =
        serde_yaml::from_str(&mtext).context("parsing manifest.yaml (not a keel day dir?)")?;

    // --- bare-metal set (required) ------------------------------------------
    // keel/3: the capture dir holds the flat files (gpt.txt, gpt.info.yaml,
    // nvram.txt, etc/shadow, …); the methods are packagers around it.
    // keel/2: the artifact itself was the file (engine names gpt/efi-nvram/
    // creds). Both are supported below.
    let gpt_entry: &MSource = if let Some(s) = find_kind(&m.entries, "gpt") {
        s
    } else {
        find_method(&m.entries, "gpt").map(|(s, _)| s).context(
            "no successful `gpt` capture in this day — re-run the backup with a gpt source before generating a restore script",
        )?
    };

    let mut layout: Option<String> = None;
    let mut info: Option<PartitionInfo> = None;

    // 1) keel/3 capture dir — the plain files, no unpacking needed.
    if let Some(cap) = capture_rel_of(gpt_entry) {
        let lp = day_dir.join(&cap).join("gpt.txt");
        let ip = day_dir.join(&cap).join("gpt.info.yaml");
        if lp.exists() && ip.exists() {
            layout = Some(
                std::fs::read_to_string(&lp)
                    .with_context(|| format!("reading GPT layout {}", lp.display()))?,
            );
            info = Some(
                serde_yaml::from_str(
                    &std::fs::read_to_string(&ip)
                        .with_context(|| format!("reading partition info {}", ip.display()))?,
                )
                .with_context(|| format!("parsing {}", ip.display()))?,
            );
        }
    }
    // 2) keel/2 legacy: the artifact itself was the layout file.
    if layout.is_none() {
        if let Some((_, m2)) = find_method(&m.entries, "gpt") {
            let layout_rel = m2.stream_rel.clone().unwrap();
            let info_rel = m2.extra.get("info_rel").cloned().unwrap_or_else(|| {
                layout_rel
                    .strip_suffix(".txt")
                    .unwrap_or(&layout_rel)
                    .to_string()
                    + ".info.yaml"
            });
            let lp = day_dir.join(&layout_rel);
            let ip = day_dir.join(&info_rel);
            layout = Some(
                std::fs::read_to_string(&lp)
                    .with_context(|| format!("reading GPT layout {}", lp.display()))?,
            );
            info = Some(
                serde_yaml::from_str(
                    &std::fs::read_to_string(&ip)
                        .with_context(|| format!("reading partition info {}", ip.display()))?,
                )
                .with_context(|| format!("parsing {}", ip.display()))?,
            );
        }
    }
    // 3) capture dir was pruned — unpack the packaged artifact.
    if layout.is_none() {
        let (eng, art) = first_ok_artifact(gpt_entry)
            .context("no gpt layout available (capture dir gone and no restorable artifact)")?;
        if eng == "borg" {
            bail!(
                "gpt capture only exists as a borg archive — the offline RESTORE.sh cannot reach borg. Extract it first (`borg extract <repo>::<archive> <dir>`) or re-run the backup with methods: [tar]"
            );
        }
        let tmp = day_dir.join(format!(".keel-unpack-{}", gpt_entry.name));
        let _ = std::fs::remove_dir_all(&tmp);
        unpack_artifact(&eng, &day_dir.join(&art), &tmp)?;
        layout = Some(
            std::fs::read_to_string(tmp.join("gpt.txt"))
                .context("reading gpt.txt from the unpacked artifact")?,
        );
        info = Some(
            serde_yaml::from_str(
                &std::fs::read_to_string(tmp.join("gpt.info.yaml"))
                    .context("reading gpt.info.yaml from the unpacked artifact")?,
            )
            .context("parsing gpt.info.yaml from the unpacked artifact")?,
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }
    let layout = layout.context("no GPT layout found in this day")?;
    let info = info.context("no partition info found in this day")?;

    // EFI NVRAM (best effort — optional) — same three-tier lookup.
    let efi_entry: Option<&MSource> = find_kind(&m.entries, "efi").or_else(|| {
        find_method(&m.entries, "efi-nvram").map(|(s, _)| s)
    });
    let nvram: Option<String> = if let Some(s) = efi_entry {
        let mut out = None;
        if let Some(cap) = capture_rel_of(s) {
            let p = day_dir.join(&cap).join("nvram.txt");
            if p.exists() {
                out = Some(
                    std::fs::read_to_string(&p)
                        .with_context(|| format!("reading captured NVRAM {}", p.display()))?,
                );
            }
        }
        if out.is_none() {
            if let Some((_, m2)) = find_method(&m.entries, "efi-nvram") {
                if let Some(rel) = &m2.stream_rel {
                    out = Some(
                        std::fs::read_to_string(day_dir.join(rel)).context("reading captured NVRAM")?,
                    );
                }
            }
        }
        if out.is_none() {
            if let Some((eng, art)) = first_ok_artifact(s) {
                if eng != "borg" {
                    let tmp = day_dir.join(format!(".keel-unpack-efi-{}", s.name));
                    let _ = std::fs::remove_dir_all(&tmp);
                    if unpack_artifact(&eng, &day_dir.join(&art), &tmp).is_ok() {
                        out = std::fs::read_to_string(tmp.join("nvram.txt")).ok();
                    }
                    let _ = std::fs::remove_dir_all(&tmp);
                }
            }
        }
        out
    } else {
        None
    };

    // Credentials: the restore command depends on the artifact's engine.
    let creds_entry: Option<&MSource> = find_kind(&m.entries, "creds").or_else(|| {
        find_method(&m.entries, "creds").map(|(s, _)| s)
    });
    let creds_restore: Option<(String, String)> = if let Some(s) = creds_entry {
        // keel/2 legacy: the artifact itself is the creds tar.zst.
        if let Some((_, m2)) = find_method(&m.entries, "creds") {
            let rel = m2.stream_rel.clone().unwrap();
            Some((
                rel.clone(),
                format!("keel_pv \"{rel}\" | zstd -dc | tar -x -C \"$MROOT\" --numeric-owner"),
            ))
        } else if let Some((eng, art)) = first_ok_artifact(s) {
            match eng.as_str() {
                "tar" => Some((
                    art.clone(),
                    format!("keel_pv \"{art}\" | zstd -dc | tar -x -C \"$MROOT\" --numeric-owner"),
                )),
                "squashfs" => Some((art.clone(), format!("unsquashfs -d \"$MROOT\" \"{art}\""))),
                "btrfs-send" => Some((art.clone(), format!(
                    "if command -v btrfs >/dev/null 2&1; then\n\
                     BTRFS_CAP=\"$MROOT/.keel-creds-cap\"\n\
                     mkdir -p \"$BTRFS_CAP\"\n\
                     keel_pv \"{art}\" | zstd -dc | btrfs receive \"$BTRFS_CAP\"\n\
                     CAPDIR=$(find \"$BTRFS_CAP\" -maxdepth 1 -mindepth 1 -type d | head -n1)\n\
                     [ -n \"$CAPDIR\" ] && cp -aT \"$CAPDIR/.\" \"$MROOT/\"\n\
                     rm -rf \"$BTRFS_CAP\"\n\
                     else\n\
                     echo \"  (btrfs tools missing — the creds capture is a btrfs stream; extract it on a btrfs host and copy etc/shadow etc. into $MROOT)\"\n\
                     fi"
                ))),
                other => {
                    eprintln!(
                        "note: the creds capture is only a `{other}` archive — the offline RESTORE.sh cannot extract it; re-run the backup with methods: [tar] for the creds source"
                    );
                    None
                }
            }
        } else {
            None
        }
    } else {
        None
    };

    // --- OS content (the thing this restore actually saves a life with) -----
    let os = m.entries.iter().find(|s| s.source == "/").and_then(|s| {
        for e in ["btrfs-send", "squashfs", "tar"] {
            if let Some(m2) = s
                .methods
                .iter()
                .find(|m2| m2.ok && m2.engine == e && m2.stream_rel.is_some())
            {
                return Some((e.to_string(), m2.stream_rel.clone().unwrap()));
            }
        }
        None
    });
    let (os_engine, os_rel) = os.context("no restorable OS capture (source `/` with btrfs-send, squashfs or tar) in this day")?;

    // Step 7: the subvolume name fstab's `subvol=` expects for the OS root
    // (None = top-level). The restore renames the received stream to this so
    // the first boot finds it instead of panicking over a missing subvol.
    let os_entry = m.entries.iter().find(|s| s.source == "/");
    let root_subvol: Option<String> = os_entry
        .and_then(|s| s.subvol.clone())
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());

    // #13 (decision 3): nested streams of the OS source — extra subvolumes
    // captured as `<name>--<slug>.zst`. Each becomes a named subvolume on
    // the target filesystem: `extra.subvol` carries the real btrfs name
    // recorded at capture time; old manifests fall back to the slug (the
    // capture slugified '/' to '_', so this is ambiguous for names that
    // contain '_' — documented degradation, not corruption).
    let os_nested: Vec<(String, String)> = os_entry
        .map(|s| {
            s.methods
                .iter()
                .filter(|m2| m2.ok && m2.engine == "btrfs-send")
                .filter_map(|m2| {
                    let rel = m2.stream_rel.as_deref()?;
                    if rel == os_rel {
                        return None; // the root stream — handled by the main path
                    }
                    let name = m2.extra.get("subvol").cloned().or_else(|| {
                        let file = rel.rsplit('/').next().unwrap_or(rel);
                        let (_, slug) = file.rsplit_once("--")?;
                        Some(slug.strip_suffix(".zst")?.replace('_', "/"))
                    })?;
                    Some((rel.to_string(), name))
                })
                .collect()
        })
        .unwrap_or_default();
    // placement lines for the two btrfs shapes: TOPMNT (named root, fs top
    // mounted separately) and $MROOT (top-level root, fs top IS the mount).
    let nested_recv_top: String = os_nested
        .iter()
        .map(|(rel, name)| format!("keel_recv_rename \"{rel}\" \"$TOPMNT\" \"{name}\"\n"))
        .collect();
    let nested_recv_mroot: String = os_nested
        .iter()
        .map(|(rel, name)| format!("keel_recv_rename \"{rel}\" \"$MROOT\" \"{name}\"\n"))
        .collect();

    // Step 7: classify every other capturable tree source (same-fs subvolume
    // → rename in place; separate filesystem → fresh target disks; anything
    // else → a manual hint). The OS-root filesystem UUID is what separates
    // "same fs, rename" from "separate fs, build fresh".
    let root_uuid: Option<String> = os_entry.and_then(|s| s.fs.as_ref()).map(|f| f.uuid.clone());
    let aux_plans = plan_aux(&m.entries, root_uuid.as_deref());

    // boot/efi content trees (captured under /boot)
    let mut boot_blocks = String::new();
    for s in m.entries.iter().filter(|s| s.source.starts_with("/boot") && s.source != "/") {
        for e in ["squashfs", "tar"] {
            if let Some(m2) = s
                .methods
                .iter()
                .find(|m2| m2.ok && m2.engine == e && m2.stream_rel.is_some())
            {
                let rel = m2.stream_rel.clone().unwrap();
                let target = format!("$MROOT/{}", s.source.trim_start_matches('/'));
                let cmd = match e {
                    "squashfs" => format!("unsquashfs -d \"{target}\" \"{rel}\""),
                    _ => format!("keel_pv \"{rel}\" | zstd -dc | tar -x -C \"{target}\" --numeric-owner"),
                };
                boot_blocks.push_str(&format!(
                    "if [ -f \"{rel}\" ]; then\n    step \"restoring {src} → {target}\"\n    {cmd}\nelse\n    echo \"  (no {e} capture for {src} — skipped)\"\nfi\n",
                    rel = rel,
                    src = s.source,
                    target = target,
                    cmd = cmd,
                    e = e,
                ));
            }
        }
    }

    // --- partition roles ------------------------------------------------------
    let root = pick_role(&info.partitions, "root", &["btrfs", "ext4", "xfs"])
        .context("no root partition in the captured layout (add role hints to the gpt source?)")?;
    let efi = pick_role(&info.partitions, "efi", &["vfat"]);
    let boot = pick_role(&info.partitions, "boot", &["ext4", "xfs"])
        .filter(|p| p.num != root.num);

    let disk_base = info.disk.strip_prefix("/dev/").unwrap_or(&info.disk);
    let disk_dev = format!("/dev/{}", disk_base);
    let size_str = info
        .size_bytes
        .map(|b| crate::engine::human(b))
        .unwrap_or_else(|| "?".into());


    // partition numbers first: root/efi/boot borrow `info`, which moves below
    let root_num = root.num;
    let efi_num = efi.map(|p| p.num);
    let boot_num = boot.map(|p| p.num);
    let ctx = GenCtx {
        day_dir: day_dir.to_path_buf(),
        m,
        layout,
        info,
        nvram,
        creds_restore,
        os_engine,
        os_rel,
        root_subvol,
        os_nested_count: os_nested.len(),
        nested_recv_top,
        nested_recv_mroot,
        aux_plans,
        boot_blocks,
        root_num,
        efi_num,
        boot_num,
        disk_dev,
        size_str,
    };
    Ok(ctx)
}

/// Generate the complete RESTORE.sh for one backup day: collect everything
/// from the day dir, then emit the script section by section.
pub fn generate(day_dir: &Path) -> Result<String> {
    let ctx = collect(day_dir)?;
    let mut s = String::new();
    s.push_str(&bash_head(&ctx));
    s.push_str(&bash_args());
    s.push_str(&bash_bootstrap(&ctx));
    s.push_str(&bash_safety());
    s.push_str(&bash_confirm(&ctx));
    s.push_str(&bash_wipe_layout(&ctx));
    s.push_str(&bash_filesystems(&ctx));
    s.push_str(&bash_mount_os(&ctx));
    s.push_str(&bash_boot_content(&ctx));
    s.push_str(&bash_creds(&ctx));
    s.push_str(&bash_aux(&ctx));
    s.push_str(&bash_chroot());
    s.push_str(&bash_nvram(&ctx));
    s.push_str(&bash_finish());
    Ok(s)
}

/// Script head: shebang, banner, usage, `set -euo pipefail`, cd to the day dir.
fn bash_head(ctx: &GenCtx) -> String {
    let mut s = String::new();
    s.push_str("#!/usr/bin/env bash\n");
    s.push_str(&format!(
        "# RESTORE.sh — generated by `keel restore` (day: {}, host: {}, captured: {})\n",
        ctx.day_dir.display(),
        ctx.m.host,
        ctx.m.completed_utc
    ));
    s.push_str("# Restores the captured system onto a target disk. Run as root on any\n");
    s.push_str("# Fedora live image. No keel needed — just this script + the day dir.\n");
    s.push_str("# Missing tools are installed before the wipe when network allows;\n");
    s.push_str("# tools-portable/bin/ in the day dir is the offline path.\n\n");
    s.push_str("#   ./RESTORE.sh --disk /dev/nvme0n2 [--yes]\n");
    s.push_str("#\n");
    s.push_str("# --yes   skip the typed WIPE confirmation (mounted-disk guard still applies)\n");
    s.push_str("# --fs-disk name=/dev/disk  target device(s) for a captured separate filesystem; repeat once per device\n");
    s.push_str("set -euo pipefail\n\n");
    s.push_str("# work from the day dir this script lives in (artifacts are relative)\n");
    s.push_str("cd \"$(dirname \"$0\")\"\n\n");
    s.push_str("[ -d tools-portable/bin ] && export PATH=\"$PWD/tools-portable/bin:$PATH\" \\\n                           LD_LIBRARY_PATH=\"$PWD/tools-portable/bin:${LD_LIBRARY_PATH:-}\"\n\n");
    s
}

/// Argument parsing (--disk/--fs-disk/--yes/--help), progress helpers, root check.
fn bash_args() -> String {
    let mut s = String::new();
    s.push_str(r#"
DISK=""
YES=0
declare -A FS_DISKS=()
while [ $# -gt 0 ]; do
    case "$1" in
        --disk) [ $# -ge 2 ] || { echo "error: --disk needs a value" >&2; exit 2; }
                DISK="$2"; shift 2 ;;
        --fs-disk) [ $# -ge 2 ] || { echo "error: --fs-disk needs a value" >&2; exit 2; }
                shift
                case "$1" in *=*) ;; *) echo "error: --fs-disk wants name=/dev/disk (got $1)" >&2; exit 2 ;; esac
                FS_ARG_NAME="${1%%=*}"; FS_ARG_DEV="${1#*=}"
                case "$FS_ARG_DEV" in /dev/*) ;; *) FS_ARG_DEV="/dev/$FS_ARG_DEV" ;; esac
                if [ -z "${FS_DISKS[$FS_ARG_NAME]:-}" ]; then
                    FS_DISKS[$FS_ARG_NAME]="$FS_ARG_DEV"
                else
                    FS_DISKS[$FS_ARG_NAME]="${FS_DISKS[$FS_ARG_NAME]} $FS_ARG_DEV"
                fi
                shift ;;
        --yes)  YES=1; shift ;;
        -h|--help) awk '/^set -euo/{exit} NR>1' "$0"; exit 0 ;;
        *) echo "error: unknown argument: $1 (see --help)" >&2; exit 2 ;;
    esac
done
DISK="${DISK:-${TARGET_DISK:-}}"
[ -n "$DISK" ] || { echo "error: no target disk — pass --disk /dev/<disk> (or TARGET_DISK=/dev/<disk>)" >&2; exit 2; }
case "$DISK" in /dev/*) ;; *) DISK="/dev/$DISK" ;; esac
NAME="${DISK#/dev/}"

die()  { echo; echo "FATAL: $*" >&2; exit 1; }
say()  { echo; echo "── $*"; }
step() { echo "  $*"; }
"#);
    s.push_str(PV_HELPER);

    // Root check FIRST — the bootstrap's package install needs root, and the
    // error for a forgotten sudo must be the root error, not "tools missing".
    s.push_str("[ \"$(id -u)\" = 0 ] || die \"must run as root (sudo ./RESTORE.sh …)\"\n\n");
    s
}

/// Dependency bootstrap (#16): every tool the script invokes must exist BEFORE
/// the first destructive step — a live image missing mkfs.btrfs that dies after
/// the WIPE leaves a dead disk.
fn bash_bootstrap(ctx: &GenCtx) -> String {
    let mut s = String::new();
    // Everything the script invokes must exist BEFORE the first destructive
    // step: a live image missing mkfs.btrfs that dies after the WIPE leaves a
    // dead disk. The safety guards below also depend on findmnt/lsblk, so the
    // bootstrap runs before them too. tools-portable/bin (PATH-hooked at the
    // top) is the offline path; otherwise the detected package manager
    // installs what's missing when a DNS probe says there is network; still
    // missing afterwards → die with the disk untouched.
    let mut tool_set: Vec<&str> = BASE_TOOLS.to_vec();
    for p in &ctx.info.partitions {
        let fs = if p.fstype.is_empty() { "swap" } else { p.fstype.as_str() };
        tool_set.extend_from_slice(tools_for_fstype(fs));
    }
    for e in &ctx.m.entries {
        for m2 in &e.methods {
            if m2.ok && m2.stream_rel.is_some() {
                tool_set.extend_from_slice(engine_tools(&m2.engine));
            }
        }
    }
    if ctx.nvram.is_some() {
        tool_set.push("efibootmgr");
    }
    tool_set.sort_unstable();
    tool_set.dedup();
    let needed = tool_set.join(" ");
    s.push_str(
        &r#"
# --- DEPENDENCY BOOTSTRAP (before any destructive step) -------------------------
say "checking the tools this restore needs"
NEEDED="{needed}"
keel_missing() {
    local m="" t
    for t in $NEEDED; do
        command -v "$t" >/dev/null 2>&1 || m="$m $t"
    done
    printf '%s' "${m# }"
}
MISSING="$(keel_missing)"
if [ -n "$MISSING" ]; then
    echo "  missing:$MISSING"
    PKGS=""
    for t in $MISSING; do
        case "$t" in
            findmnt|lsblk|blockdev|wipefs|sfdisk|mount|umount|mountpoint|sync|mkswap) PKGS="$PKGS util-linux" ;;
            partprobe) PKGS="$PKGS parted" ;;
            btrfs|mkfs.btrfs|btrfstune) PKGS="$PKGS btrfs-progs" ;;
            mkfs.ext4|tune2fs) PKGS="$PKGS e2fsprogs" ;;
            mkfs.xfs|xfs_admin) PKGS="$PKGS xfsprogs" ;;
            mkfs.vfat) PKGS="$PKGS dosfstools" ;;
            unsquashfs) PKGS="$PKGS squashfs-tools" ;;
            *) PKGS="$PKGS $t" ;;
        esac
    done
    PKGS="$(printf '%s\n' $PKGS | sort -u | tr '\n' ' ')"
    PKG=""
    for pm in dnf apt-get pacman zypper; do
        if command -v "$pm" >/dev/null 2>&1; then PKG="$pm"; break; fi
    done
    if [ -z "$PKG" ]; then
        die "missing tools:$MISSING and no package manager (dnf/apt-get/pacman/zypper) — the disk will NOT be touched. Offline fix: put the tools into tools-portable/bin/ next to this script, then re-run."
    fi
    if timeout 8 getent hosts fedoraproject.org >/dev/null 2>&1; then
        say "installing with $PKG:$PKGS"
        case "$PKG" in
            dnf)     timeout 900 dnf -y install $PKGS ;;
            apt-get) timeout 300 apt-get update -qq && timeout 900 apt-get install -y $PKGS ;;
            pacman)  timeout 900 pacman -Sy --noconfirm --needed $PKGS ;;
            zypper)  timeout 900 zypper --non-interactive install $PKGS ;;
        esac || echo "  (package install failed — re-checking anyway)"
    else
        echo "  no network (DNS probe failed) — skipping the install"
    fi
    MISSING="$(keel_missing)"
    if [ -n "$MISSING" ]; then
        die "still missing:$MISSING — the disk will NOT be touched. Fix the live image (or ship the tools in tools-portable/bin/) and re-run."
    fi
    say "all required tools present"
fi

"#
        .replace("{needed}", &needed),
    );
    s
}

/// Safety guards: stale keel-mount cleanup, whole-disk check, mounted-disk and
/// booted-from-disk refusals.
fn bash_safety() -> String {
    let mut s = String::new();
    s.push_str(r#"
# clean up mount points left by an interrupted earlier keel run — they are
# ours by naming convention; anything ELSE mounted still dies below.
for m in /mnt/keel-top /mnt/keel-root /mnt/keel-aux; do
    if mountpoint -q "$m"; then
        umount -R "$m" 2>/dev/null || umount "$m" 2>/dev/null || true
    fi
done

[ -e "/sys/block/$NAME" ] || die "$NAME is not a whole disk (no /sys/block/$NAME)"

# never touch a disk that is in use
for d in "$DISK"p*; do
    [ -b "$d" ] || continue
    findmnt -rn "$d" >/dev/null && die "$d is mounted — unmount it first"
done
findmnt -rn "$DISK" >/dev/null && die "$DISK is mounted — unmount it first"

# never the disk this machine is booted from (live-USB booted from the target
# would be an instant brick; guard it)
ROOTDEV="$(findmnt -no SOURCE / 2>/dev/null || true)"
ROOTDISK="$(lsblk -n -o PKNAME "$ROOTDEV" 2>/dev/null | head -n1 || true)"
if [ -z "$ROOTDISK" ]; then
    SYSROOT="$(readlink -f "$ROOTDEV" 2>/dev/null || true)"
    case "$SYSROOT" in
        */block/*) ROOTDISK="$(basename "$(dirname "$SYSROOT")" 2>/dev/null)" ;;
    esac
fi
if [ -n "$ROOTDISK" ] && [ "$ROOTDISK" = "$NAME" ]; then
    die "refusing: $NAME is the disk this machine is booted from"
fi
"#);
    s
}

/// The big red confirmation: typed disk-name check unless --yes was passed.
fn bash_confirm(ctx: &GenCtx) -> String {
    let mut s = String::new();
    s.push_str(&format!(
        "\n# --- THE BIG RED CONFIRMATION ---------------------------------------------\n",
    ));
    s.push_str(
        &r#"
echo
echo "==============================================================="
echo "  ⚠  THIS WILL DESTROY EVERYTHING ON  $DISK ($NAME)  ⚠"
echo "  The captured layout came from /dev/{disk} ({size})."
echo "==============================================================="
echo
if [ "$YES" -ne 1 ]; then
    printf "Type the target disk name (%s) to continue — anything else aborts: " "$NAME"
    read -r CONFIRM || CONFIRM="__no-tty__"
    [ "$CONFIRM" = "$NAME" ] || die "confirmation did not match $NAME — aborted"
fi
"#
        .replace("{disk}", &ctx.info.disk)
        .replace("{size}", &ctx.size_str),
    );
    s
}

/// Size guard, disk wipe and the captured GPT layout (original partition GUIDs
/// via sfdisk).
fn bash_wipe_layout(ctx: &GenCtx) -> String {
    let mut s = String::new();
    let src_bytes = ctx.info.size_bytes.map(|b| b.to_string()).unwrap_or_default();
    s.push_str(
        &r#"
# the target must fit the captured layout (a smaller disk bricks the copy)
SRC_BYTES="{src_bytes}"
if [ -n "$SRC_BYTES" ]; then
    TGT_BYTES="$(blockdev --getsize64 "$DISK" 2>/dev/null || echo 0)"
    if [ "$TGT_BYTES" -lt "$SRC_BYTES" ]; then
        die "target disk is smaller than the captured source (need $SRC_BYTES bytes, have $TGT_BYTES) — the layout will not fit"
    fi
fi

# --- WIPE + LAYOUT (original GPT partition GUIDs) ---------------------------------
"#
        .replace("{src_bytes}", &src_bytes),
    );
    s.push_str(
        &r#"
say "wiping $DISK and recreating the captured GPT layout"
wipefs -a "$DISK"
LAYOUT="$(mktemp)"
sed "s|/dev/KEELTARGET|${DISK}|g" <<'SFDISK_LAYOUT' > "$LAYOUT"
{layout}
SFDISK_LAYOUT
sfdisk "$DISK" < "$LAYOUT"
rm -f "$LAYOUT"
partprobe "$DISK" 2>/dev/null || true
sleep 2
"#
        .replace("{layout}", &ctx.layout.replace(&ctx.disk_dev, "/dev/KEELTARGET")),
    );
    s
}

/// Filesystem creation with the captured labels + UUIDs (one `mkfs_one` call
/// per partition; UUIDs come from the manifest fs identities).
fn bash_filesystems(ctx: &GenCtx) -> String {
    let mut s = String::new();
    s.push_str(r#"
# --- FILESYSTEMS (original labels + UUIDs) -----------------------------------------
say "creating filesystems with the captured labels and UUIDs"
mkfs_one() {
    # $1=dev  $2=fstype  $3=label (may be empty)  $4=uuid (may be empty)
    dev="$1"; fs="$2"; label="$3"; uuid="$4"
    LFLAG=""
    [ -n "$label" ] && LFLAG="-L $label"
    case "$fs" in
        btrfs)
            step "mkfs.btrfs $dev $LFLAG"
            # shellcheck disable=SC2086
            mkfs.btrfs -f -q $LFLAG "$dev"
            # btrfstune -U PROMPTS ("are you sure? [y/N]") without -f — on a
            # TTY it blocks mid-restore, non-interactively it cancels itself
            # and leaves a random UUID (→ emergency shell on first boot).
            if [ -n "$uuid" ]; then
                btrfstune -f -U "$uuid" "$dev" || echo "  WARN: could not stamp btrfs UUID on $dev — fstab UUID= may not match"
            fi
            ;;
        ext4)
            step "mkfs.ext4 $dev $LFLAG"
            # shellcheck disable=SC2086
            mkfs.ext4 -F -q $LFLAG "$dev"
            # NOTE: tune2fs lacks -q (that's mke2fs); a failed stamp must be
            # loud, not swallowed — an unstamped UUID breaks the restored
            # fstab's UUID= entries and drops the first boot into emergency.
            if [ -n "$uuid" ]; then
                tune2fs -U "$uuid" "$dev" || echo "  WARN: could not stamp ext4 UUID on $dev — fstab UUID= may not match"
            fi
            ;;
        xfs)
            step "mkfs.xfs $dev $LFLAG"
            # shellcheck disable=SC2086
            mkfs.xfs -f -q $LFLAG "$dev"
            if [ -n "$uuid" ]; then
                xfs_admin -U "$uuid" "$dev" || echo "  WARN: could not stamp xfs UUID on $dev — fstab UUID= may not match"
            fi
            ;;
        vfat)
            # dosfstools has no -q and no -L: the label goes in via -n (≤11
            # chars), and the captured "XXXX-XXXX" FAT serial becomes the
            # volume ID via -i (8 hex digits, dash stripped) so a restored
            # fstab's UUID= entry for the ESP still resolves. FAT type: let
            # mkfs.vfat pick from the size (firmware accepts any valid FAT).
            step "mkfs.vfat $dev"
            VFAT=""
            [ -n "$label" ] && VFAT="-n $(printf '%.11s' "$label")"
            case "$uuid" in
                "")
                    ;;
                [0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f]-[0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f])
                    VFAT="$VFAT -i $(printf '%s' "$uuid" | tr -d '-' | tr 'a-f' 'A-F')" ;;
                *)
                    echo "  WARN: vfat UUID '$uuid' is not XXXX-XXXX — cannot stamp the volume ID; fstab UUID= may not match" ;;
            esac
            # shellcheck disable=SC2086
            mkfs.vfat $VFAT "$dev"
            ;;
        swap)
            step "mkswap $dev"
            if [ -n "$uuid" ]; then mkswap -U "$uuid" "$dev"; else mkswap "$dev"; fi
            ;;
        *)
            step "skipping $dev (fstype '$fs' — not restorable by this script)"
            ;;
    esac
}
"#);
    // The keel/3 GPT capture stores no per-partition UUIDs — they live in
    // the manifest's `fs:` identities, matched to partitions by member
    // device. The restored fstab and the ESP's grub.cfg reference these
    // UUIDs, so mkfs_one must stamp them or first boot lands in an
    // emergency shell.
    let mut part_uuid: BTreeMap<u32, String> = BTreeMap::new();
    let mut part_label: BTreeMap<u32, String> = BTreeMap::new();
    for src in &ctx.m.entries {
        if let Some(fs) = &src.fs {
            for mem in &fs.members {
                if let Some(n) = part_num_from_device(&mem.device) {
                    if !fs.uuid.is_empty() {
                        part_uuid.entry(n).or_insert_with(|| fs.uuid.clone());
                    }
                    if let Some(l) = &fs.label {
                        part_label.entry(n).or_insert_with(|| l.clone());
                    }
                }
            }
        }
    }
    for p in &ctx.info.partitions {
        let fs = if p.fstype.is_empty() { "swap" } else { p.fstype.as_str() };
        // UUID: the capture's own field (keel/2 style) wins, else the
        // manifest fs identity matched via the member device path.
        let uuid = p
            .uuid
            .as_deref()
            .filter(|u| !u.is_empty())
            .or_else(|| part_uuid.get(&p.num).map(String::as_str))
            .unwrap_or("");
        // Label: manifest identity wins; role defaults keep keel/2 days working.
        let label = part_label.get(&p.num).map(String::as_str).unwrap_or_else(|| {
            match p.role.as_str() {
                "efi" => "EFI-SYSTEM",
                "boot" => "boot",
                "root" => "root",
                _ => "",
            }
        });
        s.push_str(&format!(
            "mkfs_one \"${{DISK}}p{num}\" \"{fs}\" \"{label}\" \"{uuid}\"\n",
            num = p.num,
            fs = fs,
            label = label,
            uuid = uuid,
        ));
    }
    s
}

/// OS root restore: btrfs receive (+ rename for named subvols), squashfs or
/// tar, plus the /boot and /boot/efi mounts.
fn bash_mount_os(ctx: &GenCtx) -> String {
    let mut s = String::new();
    let mut mount_extra = String::new();
    if let Some(num) = ctx.boot_num {
        mount_extra.push_str(&format!(
            "mkdir -p \"$MROOT/boot\"\nmount \"${{DISK}}p{num}\" \"$MROOT/boot\"\n"
        ));
    }
    if let Some(num) = ctx.efi_num {
        mount_extra.push_str(&format!(
            "mkdir -p \"$MROOT/boot/efi\"\nmount \"${{DISK}}p{num}\" \"$MROOT/boot/efi\"\n"
        ));
    }

    // Step 7: preserve the captured subvolume name for the OS root. A named
    // subvolume is received into a scratch top-level mount, renamed to the
    // captured name, then mounted at $MROOT — so fstab's `subvol=<name>`
    // resolves on first boot. Top-level btrfs roots, squashfs and tar keep
    // the legacy receive-and-flatten / unpack path.
    // The receive+rename helper is needed for a named-subvolume OS root, any
    // same-fs aux subvolume (IntoRoot), and any separate-fs capture that was
    // itself a named subvolume (FreshFs{subvol:Some}). Push it once, up front.
    let aux_needs_recv = ctx.aux_plans.iter().any(|p| {
        matches!(p, AuxPlan::IntoRoot { .. })
            || matches!(p, AuxPlan::FreshFs { subvol: Some(_), .. })
    });
    if (ctx.os_engine == "btrfs-send" && ctx.root_subvol.is_some()) || aux_needs_recv || ctx.os_nested_count > 0 {
        s.push_str(RECV_HELPER);
    }
    if ctx.os_engine == "btrfs-send" {
        if let Some(sv) = &ctx.root_subvol {
            s.push_str(&format!(
                "
# --- MOUNT + RESTORE OS (named subvolume '{sv}') ---------------------------------------
MROOT=/mnt/keel-root
say \"restoring the operating system onto ${{DISK}}p{rootnum} (btrfs subvolume '{sv}')\"
TOPMNT=/mnt/keel-top
mkdir -p \"$TOPMNT\"
mount -o subvolid=5 \"${{DISK}}p{rootnum}\" \"$TOPMNT\"
keel_recv_rename \"{os_rel}\" \"$TOPMNT\" \"{sv}\"
{nested_recv}umount \"$TOPMNT\" && rm -rf \"$TOPMNT\"
mkdir -p \"$MROOT\"
mount -o subvol={sv} \"${{DISK}}p{rootnum}\" \"$MROOT\"
{mount_extra}
",
                sv = sv,
                rootnum = ctx.root_num,
                os_rel = ctx.os_rel,
                nested_recv = ctx.nested_recv_top,
                mount_extra = mount_extra,
            ));
        } else {
            let mount_os = format!(
                "keel_pv \"{rel}\" | zstd -dc | btrfs receive \"$MROOT\"\n\
                 RECV=$(find \"$MROOT\" -maxdepth 1 -mindepth 1 -type d | head -n1)\n\
                 if [ -n \"$RECV\" ]; then cp -aT \"$RECV\" \"$MROOT\"; rm -rf \"$RECV\"; fi\n\
                 {nested}",
                rel = ctx.os_rel,
                nested = ctx.nested_recv_mroot,
            );
            s.push_str(&format!(
                "
# --- MOUNT + RESTORE OS (top-level btrfs) ---------------------------------------------
MROOT=/mnt/keel-root
say \"restoring the operating system onto ${{DISK}}p{rootnum} (btrfs, top level)\"
mkdir -p \"$MROOT\"
mount -o subvolid=5 \"${{DISK}}p{rootnum}\" \"$MROOT\"
{mount_os}
{mount_extra}
",
                rootnum = ctx.root_num,
                mount_os = mount_os,
                mount_extra = mount_extra,
            ));
        }
    } else {
        if ctx.os_nested_count > 0 {
            // Defensive: nested streams are btrfs-only, so a tar/squashfs OS
            // root with nested btrfs streams means a mixed-methods day —
            // say so instead of silently dropping them.
            s.push_str(&format!(
                "\necho \"  WARN: {} nested btrfs stream(s) in this day, but the OS root restored as {} — they are NOT placed automatically; extract them manually from the day dir (btrfs receive)\"\n",
                ctx.os_nested_count, ctx.os_engine
            ));
        }
        let mount_os = if ctx.os_engine == "squashfs" {
            format!("unsquashfs -d \"$MROOT\" \"{rel}\"", rel = ctx.os_rel)
        } else {
            format!("keel_pv \"{rel}\" | zstd -dc | tar -x -C \"$MROOT\" --numeric-owner", rel = ctx.os_rel)
        };
        s.push_str(&format!(
            "
# --- MOUNT + RESTORE OS ({engine}) --------------------------------------------------------
MROOT=/mnt/keel-root
say \"restoring the operating system onto ${{DISK}}p{rootnum} ({engine})\"
mkdir -p \"$MROOT\"
mount \"${{DISK}}p{rootnum}\" \"$MROOT\"
{mount_os}
{mount_extra}
",
            rootnum = ctx.root_num,
            engine = ctx.os_engine,
            mount_os = mount_os,
            mount_extra = mount_extra,
        ));
    }
    s
}

/// /boot + /boot/efi captured trees (squashfs/tar, captured under /boot).
fn bash_boot_content(ctx: &GenCtx) -> String {
    let mut s = String::new();
    if !ctx.boot_blocks.is_empty() {
        s.push_str("\n# --- /boot + /boot/efi content (captured trees) ------------------------------\n");
        s.push_str(&ctx.boot_blocks);
    }
    s
}

/// Credentials snapshot (shadow, gshadow, sudoers.d, machine-id, …).
fn bash_creds(ctx: &GenCtx) -> String {
    let mut s = String::new();
    if let Some((art, cmd)) = &ctx.creds_restore {
        s.push_str(
            &r#"
# --- CREDENTIALS (shadow, gshadow, sudoers.d, machine-id, …) -------------------------
if [ -f "{art}" ]; then
    say "restoring the credentials snapshot"
    mkdir -p "$MROOT/etc"
    {cmd}
else
    echo "  (credentials snapshot missing in this day — skipped)"
fi
"#
            .replace("{art}", art)
            .replace("{cmd}", cmd),
        );
    }
    s
}

/// Aux sources (step 7): same-fs subvolumes placed into the root, separate
/// filesystems rebuilt fresh, everything else gets a manual hint.
fn bash_aux(ctx: &GenCtx) -> String {
    let mut s = String::new();
    // Placed after the OS content so the top level already holds the root
    // subvolume — the receive+rename diff then sees it as pre-existing.
    if !ctx.aux_plans.is_empty() {
        let mut aux = String::new();
        aux.push_str("\n# --- AUX SOURCES (captured trees beyond the OS root) -------------------------\n");
        for p in &ctx.aux_plans {
            match p {
                AuxPlan::IntoRoot { name, source, artifact, subvol } => {
                    aux.push_str(&format!(
                        "if [ -f \"{art}\" ]; then\n    say \"placing {name} ({src}) as subvolume '{sv}'\"\n    AUXMNT=/mnt/keel-aux\n    mkdir -p \"$AUXMNT\"\n    mount -o subvolid=5 \"${{DISK}}p{rootnum}\" \"$AUXMNT\"\n    keel_recv_rename \"{art}\" \"$AUXMNT\" \"{sv}\"\n    umount \"$AUXMNT\" && rm -rf \"$AUXMNT\"\nelse\n    echo \"  (no btrfs stream for {name} — skipped)\"\nfi\n",
                        art = artifact, name = name, src = source, sv = subvol, rootnum = ctx.root_num
                    ));
                }
                // TODO #19: packaged-only day on the OS filesystem — create the
                // subvolume on the OS disk and unpack the archive into it, so
                // fstab's `subvol=<name>` resolves without any manual step.
                AuxPlan::IntoRootPackaged { name, source, artifact, engine, subvol } => {
                    let unpack = match engine.as_str() {
                        "squashfs" => format!("unsquashfs -d \"$AUXMNT/{subvol}\" \"{artifact}\""),
                        _ => format!("keel_pv \"{artifact}\" | zstd -dc | tar -x -C \"$AUXMNT/{subvol}\" --numeric-owner"),
                    };
                    aux.push_str(&format!(
                        "if [ -f \"{art}\" ]; then\n    say \"placing {name} ({src}) as subvolume '{sv}' ({eng} image)\"\n    AUXMNT=/mnt/keel-aux\n    mkdir -p \"$AUXMNT\"\n    mount -o subvolid=5 \"${{DISK}}p{rootnum}\" \"$AUXMNT\"\n    btrfs subvolume create \"$AUXMNT/{sv}\"\n    {unpack}\n    umount \"$AUXMNT\" && rm -rf \"$AUXMNT\"\nelse\n    echo \"  (no {eng} capture for {name} — skipped)\"\nfi\n",
                        art = artifact, name = name, src = source, sv = subvol, eng = engine, unpack = unpack, rootnum = ctx.root_num
                    ));
                }
                AuxPlan::FreshFs { name, source, artifact, uuid, members, data_raid, meta_raid, subvol, packaged, .. } => {
                    let dr = data_raid.as_deref().unwrap_or("single");
                    let mr = meta_raid.as_deref().unwrap_or("single");
                    // bash-safe variable / mount names derived from the source name
                    let safe: String = name
                        .chars()
                        .map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' })
                        .collect();
                    let devvar = format!("{safe}_DEV");
                    let mountpt = format!("/mnt/keel-{safe}");
                    // Named subvolume → receive + rename; top-level → receive +
                    // flatten. A packaged artifact (TODO #19) skips the receive:
                    // create the subvolume (or unpack straight in, top-level) and
                    // unpack the archive into it.
                    let (place, miss) = if let Some(eng) = packaged {
                        let unpack = |dir: String| match eng.as_str() {
                            "squashfs" => format!("unsquashfs -d \"{dir}\" \"{artifact}\""),
                            _ => format!("keel_pv \"{artifact}\" | zstd -dc | tar -x -C \"{dir}\" --numeric-owner"),
                        };
                        // NOTE: the template has no $mountpt bash variable — the
                        // mount point is a literal token resolved at generation
                        // time, so the unpack target must be resolved here too
                        // (a bare `$mountpt` expands to empty at runtime).
                        let place = match subvol {
                            Some(sv) => format!(
                                "        btrfs subvolume create \"{mountpt}/{sv}\"\n        {}",
                                unpack(format!("{mountpt}/{sv}"))
                            ),
                            None => format!("        {}", unpack(mountpt.clone())),
                        };
                        (
                            place,
                            format!("(no {eng} capture for {name} — filesystem created empty)"),
                        )
                    } else {
                        let place = match subvol {
                            Some(sv) => format!(
                                "        keel_recv_rename \"{artifact}\" \"{mountpt}\" \"{sv}\""
                            ),
                            None => format!(
                                "        keel_pv \"{artifact}\" | zstd -dc | btrfs receive \"{mountpt}\"\n        RECV=$(find \"{mountpt}\" -maxdepth 1 -mindepth 1 -type d | head -n1)\n        if [ -n \"$RECV\" ]; then cp -aT \"$RECV\" \"{mountpt}\"; rm -rf \"$RECV\"; fi"
                            ),
                        };
                        (place, format!("(no btrfs stream for {name} — filesystem created empty)"))
                    };
                    // Template with {placeholder} tokens (plain .replace, NOT format!) so
                    // bash's ${...}/$(...) and the array syntax pass through untouched.
                    let tmpl = r#"
# --- FRESH FILESYSTEM: {name} ({source}) — {members}-device btrfs, data {dr}/meta {mr} ---
say "building the captured '{name}' filesystem on its --fs-disk devices"
IFS=' ' read -ra {devvar} <<< "${FS_DISKS[{name}]:-}" || true
if [ "${#{devvar}[@]}" -lt {members} ]; then
    echo "  SKIP: {name} needs {members} --fs-disk device(s), got ${#{devvar}[@]} — pass one --fs-disk {name}=/dev/diskN per device"
else
    for d in "${{devvar}[@]}"; do
        findmnt -rn "$d" >/dev/null && die "$d is mounted — unmount it first"
        wipefs -a "$d"
    done
    mkfs.btrfs -f -d {dr} -m {mr} "${{devvar}[@]}"
    for d in "${{devvar}[@]}"; do btrfstune -f -U {uuid} "$d" || echo "  WARN: could not stamp btrfs UUID on $d — fstab UUID= may not match"; done
    mkdir -p "{mountpt}"
    mount "${{devvar}[0]}" "{mountpt}"
    if [ -f "{artifact}" ]; then
{place}
    else
        echo "  {miss}"
    fi
    sync
    umount "{mountpt}" && rm -rf "{mountpt}"
fi
"#;
                    aux.push_str(
                        &tmpl
                            .replace("{name}", name)
                            .replace("{source}", source)
                            .replace("{members}", &members.to_string())
                            .replace("{dr}", dr)
                            .replace("{mr}", mr)
                            .replace("{devvar}", &devvar)
                            .replace("{mountpt}", &mountpt)
                            .replace("{artifact}", artifact)
                            .replace("{uuid}", uuid)
                            .replace("{place}", &place)
                            .replace("{miss}", &miss),
                    );
                }
                AuxPlan::FreshGeneric { name, source, artifact, engine, fstype, uuid, label } => {
                    let safe: String = name
                        .chars()
                        .map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' })
                        .collect();
                    let devvar = format!("{safe}_DEV");
                    let mountpt = format!("/mnt/keel-{safe}");
                    // bash-safe label inside double quotes: escape \ " $ and backtick.
                    let blabel = match label {
                        Some(l) => l
                            .replace('\\', "\\\\")
                            .replace('"', "\\\"")
                            .replace('$', "\\$")
                            .replace('`', "\\`"),
                        None => String::new(),
                    };
                    // Whole-tree archives unpack straight into the mount —
                    // no flatten/rename dance like the btrfs paths need.
                    let place = if engine == "squashfs" {
                        format!("unsquashfs -d \"{mountpt}\" \"{artifact}\"")
                    } else {
                        format!("keel_pv \"{artifact}\" | zstd -dc | tar -x -C \"{mountpt}\" --numeric-owner")
                    };
                    // Template with {placeholder} tokens (plain .replace, NOT format!)
                    // so bash's ${...}/$(...) and array syntax pass through untouched.
                    let tmpl = r#"
# --- FRESH FILESYSTEM: {name} ({source}) — {fstype}, single device ---
say "building the captured '{name}' {fstype} filesystem"
IFS=' ' read -ra {devvar} <<< "${FS_DISKS[{name}]:-}" || true
if [ "${#{devvar}[@]}" -lt 1 ]; then
    echo "  SKIP: {name} needs --fs-disk {name}=/dev/diskN — pass the target device"
else
    d="${{devvar}[0]}"
    if [ "${#{devvar}[@]}" -gt 1 ]; then
        echo "  note: extra --fs-disk devices ignored — {fstype} is single-device"
    fi
    findmnt -rn "$d" >/dev/null && die "$d is mounted — unmount it first"
    wipefs -a "$d"
    case "{fstype}" in
        ext4)
            step "mkfs.ext4 $d"
            mkfs_args=(-F -q)
            if [ -n "{label}" ]; then mkfs_args+=(-L "{label}"); fi
            mkfs.ext4 "${mkfs_args[@]}" "$d"
            # tune2fs has NO -q (that is mke2fs) — and a swallowed failure
            # here would leave an unstamped UUID that breaks fstab.
            if [ -n "{uuid}" ]; then
                tune2fs -U "{uuid}" "$d" || echo "  WARN: could not stamp ext4 UUID on $d — fstab UUID= may not match"
            fi
            ;;
        xfs)
            step "mkfs.xfs $d"
            mkfs_args=(-f -q)
            if [ -n "{label}" ]; then mkfs_args+=(-L "{label}"); fi
            mkfs.xfs "${mkfs_args[@]}" "$d"
            if [ -n "{uuid}" ]; then
                xfs_admin -U "{uuid}" "$d" || echo "  WARN: could not stamp xfs UUID on $d — fstab UUID= may not match"
            fi
            ;;
        *)
            step "skipping $d (fstype '{fstype}' — not restorable by this script)"
            ;;
    esac
    mkdir -p "{mountpt}"
    mount "$d" "{mountpt}"
    if [ -f "{artifact}" ]; then
        {place}
    else
        echo "  (no {engine} archive for {name} — filesystem created empty)"
    fi
    sync
    umount "{mountpt}" && rm -rf "{mountpt}"
fi
"#;
                    aux.push_str(
                        &tmpl
                            .replace("{name}", name)
                            .replace("{source}", source)
                            .replace("{fstype}", fstype)
                            .replace("{engine}", engine)
                            .replace("{devvar}", &devvar)
                            .replace("{mountpt}", &mountpt)
                            .replace("{artifact}", artifact)
                            .replace("{uuid}", uuid)
                            .replace("{label}", &blabel)
                            .replace("{place}", &place),
                    );
                }
                AuxPlan::IntoRootFs { name, source, artifact, engine, fstype, target } => {
                    // Whole-tree archive unpacks into the restored root's tree
                    // at the source's path. Template + .replace (see FreshGeneric).
                    let place = if engine == "squashfs" {
                        format!("unsquashfs -d \"$MROOT/{target}\" \"{artifact}\"")
                    } else {
                        format!("keel_pv \"{artifact}\" | zstd -dc | tar -x -C \"$MROOT/{target}\" --numeric-owner")
                    };
                    let tmpl = r#"
# --- INTO ROOT FS: {name} ({source}) — same {fstype} filesystem as the OS root ---
if [ -f "{artifact}" ]; then
    step "placing {name} ({source}) into $MROOT/{target}"
    mkdir -p "$MROOT/{target}"
    {place}
else
    echo "  (no {engine} archive for {name} — skipped)"
fi
"#;
                    aux.push_str(
                        &tmpl
                            .replace("{name}", name)
                            .replace("{source}", source)
                            .replace("{fstype}", fstype)
                            .replace("{engine}", engine)
                            .replace("{artifact}", artifact)
                            .replace("{target}", target)
                            .replace("{place}", &place),
                    );
                }
                AuxPlan::Manual { name, source, reason } => {
                    aux.push_str(&format!(
                        "echo \"  MANUAL: {name} ({src}) — {reason}\"\n",
                        name = name, src = source, reason = reason
                    ));
                }
            }
        }
        s.push_str(&aux);
    }
    s
}

/// Chroot post-provisioning: initramfs + boot config (distro-aware, detection
/// happens inside the chroot) and the SELinux relabel marker.
fn bash_chroot() -> String {
    let mut s = String::new();
    // Distro-aware: the initramfs tool and the grub entry point differ per
    // distro family (dracut / update-initramfs / mkinitcpio; update-grub vs
    // grub2-mkconfig). Detection happens INSIDE the chroot — the restored
    // system's own tooling decides, never the live image's.
    s.push_str(r#"
# --- POST-PROVISIONING (chroot of the restored system) -------------------------------
say "post-provisioning (initramfs, boot config, SELinux relabel)"
cp -f /etc/resolv.conf "$MROOT/etc/resolv.conf" 2>/dev/null || true
mkdir -p "$MROOT/dev" "$MROOT/proc" "$MROOT/sys" "$MROOT/run" "$MROOT/tmp"
mount --bind /dev "$MROOT/dev"
# hand the chroot the live image's syslog socket when it has one — dracut
# logs "No '/dev/log' or 'logger'" without it (cosmetic, keeps the log clean)
[ -e /dev/log ] && mount --bind /dev/log "$MROOT/dev/log" 2>/dev/null || true
mount -t proc proc "$MROOT/proc"
mount -t sysfs sysfs "$MROOT/sys"
mount -t tmpfs none "$MROOT/run"

chroot "$MROOT" /usr/bin/sh -c '
    # initramfs: per-kernel progress where the tool supports it
    # (dracut and update-initramfs do; mkinitcpio rebuilds every preset in
    # one invocation and has no per-kernel hook).
    ks=$(ls /lib/modules 2>/dev/null | sort -V)
    if [ -z "$ks" ]; then
        echo "  WARN: no kernels under /lib/modules — initramfs rebuild skipped"
    elif command -v dracut >/dev/null 2>&1; then
        n=$(printf "%s\n" "$ks" | wc -l | tr -d " ")
        i=0
        for k in $ks; do
            i=$((i + 1))
            echo "  initramfs: kernel $i/$n — $k"
            dracut -f "/boot/initramfs-$k.img" "$k" || echo "  WARN: dracut failed for kernel $k"
        done
    elif command -v update-initramfs >/dev/null 2>&1; then
        n=$(printf "%s\n" "$ks" | wc -l | tr -d " ")
        i=0
        for k in $ks; do
            i=$((i + 1))
            echo "  initramfs: kernel $i/$n — $k"
            update-initramfs -u -k "$k" || echo "  WARN: update-initramfs failed for kernel $k"
        done
    elif command -v mkinitcpio >/dev/null 2>&1; then
        echo "  initramfs: mkinitcpio -P (all presets — no per-kernel hook)"
        mkinitcpio -P || mkinitcpio -a || echo "  WARN: mkinitcpio failed"
    else
        echo "  WARN: no initramfs tool in the restored system (dracut / update-initramfs / mkinitcpio) — skipped"
    fi
    # boot config: Debian family ships update-grub; Fedora/Arch/SUSE ship
    # grub2-mkconfig. Modern Fedora refuses to overwrite the ESP wrapper
    # (EFI/fedora/grub.cfg just chainloads the real config) — regenerate the
    # real config; the ESP payload itself came from the backup.
    if command -v update-grub >/dev/null 2>&1; then
        update-grub || echo "WARN: update-grub failed"
    elif command -v grub2-mkconfig >/dev/null 2>&1; then
        if [ -d /boot/grub2 ]; then
            grub2-mkconfig -o /boot/grub2/grub.cfg || echo "WARN: grub2-mkconfig failed"
        elif [ -d /boot/grub ]; then
            grub2-mkconfig -o /boot/grub/grub.cfg || echo "WARN: grub2-mkconfig failed"
        fi
    else
        echo "  WARN: no grub tool in the restored system (update-grub / grub2-mkconfig) — skipped"
    fi
    # SELinux relabel only where SELinux exists — /.autorelabel is a
    # Fedora/RHEL mechanism and is ignored elsewhere. The marker file lets
    # the finish message speak only when a relabel was actually queued.
    if [ -e /etc/selinux ] || command -v setfiles >/dev/null 2>&1; then
        touch /.autorelabel && touch /.keel-autorelabel-queued && echo "SELinux: full relabel queued for first boot (/.autorelabel)"
    fi
' || echo "WARN: chroot provisioning hit an error — inspect $MROOT"

if mountpoint -q "$MROOT/dev/log"; then umount "$MROOT/dev/log" 2>/dev/null || true; fi
if mountpoint -q "$MROOT/run"; then umount "$MROOT/run"; fi
if mountpoint -q "$MROOT/sys"; then umount "$MROOT/sys"; fi
if mountpoint -q "$MROOT/proc"; then umount "$MROOT/proc"; fi
if mountpoint -q "$MROOT/dev"; then umount "$MROOT/dev"; fi
"#);
    s
}

/// EFI NVRAM replay: drop stale registrations of the replaced install,
/// re-create the captured loaders, re-derive the boot order from live NVRAM.
fn bash_nvram(ctx: &GenCtx) -> String {
    let mut s = String::new();
    if let Some(nv) = &ctx.nvram {
        let loaders = nvram_loaders(nv);
        // map each loader's GPT partition uuid to the captured partition number
        let gpt_to_num: std::collections::HashMap<String, u32> = ctx.info
            .partitions
            .iter()
            .filter_map(|p| {
                p.uuid
                    .clone()
                    .map(|u| (u.to_ascii_lowercase(), p.num))
            })
            .collect();
        let default_efi_part = ctx.efi_num.unwrap_or(1);
        let mut creates = String::new();
        let mut order_paths: Vec<String> = Vec::new();
        if loaders.is_empty() {
            creates.push_str("    echo \"  (no boot entries found in the capture)\"\n");
        }
        for (gpt, l) in &loaders {
            let part = gpt
                .as_ref()
                .and_then(|g| gpt_to_num.get(g))
                .copied()
                .unwrap_or(default_efi_part);
            // Stale registrations of the same loader file go first — they
            // belong to the install being replaced — then the fresh create.
            creates.push_str(&format!("    keel_nvram_drop_loader \"{l}\"\n"));
            creates.push_str(&format!(
                "    efibootmgr -c -d \"$DISK\" -p {part} -l \"{l}\" --file-dev-path 2>/dev/null \\\n        && echo \"  + boot entry: {l}\" || echo \"  (could not create entry for {l})\"\n",
                part = part,
            ));
            order_paths.push(l.clone());
        }
        // Boot order: re-derived from the LIVE NVRAM after creation. The
        // captured BootOrder ids belong to the source machine's firmware and
        // mean nothing here — replaying them would order unrelated entries.
        let order = if order_paths.is_empty() {
            String::new()
        } else {
            let args: String = order_paths.iter().map(|p| format!(" \"{p}\"")).collect();
            format!("    keel_nvram_order{args}\n")
        };
        s.push_str(
            &r#"
# --- EFI NVRAM (best effort — firmware-dependent) ------------------------------------
if [ -d /sys/firmware/efi ] && command -v efibootmgr >/dev/null 2>&1; then
    say "replaying the captured EFI NVRAM boot entries (best effort)"
    # NVRAM entries are firmware variables — they survive disk wipes,
    # reformats and reinstalls, so registrations of the install being
    # replaced stay behind as stale boot options unless removed. Before
    # registering a captured loader, drop any existing entry pointing at
    # the same loader file (case-insensitive: FAT is case-insensitive and
    # firmware display case is not consistent).
    keel_nvram_drop_loader() {
        local want="${1,,}" out id rest path
        [ -n "$want" ] || return 0
        out="$(efibootmgr -v 2>/dev/null)" || return 0
        while read -r id rest; do
            case "$id" in Boot[0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f]*) ;; *) continue ;; esac
            case "$rest" in *"File("*) ;; *) continue ;; esac
            path="${rest#*"File("}"
            path="${path%%")*"}"
            path="${path//\\//}"
            path="${path#/}"
            [ "${path,,}" = "$want" ] || continue
            id="${id#Boot}"
            id="${id%\*}"
            echo "  - dropping stale NVRAM entry $id (loader: $1)"
            efibootmgr -b "$id" -B 2>/dev/null || echo "  WARN: could not drop NVRAM entry $id"
        done <<< "$out"
    }
    # Order the entries we just created ahead of everything else: every live
    # entry whose loader matches a freshly created one goes first (in creation
    # order), any pre-existing order (other OSes) follows untouched.
    keel_nvram_order() {
        local want ids="" id rest path cur new out x
        [ "$#" -gt 0 ] || return 0
        out="$(efibootmgr -v 2>/dev/null)" || return 0
        for want in "$@"; do
            want="${want,,}"
            while read -r id rest; do
                case "$id" in Boot[0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f]*) ;; *) continue ;; esac
                case "$rest" in *"File("*) ;; *) continue ;; esac
                path="${rest#*"File("}"
                path="${path%%")*"}"
                path="${path//\\//}"
                path="${path#/}"
                [ "${path,,}" = "$want" ] || continue
                id="${id#Boot}"
                id="${id%\*}"
                case " $ids " in *" $id "*) ;; *) ids="${ids:+$ids }$id" ;; esac
            done <<< "$out"
        done
        [ -n "$ids" ] || { echo "  (no new boot entries found to order)"; return 0; }
        cur="$(efibootmgr 2>/dev/null | sed -n 's/^BootOrder:[[:space:]]*//p' | tr -d '[:space:]')"
        new="${ids// /,}"
        for x in ${cur//,/ }; do
            case ",$new," in *",$x,"*) ;; *) new="$new,$x" ;; esac
        done
        if efibootmgr -o "$new" 2>/dev/null; then
            echo "  + boot order: $new (restored entries first)"
        else
            echo "  WARN: could not set boot order ($new)"
        fi
    }
{creates}{order}else
    echo "  (no UEFI firmware or no efibootmgr — NVRAM replay skipped; the ESP layout itself was restored)"
fi
"#
            .replace("{creates}", &creates)
            .replace("{order}", &order),
        );
    } else {
        s.push_str("\n# (no EFI NVRAM capture in this day — nothing to replay)\n");
    }
    s
}

/// Finish: partprobe, unmount everything, cleanup, success banner.
fn bash_finish() -> String {
    let mut s = String::new();
    s.push_str(
        &r#"
# --- FINISH ----------------------------------------------------------------------------
partprobe "$DISK" 2>/dev/null || true
sync
# the marker only exists when the chroot queued an SELinux relabel
if [ -e "$MROOT/.keel-autorelabel-queued" ]; then
    echo "SELinux relabels on first boot (/.autorelabel) — that boot is slow, wait it out."
fi
umount -R "$MROOT" 2>/dev/null || true
rm -rf "$MROOT" 2>/dev/null || true
say 'restore complete — reboot into the restored system'
echo
echo "If it does not boot: boot the live image, re-run the restore, and check"
echo "the ESP layout and the restored grub config (/boot/grub2/grub.cfg,"
echo "or /boot/grub/grub.cfg on Debian-family systems)."
exit 0
"#,
    );
    s
}


// ---------------------------------------------------------------------------
// Tests (pure parts only — the generator reads the day dir).
// ---------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nvram_loaders_file_node_form() {
        let text = "BootOrder: 0001,0000\n\
                    Boot0001* fedora    HD(1,10240,512000,5a3a-1b2c-3d4e-5f60-718293a4b5c6)/File(\\EFI\\FEDORA\\GRUBX64.EFI)\n";
        let out = nvram_loaders(text);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].1, "EFI/FEDORA/GRUBX64.EFI");
    }

    #[test]
    fn nvram_loaders_bare_path_with_data_blob() {
        // real efibootmgr -v capture (FELINE): bare path after HD(), plus the
        // trailing hex blob whose byte count the `data:` line gives.
        let text = "BootCurrent: 0005\n\
                    Timeout: 1 seconds\n\
                    BootOrder: 0005,0006\n\
                    Boot0005* Fedora\tHD(1,GPT,378aa539-675b-4631-a021-856a0d12943f,0x800,0x12c000)/\\EFI\\fedora\\shimx64.efi0000424f\n\
                      dp: 04 01 2a 00\n\
                    data: 00 00 42 4f\n\
                    Boot0006* UEFI: SanDisk\tPciRoot(0x0)/Pci(0x1d,0x0)/USB(7,0)/HD(1,MBR,0x959f14d0,0x800,0xf0f000)0000424f\n\
                    data: 00 00 42 4f\n";
        let out = nvram_loaders(text);
        // Boot0006 has no file path after HD() → only Boot0005 counts
        assert_eq!(out.len(), 1, "got: {out:?}");
        assert_eq!(out[0].0.as_deref(), Some("378aa539-675b-4631-a021-856a0d12943f"));
        assert_eq!(out[0].1, "EFI/fedora/shimx64.efi");
    }

    #[test]
    fn nvram_loaders_ignores_non_boot_lines() {
        let text = "BootOrder: 0001\nBootCurrent: 0001\nTimeout: 0 seconds\n";
        assert!(nvram_loaders(text).is_empty());
    }

    #[test]
    fn pick_role_prefers_role_then_fstype() {
        let parts = vec![
            InfoPart { num: 1, uuid: None, fstype: "vfat".into(), role: "efi".into() },
            InfoPart { num: 2, uuid: None, fstype: "ext4".into(), role: "".into() },
            InfoPart { num: 3, uuid: None, fstype: "btrfs".into(), role: "root".into() },
        ];
        assert_eq!(pick_role(&parts, "efi", &["vfat"]).unwrap().num, 1);
        assert_eq!(pick_role(&parts, "boot", &["ext4", "xfs"]).unwrap().num, 2);
        assert_eq!(pick_role(&parts, "root", &["btrfs"]).unwrap().num, 3);
    }

    #[test]
    fn find_method_picks_first_ok_with_artifact() {
        let m = MSource {
            name: "x".into(),
            source: "/".into(),
            category: "os".into(),
            kind: "tree".into(),
            fs: None,
            subvol: None,
            methods: vec![
                MMethod { engine: "tar".into(), ok: false, stream_rel: None, extra: Default::default() },
                MMethod { engine: "btrfs-send".into(), ok: true, stream_rel: Some("os/rootfs.zst".into()), extra: Default::default() },
            ],
        };
        let entries = vec![m];
        assert!(find_method(&entries, "tar").is_none());
        let (_, m2) = find_method(&entries, "btrfs-send").unwrap();
        assert_eq!(m2.stream_rel.as_deref(), Some("os/rootfs.zst"));
    }

    #[test]
    fn first_ok_artifact_skips_plain() {
        // `plain` methods have no artifact — restore must use the capture
        // dir (or refuse cleanly), never look for a stream.
        let s = MSource {
            name: "creds".into(),
            source: "creds".into(),
            category: "extra".into(),
            kind: "creds".into(),
            fs: None,
            subvol: None,
            methods: vec![MMethod {
                engine: "plain".into(),
                ok: true,
                stream_rel: None,
                extra: std::collections::BTreeMap::from([("capture_rel".into(), "extra/creds".into())]),
            }],
        };
        assert!(first_ok_artifact(&s).is_none(), "plain has no artifact");
        assert_eq!(capture_rel_of(&s).as_deref(), Some("extra/creds"));
    }

    // ---- plan_aux (step 7): aux-source placement -------------------------

    fn fs_member(dev: &str) -> MFsMember {
        MFsMember { device: dev.into(), serial: None }
    }

    fn btrfs_fs(uuid: &str, members: Vec<MFsMember>, data: Option<&str>, meta: Option<&str>) -> MFsIdentity {
        MFsIdentity {
            fstype: "btrfs".into(),
            uuid: uuid.into(),
            label: None,
            members,
            data_raid: data.map(|s| s.into()),
            meta_raid: meta.map(|s| s.into()),
        }
    }

    fn tree_src(name: &str, source: &str, fs: Option<MFsIdentity>, subvol: Option<&str>, engine: &str, ok: bool) -> MSource {
        MSource {
            name: name.into(),
            source: source.into(),
            category: "data".into(),
            kind: "tree".into(),
            fs,
            subvol: subvol.map(|s| s.into()),
            methods: vec![MMethod {
                engine: engine.into(),
                ok,
                stream_rel: if ok { Some("data/x.zst".into()) } else { None },
                extra: Default::default(),
            }],
        }
    }

    const ROOT_UUID: &str = "c9128c9a-51e9-42fd-aaaa-7874cff6d0f3";

    #[test]
    fn plan_aux_same_fs_subvol_is_into_root() {
        // A named subvolume on the same filesystem as the OS root → rename in place.
        let fs = btrfs_fs(ROOT_UUID, vec![fs_member("/dev/nvme1n1p3")], Some("single"), Some("single"));
        let entries = vec![tree_src("home", "/home", Some(fs), Some("home"), "btrfs-send", true)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        assert_eq!(plans.len(), 1);
        match &plans[0] {
            AuxPlan::IntoRoot { name, subvol, artifact, .. } => {
                assert_eq!(name, "home");
                assert_eq!(subvol, "home");
                assert_eq!(artifact, "data/x.zst");
            }
            other => panic!("expected IntoRoot, got {other:?}"),
        }
    }

    #[test]
    fn plan_aux_same_fs_squashfs_only_is_packaged_into_root() {
        // TODO #19: no btrfs stream, but an ok squashfs artifact on the OS
        // filesystem → create the subvolume + unsquashfs into it.
        let fs = btrfs_fs(ROOT_UUID, vec![fs_member("/dev/nvme1n1p3")], Some("single"), Some("single"));
        let entries = vec![tree_src("mnt_data", "/mnt/data", Some(fs), Some("data"), "squashfs", true)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        assert_eq!(plans.len(), 1);
        match &plans[0] {
            AuxPlan::IntoRootPackaged { name, engine, subvol, artifact, source, .. } => {
                assert_eq!(name, "mnt_data");
                assert_eq!(source, "/mnt/data");
                assert_eq!(engine, "squashfs");
                assert_eq!(subvol, "data");
                assert_eq!(artifact, "data/x.zst");
            }
            other => panic!("expected IntoRootPackaged, got {other:?}"),
        }
    }

    #[test]
    fn plan_aux_btrfs_stream_wins_over_packaged() {
        // Both methods ok → the btrfs stream stays preferred (receive+rename);
        // the packaged variant is only the fallback.
        let fs = btrfs_fs(ROOT_UUID, vec![fs_member("/dev/nvme1n1p3")], None, None);
        let mut src = tree_src("home", "/home", Some(fs), Some("home"), "btrfs-send", true);
        src.methods.push(MMethod {
            engine: "squashfs".into(),
            ok: true,
            stream_rel: Some("data/home.squashfs".into()),
            extra: Default::default(),
        });
        let plans = plan_aux(&[src], Some(ROOT_UUID));
        assert!(matches!(plans[0], AuxPlan::IntoRoot { .. }), "got {:?}", plans[0]);
    }

    #[test]
    fn plan_aux_separate_fs_squashfs_only_is_packaged_fresh() {
        // TODO #19: separate btrfs device, squashfs-only day → FreshFs with
        // the packaged engine carried along (create subvol + unpack).
        let fs = btrfs_fs("4e9169ee-0de2-4cb8-bab9-a1b109ea26cc",
            vec![fs_member("/dev/nvme1n1p4")], None, None);
        let entries = vec![tree_src("data", "/mnt/data2", Some(fs), Some("data"), "squashfs", true)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        assert_eq!(plans.len(), 1);
        match &plans[0] {
            AuxPlan::FreshFs { packaged, subvol, artifact, .. } => {
                assert_eq!(packaged.as_deref(), Some("squashfs"));
                assert_eq!(subvol.as_deref(), Some("data"));
                assert_eq!(artifact, "data/x.zst");
            }
            other => panic!("expected FreshFs, got {other:?}"),
        }
    }

    #[test]
    fn plan_aux_separate_fs_is_fresh() {
        // A different filesystem (the data array) → fresh target disks.
        let fs = btrfs_fs("4e9169ee-0de2-4cb8-bab9-a1b109ea26cc",
            vec![fs_member("/dev/nvme0n1"), fs_member("/dev/nvme2n1")],
            Some("raid0"), Some("raid1"));
        let entries = vec![tree_src("data", "/mnt/data", Some(fs), None, "btrfs-send", true)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        assert_eq!(plans.len(), 1);
        match &plans[0] {
            AuxPlan::FreshFs { name, members, data_raid, meta_raid, uuid, .. } => {
                assert_eq!(name, "data");
                assert_eq!(*members, 2);
                assert_eq!(data_raid.as_deref(), Some("raid0"));
                assert_eq!(meta_raid.as_deref(), Some("raid1"));
                assert_eq!(uuid, "4e9169ee-0de2-4cb8-bab9-a1b109ea26cc");
            }
            other => panic!("expected FreshFs, got {other:?}"),
        }
    }

    #[test]
    fn plan_aux_empty_subvol_is_treated_as_top_level() {
        // `subvol: ""` (a data error — btrfs names are never empty) on a
        // separate fs must normalize to top-level (FreshFs subvol None), not
        // an empty rename target.
        let fs = btrfs_fs("4e9169ee-0de2-4cb8-bab9-a1b109ea26cc",
            vec![fs_member("/dev/nvme0n1"), fs_member("/dev/nvme2n1")],
            Some("raid0"), Some("raid1"));
        let entries = vec![tree_src("data", "/mnt/data", Some(fs), Some(""), "btrfs-send", true)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        match &plans[0] {
            AuxPlan::FreshFs { subvol, .. } => assert!(subvol.is_none(), "empty subvol → top-level, got {subvol:?}"),
            other => panic!("expected FreshFs, got {other:?}"),
        }
        // Same on the OS filesystem → top-level → Manual (content in rootfs stream).
        let fs_root = btrfs_fs(ROOT_UUID, vec![fs_member("/dev/nvme1n1p3")], Some("single"), Some("single"));
        let entries = vec![tree_src("x", "/mnt/x", Some(fs_root), Some("   "), "btrfs-send", true)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        assert!(matches!(&plans[0], AuxPlan::Manual { .. }), "whitespace subvol on root fs → manual");
    }

    #[test]
    fn plan_aux_nested_subvol_is_manual() {
        let fs = btrfs_fs(ROOT_UUID, vec![fs_member("/dev/nvme1n1p3")], Some("single"), Some("single"));
        let entries = vec![tree_src("machines", "/var/lib/machines", Some(fs), Some("var/lib/machines"), "btrfs-send", true)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        assert!(matches!(&plans[0], AuxPlan::Manual { .. }), "nested subvol needs manual placement");
    }

    #[test]
    fn plan_aux_top_level_on_root_fs_is_manual() {
        // Top-level capture on the OS filesystem → already in the rootfs stream.
        let fs = btrfs_fs(ROOT_UUID, vec![fs_member("/dev/nvme1n1p3")], Some("single"), Some("single"));
        let entries = vec![tree_src("roottop", "/mnt/sometop", Some(fs), None, "btrfs-send", true)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        assert!(matches!(&plans[0], AuxPlan::Manual { .. }), "top-level on root fs is manual");
    }

    #[test]
    fn plan_aux_skips_os_boot_and_bare_metal() {
        let fs = btrfs_fs(ROOT_UUID, vec![fs_member("/dev/nvme1n1p3")], Some("single"), Some("single"));
        let entries = vec![
            tree_src("rootfs", "/", Some(fs.clone()), Some("root"), "btrfs-send", true),
            tree_src("boot", "/boot", Some(fs.clone()), None, "btrfs-send", true),
            MSource { name: "gpt".into(), source: "/dev/nvme1n1".into(), category: "os".into(), kind: "gpt".into(), fs: None, subvol: None, methods: vec![] },
            MSource { name: "efi".into(), source: "efi".into(), category: "os".into(), kind: "efi".into(), fs: None, subvol: None, methods: vec![] },
            MSource { name: "creds".into(), source: "creds".into(), category: "extra".into(), kind: "creds".into(), fs: None, subvol: None, methods: vec![] },
        ];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        assert!(plans.is_empty(), "OS/boot/bare-metal/creds must not appear: {plans:?}");
    }

    #[test]
    fn plan_aux_borg_only_is_manual() {
        // Only a borg archive (no btrfs stream) → manual extraction hint.
        let fs = btrfs_fs("4e9169ee-0de2-4cb8-bab9-a1b109ea26cc", vec![fs_member("/dev/nvme0n1")], Some("raid0"), Some("raid1"));
        let entries = vec![tree_src("data", "/mnt/data", Some(fs), None, "borg", true)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        match &plans[0] {
            AuxPlan::Manual { reason, .. } => assert!(reason.contains("borg"), "hint should mention borg: {reason}"),
            other => panic!("expected Manual, got {other:?}"),
        }
    }

    #[test]
    fn plan_aux_missing_root_uuid_is_manual() {
        // keel/2 manifest or unresolved root UUID → cannot classify.
        let fs = btrfs_fs("4e9169ee-0de2-4cb8-bab9-a1b109ea26cc", vec![fs_member("/dev/nvme0n1")], Some("raid0"), Some("raid1"));
        let entries = vec![tree_src("data", "/mnt/data", Some(fs), None, "btrfs-send", true)];
        let plans = plan_aux(&entries, None);
        assert!(matches!(&plans[0], AuxPlan::Manual { .. }), "no root uuid → manual");
    }

    #[test]
    fn plan_aux_no_fs_identity_is_manual() {
        // keel/2 manifest without an `fs` block → manual placement.
        let entries = vec![tree_src("data", "/mnt/data", None, None, "btrfs-send", true)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        assert!(matches!(&plans[0], AuxPlan::Manual { .. }), "no fs identity → manual");
    }

    #[test]
    fn plan_aux_non_btrfs_without_tar_is_manual() {
        // xfs source whose only artifact is a btrfs stream (nonsensical combo,
        // but a hand-edited/old manifest could carry it) → manual naming xfs.
        let mut fs = btrfs_fs("some-uuid", vec![fs_member("/dev/sda1")], None, None);
        fs.fstype = "xfs".into();
        let entries = vec![tree_src("x", "/mnt/x", Some(fs), None, "btrfs-send", true)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        match &plans[0] {
            AuxPlan::Manual { reason, .. } => assert!(reason.contains("xfs"), "hint should name the fstype: {reason}"),
            other => panic!("expected Manual, got {other:?}"),
        }
    }

    #[test]
    fn plan_aux_xfs_with_tar_is_fresh_generic() {
        // Separate xfs filesystem with a tar archive → automatic single-device
        // restore block (FreshGeneric), UUID + label carried through.
        let mut fs = btrfs_fs("xfs-uuid-123", vec![fs_member("/dev/sda2")], None, None);
        fs.fstype = "xfs".into();
        fs.label = Some("datadx".into());
        let entries = vec![tree_src("x", "/mnt/x", Some(fs), None, "tar", true)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        match &plans[0] {
            AuxPlan::FreshGeneric { engine, fstype, uuid, label, artifact, .. } => {
                assert_eq!(engine, "tar");
                assert_eq!(fstype, "xfs");
                assert_eq!(uuid, "xfs-uuid-123");
                assert_eq!(label.as_deref(), Some("datadx"));
                assert!(!artifact.is_empty());
            }
            other => panic!("expected FreshGeneric, got {other:?}"),
        }
    }

    #[test]
    fn plan_aux_ext4_prefers_tar_over_squashfs() {
        // Both archives present → tar wins (priority order, not manifest order).
        let mut fs = btrfs_fs("ext4-uuid", vec![fs_member("/dev/sdb1")], None, None);
        fs.fstype = "ext4".into();
        let mut s = tree_src("srv", "/srv", Some(fs), None, "squashfs", true);
        s.methods.insert(
            0,
            MMethod { engine: "squashfs".into(), ok: true, stream_rel: Some("extra/srv.squashfs".into()), extra: Default::default() },
        );
        // methods = [squashfs(manifest-first), tar]; tar must still win.
        s.methods.push(MMethod { engine: "tar".into(), ok: true, stream_rel: Some("extra/srv.tar.zst".into()), extra: Default::default() });
        let plans = plan_aux(&[s], Some(ROOT_UUID));
        match &plans[0] {
            AuxPlan::FreshGeneric { engine, .. } => assert_eq!(engine, "tar", "tar preferred over squashfs"),
            other => panic!("expected FreshGeneric, got {other:?}"),
        }
    }

    #[test]
    fn plan_aux_ext4_same_fs_as_root_is_into_root_fs() {
        // ext4 aux on the SAME filesystem as the OS root lives inside the
        // restored root — unpack into $MROOT/<source path>, not its own disk.
        let mut fs = btrfs_fs(ROOT_UUID, vec![fs_member("/dev/nvme1n1p3")], None, None);
        fs.fstype = "ext4".into();
        let entries = vec![tree_src("srv", "/srv", Some(fs), None, "tar", true)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        match &plans[0] {
            AuxPlan::IntoRootFs { engine, fstype, target, artifact, .. } => {
                assert_eq!(engine, "tar");
                assert_eq!(fstype, "ext4");
                assert_eq!(target, "srv", "leading slash stripped");
                assert!(!artifact.is_empty());
            }
            other => panic!("expected IntoRootFs, got {other:?}"),
        }
        // Nested source path keeps its structure.
        let mut fs2 = btrfs_fs(ROOT_UUID, vec![fs_member("/dev/nvme1n1p3")], None, None);
        fs2.fstype = "xfs".into();
        let entries = vec![tree_src("varlib", "/var/lib/data", Some(fs2), None, "tar", true)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        match &plans[0] {
            AuxPlan::IntoRootFs { target, .. } => assert_eq!(target, "var/lib/data"),
            other => panic!("expected IntoRootFs, got {other:?}"),
        }
    }

    #[test]
    fn plan_aux_ext4_multi_member_is_manual() {
        // >1 member under ext4 = stacked array (mdraid/LVM) — out of scope.
        let mut fs = btrfs_fs("ext4-uuid", vec![fs_member("/dev/md0")], None, None);
        fs.fstype = "ext4".into();
        fs.members = vec![fs_member("/dev/md0"), fs_member("/dev/sdb1")];
        let entries = vec![tree_src("x", "/mnt/x", Some(fs), None, "tar", true)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        match &plans[0] {
            AuxPlan::Manual { reason, .. } => assert!(reason.contains("stacked"), "reason should explain: {reason}"),
            other => panic!("expected Manual, got {other:?}"),
        }
    }

    #[test]
    fn plan_aux_zfs_is_manual_with_hint() {
        // zfs has no generator yet — manual hint must name zfs + the artifact.
        let mut fs = btrfs_fs("tank-uuid", vec![fs_member("/dev/sda")], None, None);
        fs.fstype = "zfs".into();
        let entries = vec![tree_src("tankdata", "/tank/data", Some(fs), None, "tar", true)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        match &plans[0] {
            AuxPlan::Manual { reason, .. } => {
                assert!(reason.contains("zfs"), "hint should name the fstype: {reason}");
                assert!(reason.contains("unpack"), "hint should say how to unpack: {reason}");
            }
            other => panic!("expected Manual, got {other:?}"),
        }
    }

    #[test]
    fn plan_aux_failed_method_is_manual() {
        // No successful packaged method → nothing to restore.
        let fs = btrfs_fs("4e9169ee-0de2-4cb8-bab9-a1b109ea26cc", vec![fs_member("/dev/nvme0n1")], Some("raid0"), Some("raid1"));
        let entries = vec![tree_src("data", "/mnt/data", Some(fs), None, "btrfs-send", false)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        assert!(matches!(&plans[0], AuxPlan::Manual { .. }), "failed method → manual");
    }
}

#[cfg(test)]
mod gen_tests {
    use super::*;

    /// Synthetic day dir: manifest + gpt capture files (generate() reads the
    /// manifest and the gpt layout, never the stream contents).
    fn synth_day(tag: &str, manifest: &str) -> std::path::PathBuf {
        let day = std::env::temp_dir().join(format!("keel-gen-test-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&day);
        std::fs::create_dir_all(day.join("boot/gpt-test")).unwrap();
        std::fs::write(day.join("boot/gpt-test/gpt.txt"), "label: gpt\n").unwrap();
        std::fs::write(
            day.join("boot/gpt-test/gpt.info.yaml"),
            r#"disk: /dev/test
size_bytes: 1000000000
partitions:
- num: 1
  start: 2048
  size: 1000000
  fstype: vfat
  uuid: AAAA-1111
  role: efi
- num: 2
  start: 1024000
  size: 1000000
  fstype: ""
  role: swap
- num: 3
  start: 2048000
  size: 900000000
  fstype: btrfs
  uuid: BBBB-2222
  role: root
"#,
        )
        .unwrap();
        std::fs::write(day.join("manifest.yaml"), manifest).unwrap();
        day
    }

    const OS_GPT_MANIFEST: &str = r#"host: test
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
"#;

    #[test]
    fn tool_lists_per_fstype_and_engine() {
        assert_eq!(tools_for_fstype("btrfs"), ["btrfs", "mkfs.btrfs", "btrfstune"]);
        assert_eq!(tools_for_fstype("swap"), ["mkswap"]);
        assert!(tools_for_fstype("f2fs").is_empty());
        assert_eq!(engine_tools("btrfs-send"), ["btrfs", "zstd"]);
        assert_eq!(engine_tools("squashfs"), ["unsquashfs"]);
        assert!(engine_tools("plain").is_empty());
        assert!(BASE_TOOLS.contains(&"findmnt"));
        assert!(BASE_TOOLS.contains(&"partprobe"));
    }

    #[test]
    fn generated_script_bootstraps_deps_before_any_destruction() {
        let day = synth_day("deps", OS_GPT_MANIFEST);
        let s = generate(&day).unwrap();
        let _ = std::fs::remove_dir_all(&day);

        // the bootstrap block exists and carries the computed tool list
        assert!(s.contains("DEPENDENCY BOOTSTRAP"));
        assert!(s.contains("mkfs.btrfs"), "btrfs partition → mkfs.btrfs in NEEDED");
        assert!(s.contains("btrfstune"));
        assert!(s.contains("mkswap"), "swap partition → mkswap in NEEDED");
        assert!(s.contains("mkfs.vfat"), "vfat ESP → mkfs.vfat in NEEDED");
        assert!(s.contains("zstd"), "btrfs-send stream → zstd in NEEDED");
        assert!(s.contains("findmnt") && s.contains("partprobe"));
        // package mapping for the tools that live in other packages
        assert!(s.contains("btrfs-progs") && s.contains("util-linux") && s.contains("parted"));
        // offline path is documented in the die message
        assert!(s.contains("tools-portable/bin"));

        // ORDER is the whole point: root check → bootstrap → (safety guards) →
        // confirmation → WIPE. Anything destructive after a failed bootstrap.
        let root = s.find("must run as root").expect("root check");
        let boot = s.find("DEPENDENCY BOOTSTRAP").expect("bootstrap");
        let guards = s.find("is not a whole disk").expect("safety");
        let confirm = s.find("THIS WILL DESTROY").expect("confirmation");
        let wipe = s.find("WIPE + LAYOUT").expect("wipe");
        assert!(root < boot && boot < guards && guards < confirm && confirm < wipe);
    }

    #[test]
    fn generated_script_has_no_doubled_brace_leaks() {
        // `${{` in the OUTPUT means a token written for format!() brace-escaping
        // leaked through a .replace() template verbatim (the `${{m# }}` bug in
        // the dependency bootstrap → runtime "Bad substitution" on the lab PC).
        // `bash -n` cannot catch that class: bad substitution is a RUNTIME error,
        // so the syntax check passes and the script dies mid-run. Assert directly.
        let day = synth_day("braces", OS_GPT_MANIFEST);
        let s = generate(&day).unwrap();
        let _ = std::fs::remove_dir_all(&day);
        assert!(!s.contains("${{"), "double-brace template leak in generated script");
    }

    #[test]
    fn generated_script_freshfs_packaged_unpacks_into_resolved_mount() {
        // TODO #19 + the $mountpt bug: a separate-device btrfs source captured
        // only as squashfs must unpack into the RESOLVED mount point. The
        // template carries the mount point as a literal token — there is no
        // $mountpt bash variable, and a bare `$mountpt` expands to empty at
        // runtime (unsquashfs would write to /data instead).
        let manifest = r#"host: test
completed_utc: 2026-01-01T00:00:00Z
complete: true
entries:
- name: rootfs
  source: /
  category: os
  kind: tree
  fs:
    fstype: btrfs
    uuid: BBBB-2222
    members:
    - device: /dev/nvme0n1
  methods:
  - engine: btrfs-send
    ok: true
    stream_rel: os/rootfs.zst
- name: data
  source: /mnt/data2
  category: extra
  kind: tree
  subvol: data
  fs:
    fstype: btrfs
    uuid: 4e9169ee-0de2-4cb8-bab9-a1b109ea26cc
    members:
    - device: /dev/nvme1n1p4
  methods:
  - engine: squashfs
    ok: true
    stream_rel: extra/data.squashfs
- name: gpt
  source: gpt
  category: boot
  kind: gpt
  methods:
  - engine: plain
    ok: true
    extra:
      capture_rel: boot/gpt-test
"#;
        let day = synth_day("freshpack", manifest);
        let s = generate(&day).unwrap();
        let _ = std::fs::remove_dir_all(&day);
        assert!(
            s.contains("unsquashfs -d \"/mnt/keel-data/data\" \"extra/data.squashfs\""),
            "packaged FreshFs must unpack into the resolved mount point, got:\n{s}"
        );
        assert!(!s.contains("$mountpt"), "no $mountpt bash variable exists in the template");
        assert!(!s.contains("${{"), "no template brace leaks");
    }

    #[test]
    fn mkfs_branches_use_valid_tool_flags() {
        // The lab-PC smoke test died on `mkfs.vfat -F 32 -q`: dosfstools has
        // no -q (and no -L — vfat labels are -n, volume IDs -i). tune2fs
        // likewise has no -q (that's mke2fs), and the old `|| true` would
        // have swallowed the failure silently: an unstamped UUID breaks the
        // restored fstab and drops first boot into emergency shell. Pin the
        // flags every branch passes to the real tools.
        let day = synth_day("mkfs-flags", OS_GPT_MANIFEST);
        let s = generate(&day).unwrap();
        let _ = std::fs::remove_dir_all(&day);

        // vfat: label via -n, FAT serial → volume ID via -i; never -q/-L/-F
        assert!(s.contains("mkfs.vfat $VFAT \"$dev\""), "vfat invocation pinned");
        assert!(!s.contains("mkfs.vfat -F 32 -q"), "dosfstools has no -q");
        assert!(
            s.contains("VFAT=\"$VFAT -i $(printf '%s' \"$uuid\" | tr -d '-' | tr 'a-f' 'A-F')\""),
            "FAT serial → 8-hex volume ID"
        );
        assert!(
            s.contains("VFAT=\"-n $(printf '%.11s' \"$label\")\""),
            "vfat label truncated to the 11 chars dosfstools accepts"
        );
        assert!(s.contains("WARN: vfat UUID"), "non-XXXX-XXXX vfat UUID warns loudly");

        // ext4: mke2fs keeps -F -q, but tune2fs must NOT get -q
        assert!(s.contains("mkfs.ext4 -F -q $LFLAG \"$dev\""));
        assert!(!s.contains("tune2fs -q"), "tune2fs has no -q");
        assert!(s.contains("tune2fs -U \"$uuid\" \"$dev\""));

        // xfs: -f -q -L are all valid per mkfs.xfs usage
        assert!(s.contains("mkfs.xfs -f -q $LFLAG \"$dev\""));
        assert!(s.contains("xfs_admin -U \"$uuid\" \"$dev\""));

        // btrfs + swap — btrfstune needs -f or it prompts/cancels
        assert!(s.contains("mkfs.btrfs -f -q $LFLAG \"$dev\""));
        assert!(s.contains("btrfstune -f -U \"$uuid\" \"$dev\""), "btrfstune must not prompt");
        assert!(s.contains("mkswap -U \"$uuid\" \"$dev\""));

        // UUID-stamp failures are loud, never a silent `|| true`
        assert!(s.contains("WARN: could not stamp btrfs UUID"));
        assert!(s.contains("WARN: could not stamp ext4 UUID"));
        assert!(s.contains("WARN: could not stamp xfs UUID"));
    }

    #[test]
    fn part_num_from_device_parses_partition_suffixes() {
        assert_eq!(part_num_from_device("/dev/nvme0n1p3"), Some(3));
        assert_eq!(part_num_from_device("/dev/nvme0n1p10"), Some(10));
        assert_eq!(part_num_from_device("/dev/mmcblk0p2"), Some(2));
        assert_eq!(part_num_from_device("/dev/sda3"), Some(3));
        assert_eq!(part_num_from_device("/dev/vdb2"), Some(2));
        assert_eq!(part_num_from_device("/dev/xvda1"), Some(1));
        // whole disks: the trailing digits are the instance, not a partition
        assert_eq!(part_num_from_device("/dev/sda"), None);
        assert_eq!(part_num_from_device("/dev/nvme0n1"), None);
        assert_eq!(part_num_from_device("/dev/disk/by-partuuid/deadc0de1234"), None);
    }

    /// Like synth_day, but the GPT capture omits per-partition uuids — the
    /// real keel/3 shape, where identities come only from the manifest.
    fn synth_day_nouuid(tag: &str, manifest: &str) -> std::path::PathBuf {
        let day = std::env::temp_dir().join(format!("keel-gen-test-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&day);
        std::fs::create_dir_all(day.join("boot/gpt-test")).unwrap();
        std::fs::write(day.join("boot/gpt-test/gpt.txt"), "label: gpt\n").unwrap();
        std::fs::write(
            day.join("boot/gpt-test/gpt.info.yaml"),
            r#"disk: /dev/test
size_bytes: 1000000000
partitions:
- num: 1
  start: 2048
  size: 1000000
  fstype: vfat
  role: efi
- num: 2
  start: 1024000
  size: 1000000
  fstype: ""
  role: swap
- num: 3
  start: 2048000
  size: 900000000
  fstype: btrfs
  role: root
"#,
        )
        .unwrap();
        std::fs::write(day.join("manifest.yaml"), manifest).unwrap();
        day
    }

    /// Real bedroom-pc shape: keel/3 capture without uuids, identities in
    /// the manifest `fs:` blocks with member device paths.
    const FS_IDENT_MANIFEST: &str = r#"host: test
completed_utc: 2026-01-01T00:00:00Z
complete: true
entries:
- name: rootfs
  source: /
  category: os
  kind: tree
  fs:
    fstype: btrfs
    uuid: 627aed4d-8373-4a13-8085-e35c19b8f6c3
    label: fedora
    members:
    - device: /dev/nvme0n1p3
  methods:
  - engine: btrfs-send
    ok: true
    stream_rel: os/rootfs.zst
- name: esp
  source: /boot/efi
  category: boot
  kind: tree
  fs:
    fstype: vfat
    uuid: 3212-5144
    members:
    - device: /dev/nvme0n1p1
  methods:
  - engine: tar
    ok: true
    stream_rel: boot/esp.tar.zst
- name: gpt
  source: gpt
  category: boot
  kind: gpt
  methods:
  - engine: plain
    ok: true
    extra:
      capture_rel: boot/gpt-test
"#;

    #[test]
    fn mkfs_one_calls_carry_manifest_fs_identities() {
        // The keel/3 GPT capture stores no per-partition UUIDs — the lab-PC
        // run generated `mkfs_one ... ""` for every partition. Unstamped
        // UUIDs break the restored fstab and the ESP's grub.cfg, dropping
        // first boot into an emergency shell. Pin the wiring: manifest
        // uuid/label (matched via the member device path) must reach the
        // generated calls.
        let day = synth_day_nouuid("fs-ident", FS_IDENT_MANIFEST);
        let s = generate(&day).unwrap();
        let _ = std::fs::remove_dir_all(&day);

        assert!(
            s.contains("mkfs_one \"${DISK}p1\" \"vfat\" \"EFI-SYSTEM\" \"3212-5144\""),
            "ESP: manifest FAT serial stamped, role-default label kept"
        );
        assert!(
            s.contains("mkfs_one \"${DISK}p3\" \"btrfs\" \"fedora\" \"627aed4d-8373-4a13-8085-e35c19b8f6c3\""),
            "root: manifest label + uuid stamped"
        );
        assert!(
            s.contains("mkfs_one \"${DISK}p2\" \"swap\" \"\" \"\""),
            "swap without an fs identity stays unstamped"
        );
    }

    const NESTED_MANIFEST: &str = r#"host: test
completed_utc: 2026-01-01T00:00:00Z
complete: true
entries:
- name: rootfs
  source: /
  category: os
  kind: tree
  subvol: root
  methods:
  - engine: btrfs-send
    ok: true
    stream_rel: os/rootfs.zst
  - engine: btrfs-send
    ok: true
    stream_rel: os/rootfs--mnt_data.zst
    extra:
      subvol: mnt/data
      abs: /mnt/data
  - engine: btrfs-send
    ok: false
    stream_rel: os/rootfs--swap.zst
    error: snapshot failed
- name: gpt
  source: gpt
  category: boot
  kind: gpt
  methods:
  - engine: plain
    ok: true
    extra:
      capture_rel: boot/gpt-test
"#;

    #[test]
    fn nested_streams_restore_as_named_subvols() {
        let day = synth_day("nested", NESTED_MANIFEST);
        let s = generate(&day).unwrap();
        let _ = std::fs::remove_dir_all(&day);

        // the ok nested stream is received into the fs-top mount and renamed
        // to its captured subvolume name (multi-level: parent dir created)
        assert!(
            s.contains("keel_recv_rename \"os/rootfs--mnt_data.zst\" \"$TOPMNT\" \"mnt/data\""),
            "nested stream must be placed as named subvolume; got:\n{s}"
        );
        // the helper must create the parent for multi-level names
        assert!(s.contains("mkdir -p \"$(dirname \"$topmnt/$target\")\""));
        // the root stream still goes first, into the captured name 'root'
        assert!(s.contains("keel_recv_rename \"os/rootfs.zst\" \"$TOPMNT\" \"root\""));
        // the FAILED nested stream must not be referenced at all
        assert!(!s.contains("os/rootfs--swap.zst"), "failed nested stream must not be placed");
    }

    #[test]
    fn recv_rename_snapshots_instead_of_bogus_rename() {
        // btrfs-progs has NO `subvolume rename` subcommand (bug #6: the lab PC
        // restore died with a usage dump). The helper must CoW-snapshot to the
        // target name and delete the received copy instead.
        let day = synth_day("rename-fix", NESTED_MANIFEST);
        let s = generate(&day).unwrap();
        let _ = std::fs::remove_dir_all(&day);
        assert!(
            !s.contains("subvolume rename"),
            "btrfs-progs has no 'subvolume rename'; got:\n{s}"
        );
        assert!(s.contains("btrfs subvolume snapshot \"$topmnt/$new\" \"$topmnt/$target\""));
        assert!(s.contains("btrfs subvolume delete \"$topmnt/$new\""));
    }

    #[test]
    fn stream_restores_pipe_through_pv_progress() {
        // pv in the old backup scripts' format, with -f so pv ≥1.12 still
        // prints when stderr is piped/tee'd into RESTORE.log (it goes silent
        // on a non-tty otherwise). pv is a required tool the bootstrap
        // installs before the first destructive step.
        assert!(BASE_TOOLS.contains(&"pv"), "pv must be in BASE_TOOLS");
        let day = synth_day("pv-progress", NESTED_MANIFEST);
        let s = generate(&day).unwrap();
        let _ = std::fs::remove_dir_all(&day);
        assert!(s.contains("pv -f -u shaded"));
        assert!(s.contains("%{bar-shaded}"), "old backup scripts' pv format");
        assert!(s.contains("keel_pv \"$art\" | zstd -dc | btrfs receive \"$topmnt\""));
        // no raw zstd-decompress pipeline may remain — every stream goes
        // through keel_pv first (cat fallback when pv is absent)
        assert!(
            !s.contains("zstd -dc \""),
            "every zstd pipeline must be prefixed by keel_pv; got:\n{s}"
        );
    }

    #[test]
    fn chroot_provisioning_progress_and_real_grub_cfg() {
        // lab-PC run 2026-12-13: --regenerate-all showed no per-kernel progress,
        // and modern Fedora refuses grub2-mkconfig -o /boot/efi/EFI/fedora/grub.cfg
        // (the ESP file is a chainload wrapper). Also: stale /mnt/keel-* mounts
        // from an interrupted run must be cleaned before the mounted-disk guard,
        // and the finish message must not leak literal \n through echo.
        let day = synth_day("postprov", OS_GPT_MANIFEST);
        let s = generate(&day).unwrap();
        let _ = std::fs::remove_dir_all(&day);
        assert!(s.contains("initramfs: kernel $i/$n"), "per-kernel progress");
        assert!(!s.contains("dracut --regenerate-all"), "silent --regenerate-all replaced by the loop");
        assert!(!s.contains("/boot/efi/EFI/fedora/grub.cfg"), "ESP wrapper must not be written");
        assert!(s.contains("grub2-mkconfig -o /boot/grub2/grub.cfg"));
        assert!(!s.contains(r#"wait it out.\n"#), "literal backslash-n leaked into the finish message");
        let guard = s.find("is not a whole disk").expect("guard");
        let cleanup = s.find("/mnt/keel-top /mnt/keel-root /mnt/keel-aux").expect("stale-mount cleanup");
        assert!(cleanup < guard, "stale keel mounts cleaned before the guard");
        // /dev/log hand-off (dracut's "No '/dev/log'" noise): bind-mounted
        // when the live image has one, unmounted before /dev itself.
        assert!(s.contains("[ -e /dev/log ] && mount --bind /dev/log \"$MROOT/dev/log\""));
        let logun = s.find("if mountpoint -q \"$MROOT/dev/log\"").expect("/dev/log unmount");
        let devun = s.find("if mountpoint -q \"$MROOT/dev\"; then").expect("/dev unmount");
        assert!(logun < devun, "/dev/log unmounted before /dev");
        // the chroot runs /usr/bin/sh — /bin/sh does not exist on every distro
        assert!(s.contains("chroot \"$MROOT\" /usr/bin/sh -c '"));
        // the SELinux finish message is gated on the relabel actually queued
        assert!(s.contains("touch /.autorelabel && touch /.keel-autorelabel-queued"));
        assert!(s.contains("if [ -e \"$MROOT/.keel-autorelabel-queued\" ]"));
    }

    #[test]
    fn provisioning_is_distro_agnostic() {
        // dracut is Fedora/RHEL/SUSE — Debian family uses update-initramfs,
        // Arch uses mkinitcpio; the grub entry point is update-grub on the
        // Debian family, grub2-mkconfig elsewhere. Detection happens inside
        // the chroot (the restored system's own tooling decides), every
        // branch keeps visible progress, and a missing tool is a loud skip.
        let day = synth_day("distro", OS_GPT_MANIFEST);
        let s = generate(&day).unwrap();
        let _ = std::fs::remove_dir_all(&day);

        assert!(s.contains("command -v dracut"), "dracut branch (Fedora/RHEL/SUSE)");
        assert!(s.contains("dracut -f \"/boot/initramfs-$k.img\" \"$k\""), "per-kernel dracut");
        assert!(s.contains("command -v update-initramfs"), "update-initramfs branch (Debian/Ubuntu)");
        assert!(s.contains("update-initramfs -u -k \"$k\""), "per-kernel update-initramfs");
        assert!(s.contains("command -v mkinitcpio"), "mkinitcpio branch (Arch)");
        assert!(s.contains("mkinitcpio -P || mkinitcpio -a"), "mkinitcpio all-presets invocation (with old-version fallback)");
        assert!(s.contains("command -v update-grub"), "update-grub branch (Debian family)");
        assert!(s.contains("grub2-mkconfig -o /boot/grub2/grub.cfg"), "grub2-mkconfig branch (Fedora/Arch/SUSE)");
        assert!(s.contains("no initramfs tool in the restored system"), "loud skip when no initramfs tool exists");
        assert!(s.contains("no grub tool in the restored system"), "loud skip when no grub tool exists");
        // SELinux relabel only where SELinux exists
        assert!(s.contains("[ -e /etc/selinux ] || command -v setfiles"), "relabel gated on SELinux existing");
        // the old Fedora-only hardcoding is gone
        assert!(!s.contains("dracut --regenerate-all"), "no silent --regenerate-all");
        assert!(!s.contains("/boot/efi/EFI/fedora/grub.cfg"), "ESP wrapper never written");
        assert!(!s.contains("${{"), "no template brace leaks");
    }

    // --- method coverage: tar / squashfs roots + packaged aux placement ----
    // (Kyo 2026-12-13: "tar restore for root and home and extras should be
    // tested — other methods, too")

    /// A day where `/` was captured ONLY with tar (methods: [tar], or a root
    /// keel could not stream). The restore must mount the partition plainly
    /// and unpack the archive into it — no btrfs receive, no subvol mounts.
    const TAR_ROOT_MANIFEST: &str = r#"host: test
completed_utc: 2026-01-01T00:00:00Z
complete: true
entries:
- name: rootfs
  source: /
  category: os
  kind: tree
  fs:
    fstype: btrfs
    uuid: BBBB-2222
    members:
    - device: /dev/nvme0n1p3
  methods:
  - engine: tar
    ok: true
    stream_rel: os/rootfs.tar.zst
- name: gpt
  source: gpt
  category: boot
  kind: gpt
  methods:
  - engine: plain
    ok: true
    extra:
      capture_rel: boot/gpt-test
"#;

    #[test]
    fn tar_root_restores_by_unpacking_into_the_fresh_mount() {
        let day = synth_day("tar-root", TAR_ROOT_MANIFEST);
        let s = generate(&day).unwrap();
        let _ = std::fs::remove_dir_all(&day);

        assert!(s.contains("# --- MOUNT + RESTORE OS (tar)"), "tar root section header");
        // plain mount — no subvolid=5 / subvol= btrfs options for a tar root
        assert!(s.contains("mount \"${DISK}p3\" \"$MROOT\""));
        assert!(!s.contains("subvolid=5"), "tar root must not use btrfs subvolume mounts");
        // pv-wrapped zstd|tar unpack into $MROOT, numeric owner preserved
        assert!(
            s.contains("keel_pv \"os/rootfs.tar.zst\" | zstd -dc | tar -x -C \"$MROOT\" --numeric-owner"),
            "tar root unpack pipeline; got:\n{s}"
        );
        assert!(!s.contains("btrfs receive"), "no btrfs receive for a tar root");
        assert!(!s.contains("${{"), "no template brace leaks");
    }

    #[test]
    fn os_engine_priority_prefers_btrfs_send_over_packaged() {
        // Same day with BOTH a btrfs stream and a tar archive for `/`:
        // btrfs-send wins (exact fs semantics), tar stays the fallback.
        let m = TAR_ROOT_MANIFEST.replace(
            "  - engine: tar\n    ok: true\n    stream_rel: os/rootfs.tar.zst\n",
            "  - engine: tar\n    ok: true\n    stream_rel: os/rootfs.tar.zst\n  - engine: btrfs-send\n    ok: true\n    stream_rel: os/rootfs-send.zst\n",
        );
        let day = synth_day("tar-prio", &m);
        let s = generate(&day).unwrap();
        let _ = std::fs::remove_dir_all(&day);
        assert!(s.contains("btrfs receive"), "btrfs-send wins the priority");
        assert!(!s.contains("os/rootfs.tar.zst"), "the tar fallback must not also be placed");
        assert!(!s.contains("tar -x -C \"$MROOT\""), "no tar unpack when btrfs-send exists");
    }

    #[test]
    fn squashfs_root_restores_with_unsquashfs() {
        let m = TAR_ROOT_MANIFEST
            .replace("engine: tar", "engine: squashfs")
            .replace("os/rootfs.tar.zst", "os/rootfs.squashfs");
        let day = synth_day("sqsh-root", &m);
        let s = generate(&day).unwrap();
        let _ = std::fs::remove_dir_all(&day);
        assert!(s.contains("# --- MOUNT + RESTORE OS (squashfs)"));
        assert!(
            s.contains("unsquashfs -d \"$MROOT\" \"os/rootfs.squashfs\""),
            "squashfs root unpack; got:\n{s}"
        );
        assert!(!s.contains("zstd -dc"), "squashfs needs no zstd pipeline");
        assert!(!s.contains("subvolid=5"), "squashfs root needs no subvolume mounts");
    }

    /// Packaged-only day (TODO #19): root as tar, same-fs `home` as tar and
    /// `srv` as squashfs — no btrfs streams anywhere. Every source must still
    /// land fully automatically.
    const PACKAGED_HOME_MANIFEST: &str = r#"host: test
completed_utc: 2026-01-01T00:00:00Z
complete: true
entries:
- name: rootfs
  source: /
  category: os
  kind: tree
  subvol: root
  fs:
    fstype: btrfs
    uuid: BBBB-2222
    members:
    - device: /dev/nvme0n1p3
  methods:
  - engine: tar
    ok: true
    stream_rel: os/rootfs.tar.zst
- name: home
  source: /home
  category: home
  kind: tree
  subvol: home
  fs:
    fstype: btrfs
    uuid: BBBB-2222
    members:
    - device: /dev/nvme0n1p3
  methods:
  - engine: tar
    ok: true
    stream_rel: home/home.tar.zst
- name: srv
  source: /srv
  category: extra
  kind: tree
  subvol: srv
  fs:
    fstype: btrfs
    uuid: BBBB-2222
    members:
    - device: /dev/nvme0n1p3
  methods:
  - engine: squashfs
    ok: true
    stream_rel: extra/srv.squashfs
- name: gpt
  source: gpt
  category: boot
  kind: gpt
  methods:
  - engine: plain
    ok: true
    extra:
      capture_rel: boot/gpt-test
"#;

    #[test]
    fn packaged_home_and_extras_place_without_btrfs_streams() {
        let day = synth_day("pkg-home", PACKAGED_HOME_MANIFEST);
        let s = generate(&day).unwrap();
        let _ = std::fs::remove_dir_all(&day);

        // home: tar-only same-fs subvolume → create the subvolume on the OS
        // disk and unpack the archive into it (pv-wrapped).
        assert!(
            s.contains("btrfs subvolume create \"$AUXMNT/home\""),
            "packaged home must get its subvolume created; got:\n{s}"
        );
        assert!(
            s.contains("keel_pv \"home/home.tar.zst\" | zstd -dc | tar -x -C \"$AUXMNT/home\" --numeric-owner"),
            "home tar unpacks into the new subvolume"
        );
        // srv: squashfs-only same-fs subvolume → unsquashfs into it
        assert!(s.contains("btrfs subvolume create \"$AUXMNT/srv\""));
        assert!(s.contains("unsquashfs -d \"$AUXMNT/srv\" \"extra/srv.squashfs\""));
        // both need the fs-top mount to create subvolumes
        assert!(s.contains("mount -o subvolid=5 \"${DISK}p3\" \"$AUXMNT\""));
        // the OS root itself is still a tar unpack into a plain mount
        assert!(
            s.contains("keel_pv \"os/rootfs.tar.zst\" | zstd -dc | tar -x -C \"$MROOT\" --numeric-owner"),
            "tar root unpack alongside packaged aux"
        );
        assert!(!s.contains("${{"), "no template brace leaks");
    }

    /// Separate-device trees captured with tar only: an ext4 tree (fresh
    /// single-device target) and a btrfs tree (fresh target, named subvolume).
    /// Identities must be stamped with valid flags; archives unpacked.
    const SEPARATE_FS_MANIFEST: &str = r#"host: test
completed_utc: 2026-01-01T00:00:00Z
complete: true
entries:
- name: rootfs
  source: /
  category: os
  kind: tree
  subvol: root
  fs:
    fstype: btrfs
    uuid: BBBB-2222
    members:
    - device: /dev/nvme0n1p3
  methods:
  - engine: btrfs-send
    ok: true
    stream_rel: os/rootfs.zst
- name: oldroot
  source: /mnt/old-root
  category: extra
  kind: tree
  fs:
    fstype: ext4
    uuid: d00d0000-1111-2222-3333-444444444444
    label: oldroot
    members:
    - device: /dev/sda2
  methods:
  - engine: tar
    ok: true
    stream_rel: extra/oldroot.tar.zst
- name: mntdata
  source: /mnt/data
  category: extra
  kind: tree
  subvol: data
  fs:
    fstype: btrfs
    uuid: 4e9169ee-0de2-4cb8-bab9-a1b109ea26cc
    members:
    - device: /dev/nvme1n1p4
  methods:
  - engine: tar
    ok: true
    stream_rel: extra/mnt_data.tar.zst
- name: gpt
  source: gpt
  category: boot
  kind: gpt
  methods:
  - engine: plain
    ok: true
    extra:
      capture_rel: boot/gpt-test
"#;

    #[test]
    fn separate_fs_trees_restore_via_tar_with_stamped_identities() {
        let day = synth_day("sep-fs", SEPARATE_FS_MANIFEST);
        let s = generate(&day).unwrap();
        let _ = std::fs::remove_dir_all(&day);

        // ext4 tree on its own disk → FreshGeneric: mkfs.ext4, stamp UUID,
        // unpack the whole-tree tar straight into the mount.
        assert!(s.contains("mkfs.ext4"), "ext4 aux target gets mkfs.ext4");
        assert!(
            s.contains("tune2fs -U \"d00d0000-1111-2222-3333-444444444444\""),
            "ext4 UUID stamped from the manifest"
        );
        assert!(!s.contains("tune2fs -q"), "tune2fs has no -q flag (that is mke2fs)");
        assert!(
            s.contains("keel_pv \"extra/oldroot.tar.zst\" | zstd -dc | tar -x -C \"/mnt/keel-oldroot\" --numeric-owner"),
            "ext4 tree unpacks straight into its fresh mount"
        );
        // btrfs tree on its own disk, tar-only → FreshFs packaged: mkfs.btrfs,
        // stamp UUID (btrfstune needs -f or it prompts), create the subvol,
        // unpack the archive into it.
        assert!(s.contains("mkfs.btrfs -f -d single -m single"));
        assert!(
            s.contains("btrfstune -f -U 4e9169ee-0de2-4cb8-bab9-a1b109ea26cc"),
            "btrfs UUID stamp must carry -f (btrfstune prompts without it)"
        );
        assert!(s.contains("btrfs subvolume create \"/mnt/keel-mntdata/data\""));
        assert!(
            s.contains("keel_pv \"extra/mnt_data.tar.zst\" | zstd -dc | tar -x -C \"/mnt/keel-mntdata/data\" --numeric-owner"),
            "btrfs tree tar unpacks into the created subvolume"
        );
        // --fs-disk plumbing for both fresh targets
        assert!(s.contains("${FS_DISKS[oldroot]:-}"));
        assert!(s.contains("${FS_DISKS[mntdata]:-}"));
        // per-source device arrays (the name case is preserved: <name>_DEV)
        assert!(s.contains("oldroot_DEV") && s.contains("mntdata_DEV"));
        assert!(!s.contains("${{"), "no template brace leaks");
    }

    // --- NVRAM: stale registrations + boot order ------------------------------

    /// Day dir with an efi/NVRAM capture added to the OS_GPT shape. The
    /// loaders' GPT uuid AAAA-1111 maps to partition 1 (the ESP).
    fn synth_day_nvram(tag: &str) -> std::path::PathBuf {
        let mut day = synth_day(tag, OS_GPT_MANIFEST);
        let manifest = OS_GPT_MANIFEST.replace(
            "- name: gpt\n",
            "- name: efi\n  source: efi\n  category: os\n  kind: efi\n  methods:\n  - engine: efi-nvram\n    ok: true\n    extra:\n      capture_rel: boot/efi-nvram\n- name: gpt\n",
        );
        std::fs::write(day.join("manifest.yaml"), manifest).unwrap();
        std::fs::create_dir_all(day.join("boot/efi-nvram")).unwrap();
        std::fs::write(
            day.join("boot/efi-nvram/nvram.txt"),
            "BootOrder: 0001,0000,0002\n\
             Boot0001* fedora\tHD(1,GPT,AAAA-1111,0x1000,0x90000)/File(\\EFI\\fedora\\shimx64.efi)\n\
             Boot0002* UEFI OS\tHD(1,GPT,AAAA-1111,0x800,0x100000)/File(\\EFI\\BOOT\\BOOTX64.EFI)\n",
        )
        .unwrap();
        day
    }

    #[test]
    fn nvram_replay_dedups_stale_entries_and_reorders_fresh_ones() {
        // NVRAM entries are firmware variables: they survive disk wipes and
        // reinstalls, so registrations of the replaced install would linger
        // as stale boot options. The replay must (a) drop existing entries
        // pointing at the same loader file before creating fresh ones, and
        // (b) NOT replay the captured BootOrder ids — they belong to the
        // source machine's firmware. The order is re-derived from the live
        // NVRAM: fresh entries first, pre-existing order kept after them.
        let day = synth_day_nvram("nvram");
        let s = generate(&day).unwrap();
        let _ = std::fs::remove_dir_all(&day);

        // helpers emitted
        assert!(s.contains("keel_nvram_drop_loader() {"));
        assert!(s.contains("keel_nvram_order() {"));
        // each captured loader: stale registration dropped BEFORE re-creating
        let drop1 = s
            .find("keel_nvram_drop_loader \"EFI/fedora/shimx64.efi\"")
            .expect("drop fedora loader");
        let create1 = s
            .find("efibootmgr -c -d \"$DISK\" -p 1 -l \"EFI/fedora/shimx64.efi\" --file-dev-path")
            .expect("create fedora entry");
        assert!(drop1 < create1, "stale registration dropped before re-creating");
        assert!(s.contains("keel_nvram_drop_loader \"EFI/BOOT/BOOTX64.EFI\""));
        // the GPT partition uuid AAAA-1111 maps to partition 1
        assert!(s.contains("-p 1 -l \"EFI/BOOT/BOOTX64.EFI\""));
        // boot order re-derived from the live NVRAM — captured ids NOT replayed
        assert!(
            s.contains("keel_nvram_order \"EFI/fedora/shimx64.efi\" \"EFI/BOOT/BOOTX64.EFI\""),
            "order call carries the fresh loader paths; got:\n{s}"
        );
        assert!(!s.contains("efibootmgr -o 0001"), "captured BootOrder ids must not be replayed");
        // the order helper keeps pre-existing entries after the new ones
        assert!(s.contains("case \",$new,\" in *\",$x,\"*)"), "existing boot order preserved");
        assert!(!s.contains("${{"), "no template brace leaks");
    }

    // --- template syntax safety net -------------------------------------------

    #[test]
    fn generated_scripts_pass_bash_syntax_check() {
        // bash -n catches the syntax-error class the brace-leak test cannot
        // (unmatched quotes/parens/heredocs across every template). Skipped
        // when bash is absent from the test environment.
        let days = vec![
            synth_day("syn-os", OS_GPT_MANIFEST),
            synth_day("syn-nested", NESTED_MANIFEST),
            synth_day("syn-fsident", FS_IDENT_MANIFEST),
            synth_day("syn-tarroot", TAR_ROOT_MANIFEST),
            synth_day("syn-packhome", PACKAGED_HOME_MANIFEST),
            synth_day("syn-sepfs", SEPARATE_FS_MANIFEST),
            synth_day_nvram("syn-nvram"),
        ];
        let tmp = std::env::temp_dir().join(format!("keel-bashn-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let mut checked = 0;
        for (i, day) in days.iter().enumerate() {
            let script = generate(day).unwrap();
            let path = tmp.join(format!("RESTORE-{i}.sh"));
            std::fs::write(&path, &script).unwrap();
            match std::process::Command::new("bash").arg("-n").arg(&path).output() {
                Ok(o) if o.status.success() => checked += 1,
                Ok(o) => panic!(
                    "bash -n failed for fixture {i}:\n{}",
                    String::from_utf8_lossy(&o.stderr)
                ),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(e) => panic!("running bash -n: {e}"),
            }
        }
        for day in &days {
            let _ = std::fs::remove_dir_all(day);
        }
        let _ = std::fs::remove_dir_all(&tmp);
        if checked == 0 {
            eprintln!("note: bash not available — syntax check skipped");
        }
    }

    #[test]
    fn nested_streams_old_manifest_falls_back_to_slug() {
        // keel/2-style manifest: no extra.subvol — the slug 'mnt_data' was
        // the capture's '/'→'_' slugification of 'mnt/data'.
        let m = NESTED_MANIFEST
            .replace("    extra:\n      subvol: mnt/data\n      abs: /mnt/data\n", "");
        let day = synth_day("nested-old", &m);
        let s = generate(&day).unwrap();
        let _ = std::fs::remove_dir_all(&day);
        assert!(
            s.contains("keel_recv_rename \"os/rootfs--mnt_data.zst\" \"$TOPMNT\" \"mnt/data\""),
            "slug fallback must reconstruct mnt/data"
        );
    }

    #[test]
    fn nested_streams_top_level_root_receive_into_mroot() {
        // no subvol name on the os entry → top-level root path: nested
        // streams land in $MROOT (which IS the fs top here).
        let m = NESTED_MANIFEST.replace("  subvol: root\n", "");
        let day = synth_day("nested-top", &m);
        let s = generate(&day).unwrap();
        let _ = std::fs::remove_dir_all(&day);
        assert!(s.contains("btrfs, top level"), "expected the top-level root path");
        assert!(
            s.contains("keel_recv_rename \"os/rootfs--mnt_data.zst\" \"$MROOT\" \"mnt/data\""),
            "nested stream must be received into $MROOT for a top-level root"
        );
    }

    #[test]
    fn generated_script_help_survives_banner_and_header_growth() {
        let day = synth_day("help", OS_GPT_MANIFEST);
        let s = generate(&day).unwrap();
        let _ = std::fs::remove_dir_all(&day);
        // --help must not depend on fixed line numbers (PARTIAL banner shifts
        // the header): it prints everything between shebang and `set -euo`.
        assert!(s.contains("awk '/^set -euo/{exit} NR>1'"));
        assert!(!s.contains("sed -n '2,9p'"));
    }
}
