//! twin: gen/content.rs `bash_boot_content` + gen/tail.rs `bash_chroot` +
//! gen/mod.rs `boot_blocks` (ESP mount) — ESP mount target differs (TWIN.md
//! lag L1); the fstab-driven ESP override below is native-only.
//!
//! Bare-metal stage (e) — ESP + chroot post-provisioning.
//!
//! `--finalize <DISK>` runs AFTER `--disk` (stages a–c) and `--content`
//! (stage d) have placed everything. It makes the provisioned disk an
//! actually-BOOTABLE system:
//!
//!   1. mount the restored root (named btrfs subvol when the day has one —
//!      both engines place the content INSIDE it since the packaged-root
//!      fix; FS top otherwise) at a fresh `/mnt/keel-f.*` point,
//!   2. WARN-check the restored `/etc/fstab`'s `UUID=` entries against the
//!      provisioned disk's partitions (stage (b) stamped them; a stamp
//!      failure was only a WARN there — this is the safety net before the
//!      first boot),
//!   3. mount every boot/ESP partition (a source with its OWN fs identity
//!      whose captured path is under `/boot`, on a partition other than
//!      the root's) at `<rootmnt><captured>` — shallowest first — so the
//!      initramfs/boot-config rebuilds land on the RIGHT filesystem
//!      (RESTORE.sh mounts the same partitions at `$MROOT/boot` and
//!      `$MROOT/boot/efi`),
//!   4. bind `/dev` (+ `/dev/log` when present), `proc`, `sysfs`, `run`
//!      into the restored tree, copy `resolv.conf`, and chroot into it to
//!      run the field-proven POST_SCRIPT: initramfs rebuild (dracut /
//!      update-initramfs / mkinitcpio cascade), boot-config regeneration
//!      (update-grub / grub2-mkconfig), SELinux relabel queueing
//!      (`/.autorelabel` + `/.keel-autorelabel-queued`),
//!   5. if the chroot could not run or failed: queue `/.autorelabel` from
//!      OUTSIDE when the system uses SELinux (RESTORE.sh field round 4 —
//!      the relabel must survive a failed provisioning),
//!   6. Q③: every mount is a MountGuard held until the function returns —
//!      teardown (umount + rmdir) on ANY exit, innermost first.
//!
//! Stage (f) (NVRAM replay) and (g) (TUI flow) land on top of this module.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};

use super::provision;
use super::provision_nvram;
use super::{load_day, NativeDay};
use crate::restore::model::{is_esp_source, MManifest, MSource};
use crate::restore::native::provision_content::{place_source, Placement};

/// The chroot post-provisioning script — a port of the field-proven
/// RESTORE.sh block (initramfs cascade, boot config, SELinux relabel).
/// Runs INSIDE the restored system via `chroot <rootmnt> <sh> -c`.
const POST_SCRIPT: &str = r#"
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
    # (EFI/fedora/grub.cfg just chainloads the real config) — regenerate
    # the real config; the ESP payload itself came from the backup.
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
"#;

/// Root mount options (pure): a named btrfs root subvol mounts as
/// `subvol=<sv>` — both engines place the content INSIDE it (btrfs-send
/// receives and renames onto it; packaged engines unpack into it). A
/// top-level btrfs root mounts the FS top (`subvolid=5`); a non-btrfs
/// root mounts plain (the `subvolid` option does not exist there).
pub(crate) fn root_mount_args(fstype: &str, subvol: Option<&str>) -> Vec<String> {
    if fstype != "btrfs" {
        return Vec::new();
    }
    match subvol.filter(|s| !s.is_empty()) {
        Some(sv) => vec!["-o".to_string(), format!("subvol={sv}")],
        None => vec!["-o".to_string(), "subvolid=5".to_string()],
    }
}

