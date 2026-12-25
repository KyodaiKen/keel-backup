# The twin contract: generated RESTORE.sh ↔ native restore

Two restore paths, one behavior. **Kyo's locked design (2026-12-18): native Rust
(`keel restore --native`) is the primary path; the generated RESTORE.sh is the
emergency fallback** — no keel needed, just the script + the day dir. "All
enabled" must equal RESTORE.sh's behavior.

**The rule:** a fix that touches one twin lands in **both** — or the difference
is registered in the Known lags table below with its field rationale. Precedents
(both landed in one commit, both field-verified):

- `cb4a6c4` — NVRAM device-path form: native `provision_nvram.rs` + generated
  `tail.rs` (the `--file-dev-path` File()-only form gets dropped by firmware on
  reboot; the `HD(1,GPT,…)` default form survived Kyo's reboot).
- `af28f23` — receive landing guard: native `run_btrfs` + shell
  `keel_recv_rename` (clear the empty plain dir before snapshotting, refuse
  non-empty/subvolume loudly, verify landing with `btrfs subvolume show`;
  field-proven 11/11).

**Markers:** every twin item carries a grep-able `twin:` line as the first line
of its doc comment (`/// twin: …` on items, `//! twin: …` on module headers).
`grep -rn "twin:" src/` finds every marker; this table is the index.

## The pairs

| Stage | Generated RESTORE.sh (bash) | Native (`keel restore --native`) | Notes |
|---|---|---|---|
| a–c provisioning | `gen/script.rs` `bash_wipe_layout` + `bash_filesystems` (emits `mkfs_one`) | `native/provision.rs` (stages a–c; `mkfs_specs`, `render_layout`) | Same commands, same order, same WARN-on-stamp-failure posture. sfdisk replay: `render_layout` ↔ the generator's `/dev/KEELTARGET` sed dance. Device naming: bash hardcodes `${DISK}p<N>`; native tries `<disk>p<N>` then `<disk><N>` (identical on nvme, better on sda). UUID order differs — lag **L2**. |
| d OS content | `gen/content.rs` `bash_mount_os` + `helpers.rs` (`RECV_HELPER`, `MOUNT_RSYNC_HELPER`, `BORG_HELPER`, `PV_HELPER`) | `native/exec/runners/` (`run_btrfs`, `run_squashfs`, `run_tar`, `run_borg`, `run_rsync_into`) | Sub-pairs below. |
| d · btrfs receive | `keel_recv_rename` (`RECV_HELPER`) | `runners/receive.rs` `run_btrfs` | btrfs-progs has no `subvolume rename` — received copy moved via instant CoW snapshot + delete; new subvol identified by before/after `btrfs subvolume list` diff (`pick_received_subvol` ↔ the shell `comm -13 … awk -F/ 'NF==1' \| head -n1` idiom). Landing guard per `af28f23`. |
| d · squashfs | `keel_sq_mount_rsync` (`MOUNT_RSYNC_HELPER`) | `runners/mod.rs` `run_squashfs` | Loop-mount read-only + rsync out, replacing unsquashfs everywhere (Kyo 2026-12-17); non-root → `unsquashfs -no-xattrs` fallback, same shape both sides. |
| d · rsync leg | the rsync inside `keel_sq_mount_rsync` + `gen/aux.rs` rsync blocks | `runners/rsync.rs` `run_rsync_into` | Two-pass: full `-aHAX`, then no-xattrs retry (field 2026-12-17: live env without SELinux LSM → EOPNOTSUPPORT must not abort). No `--delete` — the mount is read-only. |
| d · borg | `keel_borg_find_repo` + `keel_borg_place` (`BORG_HELPER`) | `runners/borg.rs` `run_borg` | Env-only passphrase posture both sides (keel never prompts, never injects). Repo discovery differs — lag **L3**. |
| d · progress | `keel_pv` (`PV_HELPER`) | `runners/progress.rs` (`LineProgress`, `TICKS`) | **Related, divergent by design — not a strict twin.** Bash pipes engines through pv; native parses the engines' own progress (`--info=progress2` etc.). |
| e boot/ESP + chroot | `gen/mod.rs` `boot_blocks` (ESP mount emitted at generation) + `gen/content.rs` `bash_boot_content` + `gen/tail.rs` `bash_chroot` | `native/provision_boot.rs` (stage e) | ESP mount target differs — lag **L1**; the fstab-driven ESP override (`fstab_esp_mount_point`, `apply_fstab_esp_override`) is native-only. Chroot: both run the restored system's OWN tooling (dracut / update-initramfs / mkinitcpio; update-grub vs grub2-mkconfig) — never the live image's. ESP mount timing: bash mounts it AFTER the /boot content block (field bug 2026-12-18 — the /boot archive carries the `boot/efi` mountpoint dir with its SELinux xattr; restoring onto a mounted vfat fails ENOTSUP → `set -e` killed the script). |
| f NVRAM replay | `gen/tail.rs` `bash_nvram` (+ `keel_nvram_drop_loader`, `keel_nvram_ids`) | `native/provision_nvram.rs` (stage f) | Shared parser: `artifacts::nvram_loaders` (pure, field-tested). Shared rules: **create-before-drop** (a failed create after the drop bricks boot — "Reboot and Select proper Boot device"); only `ids_before` entries droppable; description normalized (backslash/tab → slash/space, lowercased — FAT is case-insensitive) and matched component-leading (`shim.efi` never matches `myshim.efi`); no `--file-dev-path` flag (`cb4a6c4`). BootOrder re-emit (`efibootmgr -o`) both sides. |
| aux placement | `gen/aux.rs` `bash_aux` (`IntoRootPackaged` / `FreshFs` / `MANUAL` blocks) | `native/provision_content/placement.rs` (+ `content.rs` orchestration) | Named root subvol + packaged engine unpacks INTO `<top>/<sv>` (field round 4, 2026-12-17 — a flat packaged root leaves stage-(c) `@` empty → emergency shell on first boot). btrfs-send subvol source → target = FS-top mount; `run_btrfs` renames onto `<top>/<subvol>` (receiving INTO the path would nest one level too deep). |

## Known lags (registered differences — do NOT "fix" one side in isolation)

- **L1 — ESP mount target.** Bash bakes the target at GENERATION time
  (`gen/mod.rs` `boot_blocks`: the source's live path from the manifest
  identity; an unresolved identity (placeholder `/`) falls back to the
  conventional `/boot/efi`; no runtime check). Native mounts at the captured
  path AND applies a runtime fstab override (`provision_boot.rs`
  `fstab_esp_mount_point` / `apply_fstab_esp_override`: CachyOS & friends mount
  the ESP AT `/boot`; field 2026-12-23 — "Boot path '/boot' is not a mounted
  FAT32 boot partition"). Fix = handover §6 task 4 (bash mirror), OUT of the
  refactor.
- **L2 — UUID stamp order.** Bash: the capture's own partition-uuid field
  (keel/2 style) wins, else the manifest `fs:` identity (`gen/script.rs`).
  Native: manifest-FIRST (`provision.rs` `mkfs_specs`, rationale in its doc
  comment): the gpt.info `uuid` field is the GPT PARTITION GUID; on kernels
  exposing sysfs `uuid`, stamping it over the fs UUID breaks fstab `UUID=`
  matching (vfat: a GUID is never a valid FAT serial → random serial → `/boot`
  unmountable on first boot). Fix = §6 task 4.
- **L3 — borg repo discovery.** Bash re-discovers the repo at run time
  (`keel_borg_find_repo`: existing mounts first, then read-only probing of
  unmounted filesystems — the live image's mount points differ from the source
  system's). Native's plan carries the repo (`run_borg` takes `step.repo`; the
  backup root is mounted/scanned by keel itself — P9). Documented difference,
  not a known bug — ask Kyo before changing either side.
- **L4 — NVRAM `-l` leading-slash polish.** `-l "/EFI/BOOT/BOOTX64.EFI"`
  (leading slash) produces a File node byte-identical to the firmware's own
  entries; deferred — needs a reboot to verify (handover §2).

## Related axis (not this contract)

`native/exec/mod.rs` — the tar pipeline is the RESTORE-direction twin of
`engine::tar`'s capture (same flags, mirrored). Capture↔restore symmetry lives
in the engine modules; this table covers gen↔native only.

## Maintenance

1. Before touching either side of a pair, read this table + the item's `twin:`
   marker.
2. Fix BOTH sides in one commit, or add a row to Known lags (field rationale +
   commit reference).
3. New restore feature → decide which path(s) it lands on; if both, add the
   markers + a table row in the same commit.
4. The bash mirror fixes for L1/L2 themselves are handover §6 task 4 — a
   separate task, Kyo's call.
