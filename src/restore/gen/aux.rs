//! RESTORE.sh section: aux-source placement (btrfs receive + rename,
//! fresh filesystems, packaged unpacks, manual hints).

use crate::restore::aux::AuxPlan;
use crate::restore::gen::GenCtx;

/// Aux sources (step 7): same-fs subvolumes placed into the root, separate
/// filesystems rebuilt fresh, everything else gets a manual hint.
pub(crate) fn bash_aux(ctx: &GenCtx) -> String {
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
                // #19: packaged-only day on the OS filesystem — create the
                // subvolume on the OS disk and unpack the archive into it, so
                // fstab's `subvol=<name>` resolves without any manual step.
                AuxPlan::IntoRootPackaged { name, source, artifact, engine, subvol } => {
                    let unpack = match engine.as_str() {
                        "squashfs" => format!("keel_sq_mount_rsync \"{artifact}\" \"$AUXMNT/{subvol}\""),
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
                    // flatten. A packaged artifact (#19) skips the receive:
                    // create the subvolume (or unpack straight in, top-level) and
                    // unpack the archive into it.
                    let (place, miss) = if let Some(eng) = packaged {
                        let unpack = |dir: String| match eng.as_str() {
                            "squashfs" => format!("keel_sq_mount_rsync \"{artifact}\" \"{dir}\""),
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
                        format!("keel_sq_mount_rsync \"{artifact}\" \"{mountpt}\"")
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
                        format!("keel_sq_mount_rsync \"{artifact}\" \"$MROOT/{target}\"")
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

#[cfg(test)]
mod tests {
    use crate::restore::gen::{PACKAGED_HOME_MANIFEST, SEPARATE_FS_MANIFEST, generate, synth_day};

    #[test]
    fn generated_script_freshfs_packaged_unpacks_into_resolved_mount() {
        // #19 + the $mountpt bug: a separate-device btrfs source captured
        // only as squashfs must unpack into the RESOLVED mount point. The
        // template carries the mount point as a literal token — there is no
        // $mountpt bash variable, and a bare `$mountpt` expands to empty at
        // runtime (the rsync would write to /data instead).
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
            s.contains("keel_sq_mount_rsync \"extra/data.squashfs\" \"/mnt/keel-data/data\""),
            "packaged FreshFs must restore into the resolved mount point, got:\n{s}"
        );
        assert!(!s.contains("$mountpt"), "no $mountpt bash variable exists in the template");
        assert!(!s.contains("${{"), "no template brace leaks");
    }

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
        // srv: squashfs-only same-fs subvolume → mount+rsync into it
        assert!(s.contains("btrfs subvolume create \"$AUXMNT/srv\""));
        assert!(s.contains("keel_sq_mount_rsync \"extra/srv.squashfs\" \"$AUXMNT/srv\""));
        assert!(!s.contains("unsquashfs -d \"$AUXMNT"), "no unsquashfs in the aux path");
        // both need the fs-top mount to create subvolumes
        assert!(s.contains("mount -o subvolid=5 \"${DISK}p3\" \"$AUXMNT\""));
        // the OS root itself is still a tar unpack into a plain mount
        assert!(
            s.contains("keel_pv \"os/rootfs.tar.zst\" | zstd -dc | tar -x -C \"$MROOT\" --numeric-owner"),
            "tar root unpack alongside packaged aux"
        );
        assert!(!s.contains("${{"), "no template brace leaks");
    }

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
}
