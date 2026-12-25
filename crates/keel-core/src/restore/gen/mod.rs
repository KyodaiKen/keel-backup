//! RESTORE.sh generation: `collect` reads + validates one backup day
//! into a `GenCtx`, `generate` emits the script section by section.

use std::path::{Path, PathBuf};
use anyhow::{bail, Context, Result};
use crate::restore::artifacts::{pick_role, unpack_artifact};
use crate::restore::aux::{plan_aux, AuxPlan};
use crate::restore::model::{capture_rel_of, find_kind, find_method,
    first_ok_artifact, is_esp_source, MManifest, MSource, PartitionInfo};

mod aux;
mod content;
mod script;
mod tail;
use aux::{bash_aux};
use content::{bash_boot_content, bash_creds, bash_mount_os};
use script::{bash_args, bash_bootstrap, bash_confirm, bash_filesystems,
    bash_head, bash_safety, bash_wipe_layout};
use tail::{bash_chroot, bash_finish, bash_nvram};

/// Everything `generate` reads out of the day dir, handed to each `bash_*`
/// section builder. Pure data: all I/O happens in `collect`, the builders
/// only assemble the script text.
pub(crate) struct GenCtx {
    pub(crate) day_dir: PathBuf,
    pub(crate) m: MManifest,
    pub(crate) layout: String,
    pub(crate) info: PartitionInfo,
    pub(crate) nvram: Option<String>,
    pub(crate) creds_restore: Option<(String, String)>,
    pub(crate) os_engine: String,
    pub(crate) os_rel: String,
    /// borg OS capture (dca19fa:1): `(repo, archive, strip_components)`.
    /// The archive lives in the borg repo, NOT in the day dir — `os_rel`
    /// is empty for this engine. `strip_components` = the snapshot path's
    /// component count (the archive stores full paths — `/.keel-rootfs`
    /// → 1); 0 for keel/2 (unknown shape → extract as-is).
    pub(crate) os_borg: Option<(String, String, usize)>,
    pub(crate) root_subvol: Option<String>,
    /// The root partition's filesystem is btrfs (manifest fs identity or
    /// the GPT partition role) — decides whether a packaged OS restore can
    /// recreate the named subvolume before rsync.
    pub(crate) root_btrfs: bool,
    /// how many nested OS subvolume streams the day carries (placement
    /// strings for both btrfs shapes are precomputed below)
    pub(crate) os_nested_count: usize,
    pub(crate) nested_recv_top: String,
    pub(crate) nested_recv_mroot: String,
    pub(crate) aux_plans: Vec<AuxPlan>,
    pub(crate) boot_blocks: String,
    pub(crate) root_num: u32,
    pub(crate) efi_num: Option<u32>,
    pub(crate) boot_num: Option<u32>,
    pub(crate) disk_dev: String,
    pub(crate) size_str: String,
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
                // --xattrs + --xattrs-include='*': restore the SELinux/user
                // xattrs stored at capture. tar 1.35's EXTRACT side restores
                // ONLY user.* xattrs without an include pattern (xattrs.c:
                // xattrs_kw_included, archiving=false) — security.selinux is
                // silently masked before setxattr is ever called → mislabeled
                // system (field bug 2026-12-18).
                format!("keel_pv \"{rel}\" | zstd -dc | tar -x -C \"$MROOT\" --numeric-owner --xattrs --xattrs-include='*'"),
            ))
        } else if let Some((eng, art)) = first_ok_artifact(s) {
            match eng.as_str() {
                "tar" => Some((
                    art.clone(),
                    format!("keel_pv \"{art}\" | zstd -dc | tar -x -C \"$MROOT\" --numeric-owner --xattrs --xattrs-include='*'"),
                )),
                "squashfs" => Some((art.clone(), format!("keel_sq_mount_rsync \"{art}\" \"$MROOT\""))),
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
    // dca19fa:1 — borg is a restorable OS capture too: its archive lives
    // in the repo (`repo::archive`), there is no day-dir stream. borg sits
    // LAST in the priority: it needs the repo reachable + a passphrase at
    // restore time, while btrfs-send/squashfs/tar are self-contained.
    let os = m.entries.iter().find(|s| s.source == "/").and_then(|s| {
        for e in ["btrfs-send", "squashfs", "tar"] {
            if let Some(m2) = s
                .methods
                .iter()
                .find(|m2| m2.ok && m2.engine == e && m2.stream_rel.is_some())
            {
                return Some((e.to_string(), m2.stream_rel.clone().unwrap(), None));
            }
        }
        s.methods
            .iter()
            .find(|m2| m2.ok && m2.engine == "borg" && m2.repo.is_some() && m2.archive.is_some())
            .map(|m2| {
                // clean_repo: a trailing-slash repo path from an old manifest
                // breaks the RESTORE.sh basename derivation (Kyo 2026-12-18).
                ("borg".to_string(), String::new(),
                 Some((crate::manifest::clean_repo(&m2.repo.clone().unwrap()), m2.archive.clone().unwrap(),
                       crate::restore::model::borg_strip_components(&s.kind, m2.snapshot.as_deref()))))
            })
    });
    let (os_engine, os_rel, os_borg) = os.context(
        "no restorable OS capture (source `/` with btrfs-send, squashfs, tar or borg) in this day",
    )?;

    // Step 7: the subvolume name fstab's `subvol=` expects for the OS root
    // (None = top-level). The restore renames the received stream to this so
    // the first boot finds it instead of panicking over a missing subvol.
    // The OS entry is the one captured at "/" — prefer the `os` category so
    // an unresolved ESP entry (also `source: /` in a broken offline day,
    // field 2026-12-23) can never be mistaken for the OS root.
    let os_entry = m
        .entries
        .iter()
        .find(|s| s.source == "/" && s.category == "os")
        .or_else(|| m.entries.iter().find(|s| s.source == "/"));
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


    // boot/efi content trees (captured under /boot) — plus the ESP payload
    // even when its live identity is unresolved (is_esp_source fallback,
    // field 2026-12-23).
    let mut boot_blocks = String::new();
    for s in m
        .entries
        .iter()
        .filter(|s| (s.source.starts_with("/boot") && s.source != "/") || is_esp_source(s))
    {
        let esp = is_esp_source(s);
        // twin: native/provision_boot.rs (stage e) — the ESP mount target is
        // baked at GENERATION time here; native mounts at the captured path +
        // applies a runtime fstab override (TWIN.md lag L1).
        // Field bug 2026-12-18: the ESP mounts HERE — after the /boot
        // content block, before the /boot/efi content block. The /boot
        // archive carries the `boot/efi` mountpoint dir (with the source
        // ext4's SELinux xattr), and restoring that xattr onto an
        // already-mounted vfat fails (ENOTSUP → borg exit 1 → set -e
        // killed the script). Mounting p1 after the /boot restore lets the
        // mountpoint dir land on ext4 first; vfat covers it afterwards.
        // Target: the source's live path when it sits under /boot (the ESP
        // mounted at /boot itself, or /boot/efi); an unresolved identity
        // (placeholder `/`) falls back to the conventional /boot/efi.
        let live = s.source.trim_start_matches('/');
        let rel = if esp && live.is_empty() {
            "boot/efi".to_string()
        } else {
            live.to_string()
        };
        if esp {
            // mkdir unconditionally: with no vfat partition in the captured
            // layout the mount line below is skipped, but the extract still
            // needs its target dir.
            boot_blocks.push_str(&format!("mkdir -p \"$MROOT/{rel}\"\n"));
            if let Some(num) = efi.map(|p| p.num) {
                boot_blocks.push_str(&format!(
                    "mount \"${{DISK}}p{num}\" \"$MROOT/{rel}\"\n"
                ));
            }
        }
        let mut made = false;
        for e in ["squashfs", "tar"] {
            if let Some(m2) = s
                .methods
                .iter()
                .find(|m2| m2.ok && m2.engine == e && m2.stream_rel.is_some())
            {
                made = true;
                let rel_art = m2.stream_rel.clone().unwrap();
                let target = format!("$MROOT/{rel}");
                let cmd = match e {
                    "squashfs" => format!("keel_sq_mount_rsync \"{rel_art}\" \"{target}\""),
                    // ESP stays on tar's extract defaults: vfat cannot hold
                    // xattrs (the policy's genfscon synthesizes dosfs_t, so
                    // nothing needs restoring) and --xattrs-include='*' there
                    // would spam a per-file ENOTSUP warning.
                    _ if esp => {
                        format!("keel_pv \"{rel_art}\" | zstd -dc | tar -x -C \"{target}\" --numeric-owner --xattrs")
                    }
                    // --xattrs-include='*': tar 1.35 extract restores ONLY
                    // user.* xattrs by default (xattrs.c:
                    // xattrs_kw_included, archiving=false) — security.selinux
                    // would be silently masked → unlabeled_t death spiral
                    // (field bug 2026-12-18).
                    _ => format!("keel_pv \"{rel_art}\" | zstd -dc | tar -x -C \"{target}\" --numeric-owner --xattrs --xattrs-include='*'"),
                };
                boot_blocks.push_str(&format!(
                    "if [ -f \"{rel_art}\" ]; then\n    step \"restoring {src} → {target}\"\n    {cmd}\nelse\n    echo \"  (no {e} capture for {src} — skipped)\"\nfi\n",
                    rel_art = rel_art,
                    src = s.source,
                    target = target,
                    cmd = cmd,
                    e = e,
                ));
            }
        }
        // Field bug 2026-12-18 (same family as the aux MANUAL skip): a
        // borg-only day produced NO boot block at all — the restored system
        // would have no kernel. borg sits last (priority
        // btrfs-send-free: squashfs → tar → borg); keel_borg_place resolves
        // the repo itself and strips the snapshot component for keel/3 trees.
        if !made {
            if let Some(m2) = s.methods.iter().find(|m2| m2.ok && m2.engine == "borg" && m2.repo.is_some() && m2.archive.is_some()) {
                let repo = crate::manifest::clean_repo(m2.repo.as_deref().unwrap());
                let archive = m2.archive.clone().unwrap();
                let strip =
                    crate::restore::model::borg_strip_components(&s.kind, m2.snapshot.as_deref()).to_string();
                let target = format!("$MROOT/{rel}");
                boot_blocks.push_str(&format!(
                    "step \"restoring {src} → {target} (borg archive)\"\nkeel_borg_place \"{repo}\" \"{archive}\" {strip} \"{target}\"\n",
                    src = s.source,
                    target = target,
                    repo = repo,
                    archive = archive,
                    strip = strip,
                ));
            }
        }
    }

    // partition numbers first: root/efi/boot borrow `info`, which moves below
    let root_num = root.num;
    let efi_num = efi.map(|p| p.num);
    let boot_num = boot.map(|p| p.num);
    // The root partition's fstype: the manifest fs identity of the `/` entry
    // (member-device match) wins, else the GPT partition's fstype. A named
    // subvolume on a btrfs root can only be recreated when this is btrfs.
    let root_btrfs = os_entry
        .and_then(|s| s.fs.as_ref())
        .map(|f| f.fstype == "btrfs")
        .unwrap_or(root.fstype == "btrfs");
    let ctx = GenCtx {
        day_dir: day_dir.to_path_buf(),
        m,
        layout,
        info,
        nvram,
        creds_restore,
        os_engine,
        os_rel,
        os_borg,
        root_subvol,
        root_btrfs,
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

/// Synthetic day dir: manifest + gpt capture files (generate() reads the
/// manifest and the gpt layout, never the stream contents).
#[cfg(test)]
pub(crate) fn synth_day(tag: &str, manifest: &str) -> std::path::PathBuf {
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

/// Like synth_day, but the GPT capture omits per-partition uuids — the
/// real keel/3 shape, where identities come only from the manifest.
#[cfg(test)]
pub(crate) fn synth_day_nouuid(tag: &str, manifest: &str) -> std::path::PathBuf {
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

/// Day dir with an efi/NVRAM capture added to the OS_GPT shape. The
/// loaders' GPT uuid AAAA-1111 maps to partition 1 (the ESP).
#[cfg(test)]
pub(crate) fn synth_day_nvram(tag: &str) -> std::path::PathBuf {
    let day = synth_day(tag, OS_GPT_MANIFEST);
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

#[cfg(test)]
pub(crate) const OS_GPT_MANIFEST: &str = r#"host: test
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

/// Real bedroom-pc shape: keel/3 capture without uuids, identities in
/// the manifest `fs:` blocks with member device paths.
#[cfg(test)]
pub(crate) const FS_IDENT_MANIFEST: &str = r#"host: test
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

#[cfg(test)]
pub(crate) const NESTED_MANIFEST: &str = r#"host: test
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

/// A day where `/` was captured ONLY with tar (methods: [tar], or a root
/// keel could not stream). The restore must mount the partition plainly
/// and unpack the archive into it — no btrfs receive, no subvol mounts.
#[cfg(test)]
pub(crate) const TAR_ROOT_MANIFEST: &str = r#"host: test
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

/// Packaged-only day (#19): root as tar, same-fs `home` as tar and
/// `srv` as squashfs — no btrfs streams anywhere. Every source must still
/// land fully automatically.
#[cfg(test)]
pub(crate) const PACKAGED_HOME_MANIFEST: &str = r#"host: test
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

/// Separate-device trees captured with tar only: an ext4 tree (fresh
/// single-device target) and a btrfs tree (fresh target, named subvolume).
/// Identities must be stamped with valid flags; archives unpacked.
#[cfg(test)]
pub(crate) const SEPARATE_FS_MANIFEST: &str = r#"host: test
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn borg_only_os_day_generates_borg_extract() {
        // dca19fa:1 — a day whose ONLY `/` capture is borg must still
        // generate a RESTORE.sh: `borg extract repo::archive` (keel/3 kind:
        // tree → --strip-components 1), and the passphrase is requested in
        // the confirm section — BEFORE the first destructive step, so a
        // missing passphrase aborts with the disk still intact.
        let m = TAR_ROOT_MANIFEST.replace(
            "  - engine: tar\n    ok: true\n    stream_rel: os/rootfs.tar.zst\n",
            "  - engine: borg\n    ok: true\n    archive: test-rootfs-2026-01-01\n    repo: /mnt/backup/borg\n",
        );
        let day = synth_day("borg-os", &m);
        let s = generate(&day).unwrap();
        let _ = std::fs::remove_dir_all(&day);
        if std::env::var("KEEL_DUMP_BORG_SCRIPT").is_ok() {
            std::fs::write("/tmp/borg-restore.sh", &s).unwrap();
        }
        assert!(
            s.contains("borg extract $BYP --progress \"$BORG_REPO::$BORG_ARCHIVE\" --strip-components 1"),
            "kind: tree → borg extract with strip-components 1:\n{s}"
        );
        assert!(s.contains("BORG_REPO=\"/mnt/backup/borg\""), "repo from the manifest");
        assert!(s.contains("BORG_ARCHIVE=\"test-rootfs-2026-01-01\""), "archive from the manifest");
        assert!(s.contains("read -rs BORG_PASSPHRASE"), "hidden passphrase prompt");
        // The prompt must precede the wipe (confirm < wipe in generate()).
        let prompt = s.find("read -rs BORG_PASSPHRASE").expect("prompt present");
        let wipe = s.find("wipefs -a").expect("wipe present");
        assert!(prompt < wipe, "the passphrase prompt must come BEFORE the wipe");
        // borg joins the dependency bootstrap's NEEDED tool set.
        let needed_line = s
            .lines()
            .find(|l| l.starts_with("NEEDED="))
            .unwrap_or_default();
        assert!(needed_line.contains("borg"), "borg in the bootstrap tool set, got: {needed_line}");
    }

    #[test]
    fn borg_os_day_keel2_extracts_as_is() {
        // keel/2 manifest (no kind:) — the archive shape is unknown, so the
        // script must NOT strip components (and says so).
        let m = TAR_ROOT_MANIFEST
            .replace("  kind: tree\n", "")
            .replace(
                "  - engine: tar\n    ok: true\n    stream_rel: os/rootfs.tar.zst\n",
                "  - engine: borg\n    ok: true\n    archive: legacy-root\n    repo: /mnt/backup/borg2\n",
            );
        let day = synth_day("borg-os-k2", &m);
        let s = generate(&day).unwrap();
        let _ = std::fs::remove_dir_all(&day);
        let line = s
            .lines()
            .find(|l| l.contains("borg extract $BYP --progress \"$BORG_REPO::$BORG_ARCHIVE\""))
            .expect("OS borg extract line present");
        assert!(!line.contains("--strip-components"), "keel/2 → extract as-is, no strip");
        // The OS extract line carries the exit-1 tolerance (field bug
        // 2026-12-18: borg EXIT_WARNING on attributes the target cannot
        // hold must not kill the script under `set -e`). (keel_borg_place
        // carries the strip count as a runtime parameter for keel/3 trees —
        // never applies to this day, which has no aux borg sources.)
        assert!(line.contains("|| { rc=$?;"), "exit-1 tolerance on the OS extract");
        assert!(!s.contains("keel_borg_place \"/mnt/backup/borg2\""), "no aux borg placement on a keel/2 OS day");
        assert!(s.contains("keel/2") || s.contains("archive shape unknown"), "the script says the shape is unknown");
    }

    #[test]
    fn esp_tar_extract_keeps_default_xattrs_other_tar_extracts_get_include_all() {
        // GNU tar 1.35's extract side restores ONLY user.* xattrs unless
        // --xattrs-include='*' is given (xattrs.c: xattrs_kw_included with
        // archiving=false) — security.selinux would be silently masked out
        // before setxattr (field bug: unlabeled_t death spiral, 2026-12-18).
        // Every label-carrying extract gets the flag; the ESP (vfat) must
        // NOT: the fs cannot hold xattrs (genfscon synthesizes dosfs_t) and
        // the flag would spam a per-file ENOTSUP warning.
        let m = TAR_ROOT_MANIFEST.replace(
            "- name: gpt\n",
            "- name: boot\n  source: /boot\n  category: boot\n  kind: tree\n  methods:\n  - engine: tar\n    ok: true\n    stream_rel: boot/boot.tar.zst\n- name: efi\n  source: /boot/efi\n  category: boot\n  kind: tree\n  methods:\n  - engine: tar\n    ok: true\n    stream_rel: boot/esp.tar.zst\n- name: gpt\n",
        );
        let day = synth_day("esp-xattr", &m);
        let s = generate(&day).unwrap();
        let _ = std::fs::remove_dir_all(&day);

        let root_line = s.lines().find(|l| l.contains("keel_pv \"os/rootfs.tar.zst\"")).expect("rootfs tar extract line");
        assert!(root_line.contains("--xattrs-include='*'"), "rootfs extract must restore ALL xattrs: {root_line}");
        let boot_line = s.lines().find(|l| l.contains("keel_pv \"boot/boot.tar.zst\"")).expect("/boot tar extract line");
        assert!(boot_line.contains("--xattrs-include='*'"), "/boot extract must restore ALL xattrs: {boot_line}");
        let esp_line = s.lines().find(|l| l.contains("keel_pv \"boot/esp.tar.zst\"")).expect("/boot/efi tar extract line");
        assert!(esp_line.contains("--xattrs"), "ESP keeps plain --xattrs");
        assert!(!esp_line.contains("--xattrs-include"), "ESP (vfat) must NOT pass the include flag (ENOTSUP warning spam): {esp_line}");
        assert!(!s.contains("${{"), "no template brace leaks");
    }

    /// Field 2026-12-23 (lab-pc day 2026-12-23/localhost-live): an offline
    /// capture whose ESP identity stayed unresolved carries the placeholder
    /// `source: /` — the old filter (`starts_with("/boot")`) dropped it and
    /// RESTORE.sh formatted the ESP partition but left it EMPTY (machine
    /// unbootable). The is_esp_source fallback must place the payload at
    /// the conventional /boot/efi, mount p1 there, and the OS entry must
    /// stay the rootfs even though BOTH carry `source: /`.
    #[test]
    fn esp_unresolved_identity_still_placed_and_os_stays_rootfs() {
        let m = TAR_ROOT_MANIFEST.replace(
            "- name: gpt\n",
            "- name: esp\n  source: /\n  category: boot\n  kind: tree\n  fs:\n    fstype: vfat\n    uuid: 71DD-7353\n    members:\n    - device: /dev/nvme0n1p1\n  methods:\n  - engine: tar\n    ok: true\n    stream_rel: boot/esp.tar.zst\n- name: gpt\n",
        );
        let day = synth_day("esp-unresolved", &m);
        let s = generate(&day).unwrap();
        let _ = std::fs::remove_dir_all(&day);
        // The ESP payload lands at the conventional mount point…
        let esp_line = s.lines().find(|l| l.contains("keel_pv \"boot/esp.tar.zst\""))
            .expect("ESP tar extract line");
        assert!(esp_line.contains("-C \"$MROOT/boot/efi\""), "ESP payload → $MROOT/boot/efi: {esp_line}");
        assert!(!esp_line.contains("--xattrs-include"), "vfat keeps default xattrs: {esp_line}");
        // …and the partition is mounted there first.
        assert!(
            s.contains("mount \"${DISK}p1\" \"$MROOT/boot/efi\""),
            "p1 mounted at $MROOT/boot/efi"
        );
        // The OS is still the rootfs (both entries say `source: /`).
        let root_line = s.lines().find(|l| l.contains("keel_pv \"os/rootfs.tar.zst\""))
            .expect("rootfs tar extract line");
        assert!(root_line.contains("-C \"$MROOT\""), "rootfs → $MROOT: {root_line}");
        assert!(root_line.contains("--xattrs-include='*'"), "rootfs keeps the full xattr restore");
    }
}
