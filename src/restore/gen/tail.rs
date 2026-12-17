//! RESTORE.sh sections: chroot post-provisioning, NVRAM boot-entry
//! replay, finish.

use crate::restore::artifacts::nvram_loaders;
use crate::restore::gen::GenCtx;

/// Chroot post-provisioning: initramfs + boot config (distro-aware, detection
/// happens inside the chroot) and the SELinux relabel marker.
pub(crate) fn bash_chroot() -> String {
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

if ! chroot "$MROOT" /usr/bin/sh -c '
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
'
then
    echo "WARN: chroot provisioning hit an error — inspect $MROOT" >&2
    # The chroot did not run (or died early): initramfs/grub were NOT
    # rebuilt and the SELinux relabel was NOT queued. Field round 4
    # (2026-12-17): the chroot failed on a missing /usr/bin/sh because the
    # named-subvol root was never mounted at $MROOT — the relabel gap was
    # only noticed after the first boot. If the restored system uses
    # SELinux, queue the relabel from OUTSIDE the chroot so the first boot
    # still repairs the labels the xattr-less rsync fallback dropped.
    if [ -d "$MROOT/etc/selinux" ]; then
        touch "$MROOT/.autorelabel" \
            && echo "  SELinux: /.autorelabel queued from OUTSIDE the chroot (provisioning failed)" >&2
    fi
fi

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
pub(crate) fn bash_nvram(ctx: &GenCtx) -> String {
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
            // Create FIRST, drop stale only after a successful create.
            // Dropping first (the old shape) leaves the firmware with NO
            // boot entry at all when the create fails — the field-report
            // "Reboot and Select proper Boot device" brick. efibootmgr
            // errors are shown, not hidden.
            creates.push_str(&format!(
                "    if efibootmgr -c -d \"$DISK\" -p {part} -l \"{l}\" --file-dev-path; then\n        echo \"  + boot entry: {l}\"\n        keel_nvram_drop_loader \"{l}\"\n    else\n        echo \"  WARN: could not create a boot entry for {l} — firmware may need the fallback path \\EFI\\BOOT\\BOOTX64.EFI\" >&2\n    fi\n",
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
    # replaced stay behind as stale boot options unless removed. A captured
    # loader is created FIRST; only after that succeeds are stale entries
    # pointing at the same loader file dropped (case-insensitive: FAT is
    # case-insensitive and firmware display case is not consistent). Never
    # the other way round: a failed create after the drop bricks the boot.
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
pub(crate) fn bash_finish() -> String {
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
# Unmount with VISIBLE errors and a retry for busy mounts. Field report
# 2026-12-17: /boot and /boot/efi stayed mounted through this point; the
# old `umount -R … 2>/dev/null || true` hid why — and then the cleanup
# rm -rf descended INTO the still-mounted filesystems and deleted their
# contents, wiping the restored ESP (the "Reboot and Select proper Boot
# device" brick). The findmnt guard below now makes that impossible.
# Judged by STATE, not exit code (field round 4): $MROOT itself may not
# be a mount point — only its children are — and `umount -R` exits
# non-zero for that even after unmounting everything underneath.
keel_finish_umount() {
    local i out left
    for i in 1 2 3 4 5; do
        out="$(umount -R "$MROOT" 2>&1)" || true
        left="$(findmnt -rn -R "$MROOT" 2>/dev/null | awk -v m="$MROOT" '$1 == m || index($1, m "/") == 1')"
        [ -z "$left" ] && return 0
        if [ -n "$out" ]; then
            echo "  umount attempt $i/5: $out" >&2
        fi
        sleep 2
    done
    echo "  WARN: could not unmount everything under $MROOT:" >&2
    echo "$left" | sed 's/^/    /' >&2
    return 1
}
if keel_finish_umount; then
    rm -rf "$MROOT" 2>/dev/null || true
else
    echo ""
    echo "  ⚠ $MROOT still has active mounts — NOT deleting it (deleting a tree"
    echo "    with mounted filesystems would destroy the restore). Check with:"
    echo "      findmnt -R $MROOT"
    echo "    unmount whatever is left, then remove the directory by hand."
fi
say 'restore complete — reboot into the restored system'
echo
echo "If it does not boot: boot the live image, re-run the restore, and check"
echo "the ESP layout and the restored grub config (/boot/grub2/grub.cfg,"
echo "or /boot/grub/grub.cfg on Debian-family systems)."
echo "Full transcript of this run: $PWD/restore.log"
exit 0
"#,
    );
    s
}

#[cfg(test)]
mod tests {
    use crate::restore::gen::{OS_GPT_MANIFEST, generate, synth_day, synth_day_nvram};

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
        // each captured loader: created FIRST, stale registration dropped only
        // after the create succeeded. The old drop-first shape bricked the
        // firmware when the create failed (no boot entry left at all — Kyo
        // field report 2026-12-17, "Reboot and Select proper Boot device").
        let create1 = s
            .find("efibootmgr -c -d \"$DISK\" -p 1 -l \"EFI/fedora/shimx64.efi\" --file-dev-path")
            .expect("create fedora entry");
        let drop1 = s
            .find("keel_nvram_drop_loader \"EFI/fedora/shimx64.efi\"")
            .expect("drop fedora loader");
        assert!(create1 < drop1, "stale registration dropped only after a successful create");
        assert!(s.contains("keel_nvram_drop_loader \"EFI/BOOT/BOOTX64.EFI\""));
        // efibootmgr errors must be visible, not hidden behind 2>/dev/null
        assert!(
            !s.contains("--file-dev-path 2>/dev/null"),
            "NVRAM create errors must not be silenced"
        );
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

    #[test]
    fn finish_never_deletes_a_tree_with_active_mounts() {
        // Field report 2026-12-17: /boot + /boot/efi stayed mounted at FINISH;
        // the old silent `umount -R … 2>/dev/null || true` + unconditional
        // `rm -rf "$MROOT"` then deleted the still-mounted ESP contents —
        // the unbootable-target regression. The guard must gate the rm on a
        // successful umount and show umount errors.
        let day = synth_day("finishguard", OS_GPT_MANIFEST);
        let s = generate(&day).unwrap();
        let _ = std::fs::remove_dir_all(&day);
        assert!(s.contains("keel_finish_umount() {"), "retrying visible umount helper emitted");
        assert!(s.contains("if keel_finish_umount; then"), "rm gated on umount success");
        assert!(s.contains("NOT deleting it"), "mounted-tree refusal message emitted");
        // Round 4: judged by STATE, not exit code — `umount -R` exits
        // non-zero when $MROOT itself is not a mount point even after
        // unmounting all children (field log: "umount: /mnt/keel-root:
        // not mounted" ×5 despite the children being gone).
        assert!(
            s.contains("findmnt -rn -R \"$MROOT\""),
            "umount success judged by findmnt state, not exit code"
        );
        // chroot failure must queue the SELinux relabel from outside
        assert!(
            s.contains("touch \"$MROOT/.autorelabel\""),
            "chroot-failure fallback queues /.autorelabel outside the chroot"
        );
        // the old dangerous shape must be gone
        assert!(
            !s.contains("umount -R \"$MROOT\" 2>/dev/null || true"),
            "silent umount at FINISH must not survive"
        );
        // the log tee is in place (Kyo field request 2026-12-17)
        assert!(s.contains("tee >(awk \"$KEEL_AWK_FILTER\" >> \"$PWD/restore.log\")"), "restore.log tee with progress filter emitted");
        assert!(
            s.contains("split($0, seg, \"\\r\")"),
            "awk filter splits on carriage returns"
        );
        assert!(s.contains("[ -w . ]"), "log tee guarded by writability check");
        // the silent-pause message for the --no-i-r index build
        assert!(s.contains("building restore index"), "index-build message emitted");
    }

    // --- template syntax safety net -------------------------------------------
}