/// In-tree mount points for the boot/ESP partitions (pure): every placed
/// source with its OWN filesystem identity whose captured path is under
/// `/boot`, on a partition OTHER than the root's — mounted at
/// `<rootmnt><captured>` before the chroot so initramfs/boot-config
/// rebuilds land on the right filesystem. A `/boot` that is just a
/// directory inside the root fs carries no fs identity of its own and
/// needs no mount. Shallowest first (`/boot` before `/boot/efi` — the
/// parent must exist before the ESP mounts onto it); deduped by
/// partition (two sources sharing one partition mount once).
pub(crate) fn boot_mount_points(
    entries: &[MSource],
    part_of: &BTreeMap<String, u32>,
    root_part: u32,
) -> Vec<(u32, String)> {
    let mut out: Vec<(u32, String)> = Vec::new();
    let mut seen: Vec<u32> = Vec::new();
    for s in entries {
        if s.kind == "gpt" || s.kind == "efi" {
            continue; // bare-metal items (gpt layout, NVRAM) — not trees
        }
        if s.fs.is_none() {
            continue; // no separate filesystem → a directory in the root fs
        }
        let esp = is_esp_source(s);
        if !s.source.starts_with("/boot") && !esp {
            continue;
        }
        let Some(part) = part_of.get(&s.name).copied() else { continue };
        if part == root_part || seen.contains(&part) {
            continue;
        }
        seen.push(part);
        // Mount target: the source's live path when it sits under /boot;
        // an unresolved offline identity (placeholder `/`, field
        // 2026-12-23) falls back to the conventional /boot/efi — which
        // run_finalize rewrites from the restored system's own fstab
        // (`fstab_esp_mount_point`: CachyOS mounts the ESP AT /boot).
        let target = if s.source.starts_with("/boot") {
            s.source.clone()
        } else {
            "/boot/efi".to_string()
        };
        out.push((part, target));
    }
    out.sort_by_key(|(_, p)| p.matches('/').count());
    out
}

/// Where the restored system's own fstab mounts the ESP partition (pure).
/// CachyOS & friends mount the ESP AT `/boot` — for a day whose live
/// identity could not be resolved (placeholder `/`) the conventional
/// `/boot/efi` fallback leaves `/boot` an EMPTY rootfs directory, and
/// in-chroot tools refuse to run against it (field 2026-12-23: the
/// initramfs rebuild failed with "Boot path '/boot' is not a mounted
/// FAT32 boot partition"). Match the fstab device spec against the ESP
/// partition: the fs UUID (stage (b) stamped exactly the captured one, so
/// the restored fstab's `UUID=` line matches the manifest) or the target
/// disk's `/dev/…pN` path. Only mount points under `/boot` qualify; the
/// shallowest match wins (a stray `/boot/efi` line never beats `/boot`).
pub(crate) fn fstab_esp_mount_point(
    fstab: &str,
    esp_uuid: Option<&str>,
    dev_paths: &[String],
) -> Option<String> {
    let mut best: Option<String> = None;
    for line in fstab.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 3 {
            continue;
        }
        let spec = fields[0];
        let mp = fields[1];
        let hit = esp_uuid.is_some_and(|u| spec.eq_ignore_ascii_case(&format!("UUID={u}")))
            || dev_paths.iter().any(|d| spec == d.as_str());
        if hit && mp.starts_with("/boot") {
            let shallower = best
                .as_ref()
                .map_or(true, |b| mp.matches('/').count() < b.matches('/').count());
            if shallower {
                best = Some(mp.to_string());
            }
        }
    }
    best
}

/// Apply the fstab hint (see `fstab_esp_mount_point`): rewrite conventional
/// `/boot/efi` targets that sit on the ESP partition to where the restored
/// system actually mounts it. Resolved live-path targets (the manifest
/// identity came from the source's own fstab) are untouched — they already
/// reflect the truth. Returns what changed as `(part, old, new)`.
pub(crate) fn apply_fstab_esp_override(
    mounts: &mut [(u32, String)],
    esp_part: Option<u32>,
    fstab: &str,
    esp_uuid: Option<&str>,
    dev_paths: &[String],
) -> Vec<(u32, String, String)> {
    let mut changed = Vec::new();
    for m in mounts.iter_mut() {
        if Some(m.0) != esp_part || m.1 != "/boot/efi" {
            continue;
        }
        if let Some(mp) = fstab_esp_mount_point(fstab, esp_uuid, dev_paths) {
            if mp != m.1 {
                changed.push((m.0, std::mem::replace(&mut m.1, mp.clone()), mp));
            }
        }
    }
    changed
}

