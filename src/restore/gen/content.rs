//! RESTORE.sh sections: OS-root mount + content restore (btrfs receive
//! / tar / squashfs / borg), boot content, credentials snapshot.

use crate::restore::aux::AuxPlan;
use crate::restore::gen::GenCtx;
use crate::restore::helpers::RECV_HELPER;

/// twin: native/exec/runners/ (`run_btrfs`, `run_squashfs`, `run_tar`,
/// `run_borg`, `run_rsync_into`) — OS root restore, same engines/order
/// (restore/TWIN.md, pairs row "d OS content").
///
/// OS root restore: btrfs receive (+ rename for named subvols), squashfs or
/// tar, plus the /boot and /boot/efi mounts.
pub(crate) fn bash_mount_os(ctx: &GenCtx) -> String {
    let mut s = String::new();
    let mut mount_extra = String::new();
    if let Some(num) = ctx.boot_num {
        mount_extra.push_str(&format!(
            "mkdir -p \"$MROOT/boot\"\nmount \"${{DISK}}p{num}\" \"$MROOT/boot\"\n"
        ));
    }
    // The ESP mount is NOT here: it belongs AFTER the /boot content restore
    // (field bug 2026-12-18 — the /boot archive carries the `boot/efi`
    // mountpoint dir with its SELinux xattr; restoring it onto an
    // already-mounted vfat fails ENOTSUP -> borg exit 1 -> set -e killed
    // the script). The boot section emits the mount right before the
    // /boot/efi content block.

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
    } else if ctx.os_engine == "squashfs" {
        // A subvol name without a btrfs root cannot happen (capture only
        // records subvol names for btrfs roots) — such a day would fall
        // through to the plain top-level path below.
        if let Some(sv) = ctx.root_subvol.as_ref().filter(|_| ctx.root_btrfs) {
            // Named subvolume on a btrfs root, packaged-only day: recreate
            // the subvolume on the fs top, rsync the image INTO it, then
            // mount the subvolume at $MROOT — fstab's `subvol=<name>`
            // resolves on first boot (the same emergency-shell gap the
            // btrfs path closes with keel_recv_rename). The post-rsync
            // mount is NOT optional: field round 4 (2026-12-17) — without
            // it $MROOT stayed an unmounted directory on the live image,
            // the chroot provisioned nothing (no initramfs rebuild, no
            // grub regeneration, no /.autorelabel) and FINISH's umount
            // found "not mounted" while its children sat on the tree.
            let topmnt = format!(
                "TOPMNT=/mnt/keel-top\nmkdir -p \"$TOPMNT\"\nmount -o subvolid=5 \"${{DISK}}p{rootnum}\" \"$TOPMNT\"\nmkdir -p \"$TOPMNT/{sv}\"\nbtrfs subvolume create \"$TOPMNT/{sv}\"\n",
                sv = sv,
                rootnum = ctx.root_num,
            );
            let mnt = format!("\"$TOPMNT/{sv}\"", sv = sv);
            let cleanup = "umount \"$TOPMNT\" && rm -rf \"$TOPMNT\"\n";
            let mount_root = format!(
                "mount -o subvol={sv} \"${{DISK}}p{rootnum}\" \"$MROOT\"\n",
                sv = sv,
                rootnum = ctx.root_num,
            );
            s.push_str(&format!(
                "
# --- MOUNT + RESTORE OS (squashfs, named subvolume '{sv}') ----------------------------
MROOT=/mnt/keel-root
say \"restoring the operating system onto ${{DISK}}p{rootnum} (btrfs subvolume '{sv}')\"
mkdir -p \"$MROOT\"
{topmnt}mkdir -p {mnt}
keel_sq_mount_rsync \"{os_rel}\" {mnt}
{cleanup}{mount_root}{mount_extra}
",
                sv = sv,
                rootnum = ctx.root_num,
                os_rel = ctx.os_rel,
                mnt = mnt,
                topmnt = topmnt,
                cleanup = cleanup,
                mount_root = mount_root,
                mount_extra = mount_extra,
            ));
        } else {
            let mount_os = format!("keel_sq_mount_rsync \"{rel}\" \"$MROOT\"", rel = ctx.os_rel);
            s.push_str(&format!(
                "
# --- MOUNT + RESTORE OS (squashfs) ----------------------------------------------------
MROOT=/mnt/keel-root
say \"restoring the operating system onto ${{DISK}}p{rootnum} (squashfs)\"
mkdir -p \"$MROOT\"
mount \"${{DISK}}p{rootnum}\" \"$MROOT\"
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
        // Named btrfs root subvolume — the same handling the squashfs
        // branch has carried since field round 4: the subvolume is
        // recreated on the fs top, the archive unpacked INTO it, then it is
        // mounted at $MROOT — so fstab's `subvol=<name>` and the kernel's
        // rootflags resolve on first boot. Without it a tar/borg root
        // landed FLAT on the btrfs top level and the first boot dropped
        // into an emergency shell (subvol=root missing).
        let named_sv = ctx.root_subvol.as_ref().filter(|_| ctx.root_btrfs);
        let cdtgt = match named_sv {
            Some(sv) => format!("$TOPMNT/{sv}"),
            None => "$MROOT".to_string(),
        };
        let mount_os = if ctx.os_engine == "borg" {
            // dca19fa:1 — borg OS capture: the archive lives in the repo
            // (BORG_REPO/BORG_ARCHIVE are set in the confirm section, where
            // the passphrase is requested too). `borg extract` has NO -C
            // (verified against borg 1.4.5): it extracts into the cwd.
            // The archive stores the FULL capture path, so strip = the
            // snapshot path's component count (`/.keel-rootfs` -> 1,
            // `/mnt/.keel-x` -> 2) unpacks the contents directly into the
            // OS root. keel/2 (no kind:) has an unknown archive shape ->
            // extract as-is and say so.
            let (_repo, _archive, strip) = ctx.os_borg.as_ref().expect("borg engine carries repo+archive");
            let strip_flag = if *strip > 0 { format!(" --strip-components {strip}") } else { String::new() };
            let k2_note = if *strip > 0 { "" } else {
                "  # keel/2 manifest — archive shape unknown, extracting as-is\n"
            };
            format!(
                "if [ ! -d \"$BORG_REPO\" ]; then\n
echo \"  the borg repo $BORG_REPO is not visible — is the backup disk mounted where the source system had it? (edit BORG_REPO in this script if not)\"\nfalse\nfi\n{note}# --bypass-lock only when the repo sits on the read-only discovery\n# mount (/mnt/keel-borg): borg's lock check fails on a write-protected\n# repo dir even for reads (verified borg 1.4.5). A rw-mounted repo keeps\n# the normal lock semantics.\nBYP=\"\"; case \"$BORG_REPO\" in /mnt/keel-borg/*) BYP=\"--bypass-lock\";; esac\ncd \"{cdtgt}\"\nborg extract $BYP --progress \"$BORG_REPO::$BORG_ARCHIVE\"{strip} || {{ rc=$?; [ \"$rc\" = 1 ] || exit \"$rc\"; echo \"  ⚠ borg finished the OS archive with warnings (exit 1) — data extracted; attributes the target filesystem cannot hold were skipped\" >&2; }}\ncd /
",
                note = k2_note,
                strip = strip_flag,
                cdtgt = cdtgt,
            )
        } else {
            format!(
                // --xattrs-include='*': tar 1.35 extract restores ONLY user.*
                // xattrs by default (xattrs.c: xattrs_kw_included,
                // archiving=false) — security.selinux would be silently
                // masked → unlabeled_t death spiral (field bug 2026-12-18).
                "keel_pv \"{rel}\" | zstd -dc | tar -x -C \"{cdtgt}\" --numeric-owner --xattrs --xattrs-include='*'",
                rel = ctx.os_rel,
                cdtgt = cdtgt,
            )
        };
        if let Some(sv) = named_sv {
            s.push_str(&format!(
                "
# --- MOUNT + RESTORE OS ({engine}, named subvolume '{sv}') ----------------------------
MROOT=/mnt/keel-root
say \"restoring the operating system onto ${{DISK}}p{rootnum} (btrfs subvolume '{sv}')\"
TOPMNT=/mnt/keel-top
mkdir -p \"$TOPMNT\"
mount -o subvolid=5 \"${{DISK}}p{rootnum}\" \"$TOPMNT\"
mkdir -p \"$TOPMNT/{sv}\"
btrfs subvolume create \"$TOPMNT/{sv}\"
{mount_os}
umount \"$TOPMNT\" && rm -rf \"$TOPMNT\"
mkdir -p \"$MROOT\"
mount -o subvol={sv} \"${{DISK}}p{rootnum}\" \"$MROOT\"
{mount_extra}
",
                sv = sv,
                rootnum = ctx.root_num,
                engine = ctx.os_engine,
                mount_os = mount_os,
                mount_extra = mount_extra,
            ));
        } else {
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
    }
    s
}

/// twin: native/provision_boot.rs (stage e) — the boot/ESP trees land on the
/// same partitions (ESP mount target differs: TWIN.md lag L1).
///
/// /boot + /boot/efi captured trees (squashfs/tar, captured under /boot).
pub(crate) fn bash_boot_content(ctx: &GenCtx) -> String {
    let mut s = String::new();
    if !ctx.boot_blocks.is_empty() {
        s.push_str("\n# --- /boot + /boot/efi content (captured trees) ------------------------------\n");
        s.push_str(&ctx.boot_blocks);
    }
    s
}

/// Credentials snapshot (shadow, gshadow, sudoers.d, machine-id, …).
pub(crate) fn bash_creds(ctx: &GenCtx) -> String {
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

#[cfg(test)]
mod tests {
    use crate::restore::gen::{NESTED_MANIFEST, TAR_ROOT_MANIFEST, generate, synth_day};
    use crate::restore::helpers::BASE_TOOLS;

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
            s.contains("keel_pv \"os/rootfs.tar.zst\" | zstd -dc | tar -x -C \"$MROOT\" --numeric-owner --xattrs --xattrs-include='*'"),
            "tar root unpack pipeline; got:\n{s}"
        );
        assert!(!s.contains("btrfs receive"), "no btrfs receive for a tar root");
        assert!(!s.contains("${{"), "no template brace leaks");
    }

    #[test]
    fn squashfs_root_restores_with_mount_rsync() {
        let m = TAR_ROOT_MANIFEST
            .replace("engine: tar", "engine: squashfs")
            .replace("os/rootfs.tar.zst", "os/rootfs.squashfs");
        let day = synth_day("sqsh-root", &m);
        let s = generate(&day).unwrap();
        let _ = std::fs::remove_dir_all(&day);
        assert!(s.contains("# --- MOUNT + RESTORE OS (squashfs)"));
        assert!(
            s.contains("keel_sq_mount_rsync \"os/rootfs.squashfs\" \"$MROOT\""),
            "squashfs root restores by mount + rsync; got:\n{s}"
        );
        assert!(!s.contains("unsquashfs -d \"$MROOT\""), "no unsquashfs in the root path");
        assert!(!s.contains("zstd -dc"), "squashfs needs no zstd pipeline");
        assert!(!s.contains("subvolid=5"), "top-level squashfs root needs no subvolume mounts");
        // the helper itself is in the script (pushed unconditionally)
        assert!(s.contains("keel_sq_mount_rsync() {"));
        assert!(s.contains("mount -t \"$mtype\" -o ro,loop"));
        assert!(s.contains("rsync -aHAX --numeric-ids --no-i-r --whole-file --info=progress2"));
        // xattr-failure fallback: a second pass without -X must not abort
        // (Kyo field report 2026-12-17: security.selinux EOPNOTSUPP on a
        // live env without an SELinux LSM)
        assert!(s.contains("retrying WITHOUT extended attributes"));
        assert!(s.contains("rsync -aHA --numeric-ids --no-i-r --whole-file --info=progress2"));
    }

    #[test]
    fn borg_root_named_subvol_recreates_it_before_extract() {
        // Kyo field day 2026-12-18: rootfs = borg archive of the NAMED btrfs
        // subvolume 'root'. The subvolume must be recreated on the fs top,
        // the archive extracted INTO it, and it mounted at $MROOT — else the
        // contents land FLAT on the btrfs top level and the first boot
        // (rootflags=subvol=root) drops into an emergency shell.
        let m = TAR_ROOT_MANIFEST
            .replace("  fs:", "  subvol: root\n  fs:")
            .replace(
                "  - engine: tar\n    ok: true\n    stream_rel: os/rootfs.tar.zst\n",
                "  - engine: borg\n    ok: true\n    archive: test-rootfs-2026\n    repo: /mnt/backup/borg\n",
            );
        let day = synth_day("borg-subvol", &m);
        let s = generate(&day).unwrap();
        let _ = std::fs::remove_dir_all(&day);
        assert!(s.contains("# --- MOUNT + RESTORE OS (borg, named subvolume 'root')"), "named-subvol header; got:\n{s}");
        assert!(s.contains("btrfs subvolume create \"$TOPMNT/root\""), "subvolume recreated on the fs top");
        assert!(
            s.contains("cd \"$TOPMNT/root\""),
            "borg extract cds into the recreated subvolume (no -C in borg); got:\n{s}"
        );
        let ext = s
            .find("borg extract $BYP --progress")
            .expect("borg extract present");
        let mnt = s
            .find("mount -o subvol=root \"${DISK}p3\" \"$MROOT\"")
            .expect("subvolume mounted at $MROOT after the extract");
        assert!(mnt > ext, "the $MROOT mount comes after the extract");
        // the OS extract must NOT target the flat top-level mount anymore
        let cds = s.find("cd \"$TOPMNT/root\"").expect("cd into subvolume");
        assert!(!s[cds..].contains("cd \"$MROOT\""), "no flat $MROOT cd after the extract");
        assert!(!s.contains("${{"), "no template brace leaks");
    }

    #[test]
    fn tar_root_named_subvol_unpacks_into_recreated_subvolume() {
        // Same placement rule for a tar OS root on a named btrfs subvolume.
        let m = TAR_ROOT_MANIFEST.replace("  fs:", "  subvol: root\n  fs:");
        let day = synth_day("tar-subvol", &m);
        let s = generate(&day).unwrap();
        let _ = std::fs::remove_dir_all(&day);
        assert!(s.contains("# --- MOUNT + RESTORE OS (tar, named subvolume 'root')"), "named-subvol header; got:\n{s}");
        assert!(s.contains("btrfs subvolume create \"$TOPMNT/root\""));
        assert!(
            s.contains("keel_pv \"os/rootfs.tar.zst\" | zstd -dc | tar -x -C \"$TOPMNT/root\" --numeric-owner --xattrs --xattrs-include='*'"),
            "tar unpacks INTO the recreated subvolume; got:\n{s}"
        );
        assert!(s.contains("mount -o subvol=root \"${DISK}p3\" \"$MROOT\""), "mounted at $MROOT after");
        assert!(!s.contains("${{"), "no template brace leaks");
    }

    #[test]
    fn squashfs_root_named_subvol_recreates_it_before_rsync() {
        // Named subvolume on a btrfs root, packaged-only day: the subvolume
        // is created on the fs top and the image rsynced INTO it, so fstab's
        // `subvol=root` resolves on first boot (no emergency shell).
        let m = TAR_ROOT_MANIFEST
            .replace("engine: tar", "engine: squashfs")
            .replace("os/rootfs.tar.zst", "os/rootfs.squashfs")
            .replace("  fs:", "  subvol: root\n  fs:");
        let day = synth_day("sqsh-subvol", &m);
        let s = generate(&day).unwrap();
        let _ = std::fs::remove_dir_all(&day);
        assert!(s.contains("# --- MOUNT + RESTORE OS (squashfs, named subvolume 'root')"));
        assert!(
            s.contains("mount -o subvolid=5 \"${DISK}p3\" \"$TOPMNT\""),
            "fs top mounted to create the subvolume; got:\n{s}"
        );
        assert!(s.contains("btrfs subvolume create \"$TOPMNT/root\""));
        assert!(
            s.contains("keel_sq_mount_rsync \"os/rootfs.squashfs\" \"$TOPMNT/root\""),
            "image rsynced into the recreated subvolume; got:\n{s}"
        );
        // Field round 4 (2026-12-17): the subvolume MUST be mounted at $MROOT
        // after the rsync — without it the chroot provisioned an empty
        // directory (no initramfs/grub rebuild, no /.autorelabel) and the
        // finish umount found nothing.
        let rsync_at = s.find("keel_sq_mount_rsync \"os/rootfs.squashfs\"").expect("rsync");
        let mnt_at = s
            .find("mount -o subvol=root \"${DISK}p3\" \"$MROOT\"")
            .expect("subvolume mounted at $MROOT after the rsync");
        assert!(mnt_at > rsync_at, "the $MROOT mount comes after the rsync");
        // the helper's unsquashfs FALLBACK stays (mount may fail), but the
        // root path itself must not call unsquashfs directly
        assert!(!s.contains("unsquashfs -d \"$MROOT"), "no direct unsquashfs in the root path");
        assert!(!s.contains("unsquashfs -d \"$TOPMNT"), "no direct unsquashfs in the subvol path");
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
}