/// WARN-only fstab sanity check (pure): every `UUID=` device spec in the
/// restored `/etc/fstab` should resolve on the provisioned disk — stage
/// (b) stamped the captured UUIDs, but a stamp failure was only a WARN
/// there. A UUID that is NOT on the disk may belong to another disk
/// (expected — hence a warning, never a failure). `LABEL=`/`/dev/`/swap
/// entries are not checked (stage (b) stamps labels too, but the UUID is
/// the field-proven fstab form).
pub(crate) fn fstab_uuid_warnings(fstab: &str, disk_uuids: &[String]) -> Vec<String> {
    // One warning per MISSING UUID (not per fstab line — the root fs
    // typically carries 5-7 subvol entries sharing one UUID).
    let mut missing: Vec<(String, Vec<String>)> = Vec::new();
    for line in fstab.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 4 {
            continue;
        }
        let Some(uuid) = fields[0].strip_prefix("UUID=") else { continue };
        if uuid.is_empty() {
            continue;
        }
        if !disk_uuids.iter().any(|u| u.eq_ignore_ascii_case(uuid)) {
            match missing.iter_mut().find(|(u, _)| u.eq_ignore_ascii_case(uuid)) {
                Some((_, mps)) => mps.push(fields[1].to_string()),
                None => missing.push((uuid.to_string(), vec![fields[1].to_string()])),
            }
        }
    }
    missing
        .into_iter()
        .map(|(u, mps)| {
            format!(
                "fstab UUID={u} (mounts {}) not found on the provisioned disk — \
                 expected if it lives on another disk, otherwise a stage-(b) stamp may have failed",
                mps.join(", ")
            )
        })
        .collect()
}

/// A fresh `/mnt/keel-f.XXXXXX` mount point (the stage-(e) convention —
/// the sweep recognizes every /mnt/keel-* prefix).
fn fresh_mount_point() -> Result<PathBuf> {
    let mk = Command::new("mktemp")
        .args(["-d", "/mnt/keel-f.XXXXXX"])
        .output()
        .context("failed to spawn mktemp")?;
    if !mk.status.success() {
        bail!("could not create a mount point under /mnt — run as root, or check /mnt exists and is writable");
    }
    Ok(PathBuf::from(String::from_utf8_lossy(&mk.stdout).trim().to_string()))
}

fn run_mount(args: &[String]) -> Result<()> {
    // Kyo 2026-12-23: every command that runs gets a log line.
    let argv: Vec<&str> = std::iter::once("mount")
        .chain(args.iter().map(|s| s.as_str()))
        .collect();
    crate::runlog::cmd(&argv);
    let out = Command::new("mount")
        .args(args)
        .stderr(std::process::Stdio::piped())
        .output()
        .context("failed to spawn mount")?;
    if !out.status.success() {
        bail!(
            "mount {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// The provisioned disk's partition UUIDs (blkid, one probe per captured
/// partition — swap carries none). Best effort: an unreadable UUID is
/// skipped (the fstab check is WARN-only anyway).
fn disk_partition_uuids(disk: &Path, spec: &provision::ProvisionSpec) -> Vec<String> {
    let mut uuids = Vec::new();
    for m in &spec.mkfs {
        if provision::is_swap(&m.fstype) {
            continue; // swap carries no UUID to probe (mkfs_specs normalizes "" → "swap")
        }
        let Ok(dev) = provision::resolve_part_disk(disk, m.num) else { continue };
        let Ok(out) = Command::new("blkid")
            .args(["-o", "value", "-s", "UUID"])
            .arg(&dev)
            .output()
        else {
            continue;
        };
        let u = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !u.is_empty() {
            uuids.push(u);
        }
    }
    uuids
}

/// Stage (e): post-provisioning of a content-placed disk — mount the
/// restored root + boot/ESP partitions, rebuild initramfs + boot config
/// inside the restored system (chroot), queue the SELinux relabel. The
/// disk layout is NOT touched (stages a–c are done; stage d placed the
/// content). Re-runnable: every mount is fresh, the chroot steps are
/// idempotent by nature (dracut -f, mkinitcpio -P, touch).
pub(crate) fn run_finalize(day_dir: &Path, disk: &Path, yes: bool) -> Result<()> {
    if !crate::mounts::is_root() {
        bail!("post-provisioning needs root — re-run with sudo");
    }
    let spec = provision::load(day_dir)?.context(
        "this day carries no gpt capture — cannot post-provision a disk (re-run the backup with a gpt source)",
    )?;
    let mtext = std::fs::read_to_string(day_dir.join("manifest.yaml"))
        .with_context(|| format!("reading {}", day_dir.join("manifest.yaml").display()))?;
    let manifest: MManifest = serde_yaml::from_str(&mtext).context("parsing manifest.yaml")?;
    let day: NativeDay = load_day(day_dir)?;

    // Placement (same table stage (d) builds): source name → partition.
    let mut part_of: BTreeMap<String, u32> = BTreeMap::new();
    for s in &manifest.entries {
        if s.kind == "gpt" || s.kind == "efi" {
            continue;
        }
        if let Placement::Part(n) = place_source(s, &spec.info) {
            part_of.insert(s.name.clone(), n);
        }
    }

    // The root source: captured `/` (the only path whose trimmed form is
    // empty — comparing against "/" after trimming never matches).
    let root_entry = manifest
        .entries
        .iter()
        .find(|s| s.kind != "gpt" && s.kind != "efi" && s.source.trim_end_matches('/').is_empty())
        .context("the day has no root (/) source — cannot post-provision")?;
    let root_part = *part_of.get(&root_entry.name).with_context(|| {
        format!("root source '{}' has no partition placement — run --content first", root_entry.name)
    })?;
    let root_subvol = day
        .sources
        .iter()
        .find(|s| s.name == root_entry.name)
        .and_then(|s| s.subvol.clone())
        .filter(|s| !s.is_empty());
    let root_fstype = spec
        .mkfs
        .iter()
        .find(|m| m.num == root_part)
        .map(|m| m.fstype.as_str())
        .unwrap_or("");
    let mut boot_mounts = boot_mount_points(&manifest.entries, &part_of, root_part);

    // Plan + confirm: the disk carries a whole system already, but the
    // chroot RUNS code from the restored system — same posture as the
    // other bare-metal steps (--yes skips).
    println!();
    println!("===============================================================");
    println!("  post-provisioning at  {disk:?}");
    println!("  day: {} — host {}", day_dir.display(), manifest.host);
    println!("===============================================================");
    let sv_desc = root_subvol
        .as_deref()
        .map(|sv| format!("subvol {sv}"))
        .unwrap_or_else(|| "top level".to_string());
    println!("  root:  p{root_part} ({root_fstype}) -> fresh mount, {sv_desc}");
    for (part, path) in &boot_mounts {
        println!("  boot:  p{part} -> <root>{path}");
    }
    println!("  then:  chroot — initramfs rebuild, boot config, SELinux relabel");
    println!("  then:  EFI NVRAM replay (when the day carries one)");
    println!("===============================================================");
    if !yes {
        if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
            bail!("--finalize needs a terminal to confirm — re-interactive, or pass --yes");
        }
        use std::io::Write as _;
        print!("Post-provision {disk:?}? [y/N] ");
        std::io::stdout().flush().ok();
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        if !matches!(line.trim(), "y" | "Y" | "yes") {
            bail!("confirmation not given — aborted");
        }
    }

    // --- Mount the restored root ----------------------------------------
    // Guard DECLARED FIRST → dropped LAST (teardown order: the chroot
    // binds and the boot mounts come down before the root).
    let root_mnt = fresh_mount_point()?;
    let root_dev = provision::resolve_part_disk(disk, root_part)?;
    let mut args: Vec<String> = root_mount_args(root_fstype, root_subvol.as_deref());
    args.push(root_dev.display().to_string());
    args.push(root_mnt.display().to_string());
    if let Err(e) = run_mount(&args) {
        let _ = std::fs::remove_dir(&root_mnt);
        bail!(
            "{e} — has --content run? (the root subvol must exist on the provisioned disk)"
        );
    }
    let _root_guard = crate::mounts::MountGuard::new(root_mnt.clone(), true);
    println!("  ok root (p{root_part}, {sv_desc}) mounted at {}", root_mnt.display());

    // --- fstab: sanity (WARN only) + the ESP mount-point hint -------------
    let fstab_path = root_mnt.join("etc/fstab");
    let fstab = std::fs::read_to_string(&fstab_path).ok();
    if let Some(fstab) = fstab.as_deref() {
        let uuids = disk_partition_uuids(disk, &spec);
        for w in fstab_uuid_warnings(fstab, &uuids) {
            println!("  WARN: {w}");
        }
        // The restored system's own fstab wins over the conventional
        // /boot/efi fallback: CachyOS & friends mount the ESP AT /boot,
        // and an in-chroot initramfs rebuild against an empty /boot dir
        // fails outright (field 2026-12-23). Stage (b) stamped the
        // captured fs UUID, so the fstab's `UUID=` line matches the
        // manifest identity.
        let esp = manifest
            .entries
            .iter()
            .filter(|s| is_esp_source(s))
            .find_map(|s| part_of.get(&s.name).map(|p| (s, *p)));
        if let Some((s, part)) = esp {
            let dev = provision::resolve_part_disk(disk, part)?;
            let changed = apply_fstab_esp_override(
                &mut boot_mounts,
                Some(part),
                fstab,
                s.fs.as_ref().map(|f| f.uuid.as_str()),
                &[dev.display().to_string()],
            );
            for (p, old, new) in changed {
                println!(
                    "  boot:  p{p} -> <root>{new} — fstab override (the restored system \"
                    mounts the ESP here, not the conventional {old})"
                );
            }
        }
    }

    // --- Boot/ESP mounts under the restored tree -------------------------
    // Declared SECOND → dropped after the chroot binds, before the root.
    let mut _boot_guards: Vec<crate::mounts::MountGuard> = Vec::new();
    for (part, path) in &boot_mounts {
        let dev = provision::resolve_part_disk(disk, *part)?;
        let target = root_mnt.join(path.trim_start_matches('/'));
        std::fs::create_dir_all(&target)
            .with_context(|| format!("creating {}", target.display()))?;
        let args = vec![dev.display().to_string(), target.display().to_string()];
        run_mount(&args).with_context(|| format!("mounting p{part} at {target:?}"))?;
        println!("  ok p{part} mounted at {} (in-tree {path})", target.display());
        _boot_guards.push(crate::mounts::MountGuard::new(target, true));
    }

    // --- Chroot bind mounts (declared LAST → dropped FIRST) --------------
    // Reverse declaration order gives a valid teardown: run, sys, proc,
    // dev/log, dev — every child before its parent.
    for d in ["dev", "proc", "sys", "run", "tmp"] {
        std::fs::create_dir_all(root_mnt.join(d))?;
    }
    // resolv.conf for the chroot (name resolution during the rebuild) —
    // best effort, exactly like RESTORE.sh (`|| true`).
    let _ = Command::new("cp")
        .arg("/etc/resolv.conf")
        .arg(root_mnt.join("etc/resolv.conf"))
        .stderr(std::process::Stdio::null())
        .status();

    let dev_t = root_mnt.join("dev");
    run_mount(&[
        "--bind".to_string(),
        "/dev".to_string(),
        dev_t.display().to_string(),
    ])?;
    let _dev_guard = crate::mounts::MountGuard::new(dev_t.clone(), true);

    // /dev/log: cosmetic (dracut's syslog) — bind it only when the LIVE
    // system has it AND the target exists after the /dev bind (the live
    // devtmpfs provides it). Failure is silent — RESTORE.sh parity.
    // Option (not a block-local guard): a guard declared inside the `if`
    // would drop — and unmount — at the END OF THE BLOCK.
    let log_t = root_mnt.join("dev/log");
    let mut _devlog_guard: Option<crate::mounts::MountGuard> = None;
    if Path::new("/dev/log").exists() && log_t.exists() {
        if run_mount(&[
            "--bind".to_string(),
            "/dev/log".to_string(),
            log_t.display().to_string(),
        ])
        .is_ok()
        {
            _devlog_guard = Some(crate::mounts::MountGuard::new(log_t, true));
        }
    }

    let proc_t = root_mnt.join("proc");
    run_mount(&[
        "-t".to_string(),
        "proc".to_string(),
        "proc".to_string(),
        proc_t.display().to_string(),
    ])?;
    let _proc_guard = crate::mounts::MountGuard::new(proc_t, true);

    let sys_t = root_mnt.join("sys");
    run_mount(&[
        "-t".to_string(),
        "sysfs".to_string(),
        "sysfs".to_string(),
        sys_t.display().to_string(),
    ])?;
    let _sys_guard = crate::mounts::MountGuard::new(sys_t, true);

    let run_t = root_mnt.join("run");
    run_mount(&[
        "-t".to_string(),
        "tmpfs".to_string(),
        "none".to_string(),
        run_t.display().to_string(),
    ])?;
    let _run_guard = crate::mounts::MountGuard::new(run_t, true);

    // --- The chroot ------------------------------------------------------
    // The restored system's own shell — chroot resolves the command INSIDE
    // the new root, so pass the IN-TREE path (/usr/bin/sh, usrmerge; the
    // /bin/sh fallback covers pre-usrmerge trees). Passing the host-side
    // absolute path would be looked up inside the chroot and fail with
    // 127 (field bug, first --finalize run 2026-12-19). Stdio stays
    // inherited — the rebuild is slow and per-kernel progress matters.
    let sh = if root_mnt.join("usr/bin/sh").is_file() {
        Some("/usr/bin/sh")
    } else if root_mnt.join("bin/sh").is_file() {
        Some("/bin/sh")
    } else {
        None
    };
    let mut chroot_ok = false;
    match sh {
        Some(sh) => {
            println!("  chroot: initramfs + boot config + SELinux relabel …");
            // Kyo 2026-12-23: log the chroot itself; the SCRIPT body is
            // logged too (it is the command that runs — one line per stage
            // would be noise; the whole script as ONE quoted arg is exact).
            crate::runlog::cmd(&["chroot", &root_mnt.display().to_string(), sh, "-c", POST_SCRIPT]);
            let st = Command::new("chroot")
                .arg(&root_mnt)
                .arg(sh)
                .arg("-c")
                .arg(POST_SCRIPT)
                .status();
            match st {
                Ok(s) if s.success() => chroot_ok = true,
                Ok(s) => eprintln!(
                    "  WARN: chroot exited with {s} — initramfs/boot config may be incomplete; inspect {}",
                    root_mnt.display()
                ),
                Err(e) => eprintln!(
                    "  WARN: could not run chroot ({e}) — inspect {}",
                    root_mnt.display()
                ),
            }
        }
        None => eprintln!(
            "  WARN: no /usr/bin/sh or /bin/sh in the restored system — initramfs/boot-config rebuild skipped"
        ),
    }

    // Chroot failed or never ran: the SELinux relabel MUST still be
    // queued — RESTORE.sh field round 4 (2026-12-17): a provisioning
    // failure that silently dropped the relabel was only noticed after
    // the first boot.
    if !chroot_ok && root_mnt.join("etc/selinux").exists() {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(root_mnt.join(".autorelabel"))
            .with_context(|| "touching /.autorelabel from outside the chroot")?;
        println!("  SELinux: /.autorelabel queued from OUTSIDE the chroot (provisioning failed)");
    }

    // --- Stage (f): EFI NVRAM replay (best effort) -------------------------
    // Runs on the LIVE firmware, not the chroot — after the disk work.
    provision_nvram::run_nvram_replay(day_dir, disk, &spec, yes)?;

    println!();
    if chroot_ok {
        println!("post-provisioning complete — {disk:?} carries the restored system.");
    } else {
        println!("post-provisioning finished WITH WARNINGS — the chroot rebuild did NOT complete; the system may not boot until initramfs/boot config are fixed by hand.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::restore::model::{MFsIdentity, MFsMember};

    fn msrc(name: &str, source: &str, kind: &str, dev: Option<&str>) -> MSource {
        MSource {
            name: name.into(),
            source: source.into(),
            category: "tree".into(),
            kind: kind.into(),
            fs: dev.map(|d| MFsIdentity {
                fstype: "x".into(),
                uuid: "u".into(),
                label: None,
                members: vec![MFsMember { device: d.into() }],
                data_raid: None,
                meta_raid: None,
            }),
            subvol: None,
            methods: vec![],
        }
    }

    #[test]
    fn root_mount_args_covers_btrfs_and_plain() {
        assert_eq!(
            root_mount_args("btrfs", Some("@")),
            vec!["-o".to_string(), "subvol=@".to_string()]
        );
        assert_eq!(
            root_mount_args("btrfs", None),
            vec!["-o".to_string(), "subvolid=5".to_string()]
        );
        // A top-level btrfs root and an empty subvol string both mean
        // "the FS top".
        assert_eq!(
            root_mount_args("btrfs", Some("")),
            vec!["-o".to_string(), "subvolid=5".to_string()]
        );
        // Non-btrfs: no subvol option exists — plain mount.
        assert!(root_mount_args("ext4", None).is_empty());
        assert!(root_mount_args("xfs", Some("@")).is_empty());
    }

    #[test]
    fn boot_mounts_lab_pc_shape() {
        // CachyOS: ESP IS /boot (vfat p1), root btrfs p2.
        let entries = vec![
            msrc("rootfs", "/", "tree", Some("/dev/nvme0n1p2")),
            msrc("boot", "/boot", "tree", Some("/dev/nvme0n1p1")),
            msrc("gpt-nvme0n1", "GPT layout of /dev/nvme0n1", "gpt", None),
            msrc("efi-nvram", "UEFI NVRAM boot variables", "efi", None),
        ];
        let mut part_of = BTreeMap::new();
        part_of.insert("rootfs".to_string(), 2u32);
        part_of.insert("boot".to_string(), 1u32);
        let got = boot_mount_points(&entries, &part_of, 2);
        assert_eq!(got, vec![(1u32, "/boot".to_string())]);
    }

    #[test]
    fn boot_mounts_fedora_shape_shallowest_first() {
        // Fedora: p1 vfat ESP at /boot/efi, p2 ext4 /boot, p3 btrfs root.
        let entries = vec![
            msrc("rootfs", "/", "tree", Some("/dev/nvme0n1p3")),
            msrc("efi", "/boot/efi", "tree", Some("/dev/nvme0n1p1")),
            msrc("boot", "/boot", "tree", Some("/dev/nvme0n1p2")),
        ];
        let mut part_of = BTreeMap::new();
        part_of.insert("rootfs".to_string(), 3u32);
        part_of.insert("efi".to_string(), 1u32);
        part_of.insert("boot".to_string(), 2u32);
        let got = boot_mount_points(&entries, &part_of, 3);
        assert_eq!(
            got,
            vec![
                (2u32, "/boot".to_string()),
                (1u32, "/boot/efi".to_string()),
            ],
            "/boot mounts before /boot/efi (parent dir first)"
        );
    }

    #[test]
    fn boot_mounts_skips_and_dedups() {
        let entries = vec![
            // no fs identity → a directory inside the root fs
            msrc("bootdir", "/boot", "tree", None),
            // not under /boot
            msrc("home", "/home", "tree", Some("/dev/sda2")),
            // two sources sharing one partition → mounted once
            msrc("efi", "/boot/efi", "tree", Some("/dev/sda1")),
            msrc("efi2", "/boot/efi/extra", "tree", Some("/dev/sda1")),
            // unplaced (not in part_of)
            msrc("odd", "/boot/odd", "tree", Some("/dev/sdb1")),
        ];
        let mut part_of = BTreeMap::new();
        part_of.insert("efi".to_string(), 1u32);
        part_of.insert("efi2".to_string(), 1u32);
        let got = boot_mount_points(&entries, &part_of, 2);
        assert_eq!(got, vec![(1u32, "/boot/efi".to_string())], "deduped by partition, shallowest wins");
    }

    /// Field 2026-12-23: an offline capture whose ESP identity stayed
    /// unresolved (placeholder `source: /`, fstab read missed under the
    /// top-level mount) must STILL mount the ESP partition — the
    /// is_esp_source fallback (category boot + name esp / vfat identity)
    /// keys on the conventional /boot/efi target.
    #[test]
    fn boot_mounts_esp_with_unresolved_identity() {
        let esp = MSource {
            name: "esp".into(),
            source: "/".into(), // unresolved placeholder (the field bug)
            category: "boot".into(),
            kind: "tree".into(),
            fs: Some(MFsIdentity {
                fstype: "vfat".into(),
                uuid: "71DD-7353".into(),
                label: None,
                members: vec![MFsMember { device: "/dev/nvme0n1p1".into() }],
                data_raid: None,
                meta_raid: None,
            }),
            subvol: None,
            methods: vec![],
        };
        let entries = vec![
            msrc("rootfs", "/", "tree", Some("/dev/nvme0n1p2")),
            esp,
        ];
        let mut part_of = BTreeMap::new();
        part_of.insert("rootfs".to_string(), 2u32);
        part_of.insert("esp".to_string(), 1u32);
        let got = boot_mount_points(&entries, &part_of, 2);
        assert_eq!(got, vec![(1u32, "/boot/efi".to_string())]);
    }

    #[test]
    fn fstab_check_flags_missing_uuids_only() {
        let fstab = "\
# /etc/fstab (restored)
UUID=d8ed24d6-55bf-423a-94a6-b55d02386700\t/\tbtrfs\tsubvol=@\t0 0
UUID=71DD-7353\t\t\t/boot\tvfat\tdefaults\t0 2
UUID=deadbeef-0000-0000-0000-000000000000\t/srv\text4\tdefaults\t0 0
LABEL=other\t/mnt/x\text4\tdefaults\t0 0
/dev/sdb1\t/mnt/y\text4\tdefaults\t0 0
swap\tswap\tswap\t-\t-\t-
";
        let uuids = vec![
            "d8ed24d6-55bf-423a-94a6-b55d02386700".to_string(),
            "71dd-7353".to_string(), // case-insensitive (vfat volume ID)
        ];
        let w = fstab_uuid_warnings(fstab, &uuids);
        assert_eq!(w.len(), 1, "only the missing UUID warns: {w:?}");
        assert!(w[0].contains("deadbeef") && w[0].contains("/srv"), "{}", w[0]);
    }

    #[test]
    fn fstab_check_dedups_per_uuid() {
        // The root fs carries several subvol entries sharing one UUID —
        // ONE warning listing all the mounts (field run 2026-12-19: seven
        // identical lines for one missing UUID was noise).
        let fstab = "UUID=aaa\t/\tbtrfs\tsubvol=@\t0 0\nUUID=aaa\t/home\tbtrfs\tsubvol=@home\t0 0\nUUID=aaa\t/srv\tbtrfs\tsubvol=@srv\t0 0\n";
        let w = fstab_uuid_warnings(fstab, &[]);
        assert_eq!(w.len(), 1, "one warning per missing UUID: {w:?}");
        assert!(w[0].contains("/, /home, /srv"), "mounts listed together: {}", w[0]);
    }

    #[test]
    fn fstab_check_all_present_is_silent() {
        let fstab = "UUID=aaa\t/\tbtrfs\t0 0\nUUID=bbb\t/boot\tvfat\t0 2\n";
        let uuids = vec!["aaa".to_string(), "bbb".to_string()];
        assert!(fstab_uuid_warnings(fstab, &uuids).is_empty());
        // No UUIDs known at all → every UUID= entry warns (WARN-only).
        assert_eq!(fstab_uuid_warnings(fstab, &[]).len(), 2);
    }

    #[test]
    fn fstab_esp_hint_finds_the_real_boot_mountpoint() {
        // CachyOS field shape (2026-12-23): the ESP IS /boot.
        let fstab = "\
# /etc/fstab (restored)
UUID=d8ed24d6-55bf-423a-94a6-b55d02386700\t/\tbtrfs\tsubvol=@\t0 0
UUID=71DD-7353\t\t/boot\tvfat\tdefaults\t0 2
";
        // fs UUID match — case-insensitive (vfat volume ID form).
        assert_eq!(
            fstab_esp_mount_point(fstab, Some("71DD-7353"), &[]).as_deref(),
            Some("/boot")
        );
        assert_eq!(
            fstab_esp_mount_point(fstab, Some("71dd-7353"), &[]).as_deref(),
            Some("/boot")
        );
        // /dev path match when no UUID is known.
        let fstab2 = "/dev/nvme0n1p1\t/boot\tvfat\tdefaults\t0 2\n";
        assert_eq!(
            fstab_esp_mount_point(fstab2, None, &["/dev/nvme0n1p1".to_string()]).as_deref(),
            Some("/boot")
        );
        // A match OUTSIDE /boot never qualifies; no match → None.
        let fstab3 = "UUID=71DD-7353\t/data\tvfat\t0 2\n";
        assert_eq!(fstab_esp_mount_point(fstab3, Some("71DD-7353"), &[]), None);
        assert_eq!(fstab_esp_mount_point(fstab, Some("9999-AAAA"), &[]), None);
        // Shallowest wins: a stray /boot/efi line never beats /boot.
        let fstab4 = "UUID=71DD-7353\t/boot/efi\tvfat\t0 2\nUUID=71DD-7353\t/boot\tvfat\t0 2\n";
        assert_eq!(
            fstab_esp_mount_point(fstab4, Some("71DD-7353"), &[]).as_deref(),
            Some("/boot")
        );
    }

    #[test]
    fn fstab_override_rewrites_only_the_conventional_fallback() {
        let fstab = "UUID=71DD-7353\t/boot\tvfat\t0 2\n";
        // The ESP's conventional fallback gets rewritten; a resolved
        // live-path target on another partition stays untouched.
        let mut mounts = vec![
            (1u32, "/boot/efi".to_string()),
            (2u32, "/boot".to_string()),
        ];
        let changed = apply_fstab_esp_override(&mut mounts, Some(1), fstab, Some("71DD-7353"), &[]);
        assert_eq!(mounts[0].1, "/boot", "ESP fallback → fstab mountpoint");
        assert_eq!(mounts[1].1, "/boot", "resolved target untouched");
        assert_eq!(changed, vec![(1u32, "/boot/efi".to_string(), "/boot".to_string())]);
        // A different partition → no rewrite, no change reported.
        let mut mounts2 = vec![(3u32, "/boot/efi".to_string())];
        let changed2 = apply_fstab_esp_override(&mut mounts2, Some(1), fstab, Some("71DD-7353"), &[]);
        assert!(changed2.is_empty());
        assert_eq!(mounts2[0].1, "/boot/efi");
        // fstab agrees with the convention → nothing to rewrite.
        let mut mounts3 = vec![(1u32, "/boot/efi".to_string())];
        let changed3 = apply_fstab_esp_override(
            &mut mounts3,
            Some(1),
            "UUID=71DD-7353\t/boot/efi\tvfat\t0 2\n",
            Some("71DD-7353"),
            &[],
        );
        assert!(changed3.is_empty());
        assert_eq!(mounts3[0].1, "/boot/efi");
    }
}
