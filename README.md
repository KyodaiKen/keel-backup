# keel

**Profile-driven, distribution-agnostic, bare-metal-capable system backups — written in Rust.**

`keel` detects what your system *can* be backed up with (btrfs subvolumes,
tar+zstd, squashfs, borg, pg-dump, podman-save, systemd unit state), plans a
consistent snapshot set from your **profile YAML**, and streams compressed,
verified backups to a second drive — with real progress feedback in a TUI
or in the terminal.

No machine-specific facts live in the binary: paths, UUIDs, users, services
come exclusively from your profile file and runtime detection.

## Why the name

The keel is the load-bearing spine of a ship — the thing that keeps it upright
when the sea comes over the side. A bare-metal backup is exactly that for a
system.

## What keel does today

- Capability registry with per-capability *why* (visible in TUI + `keel doctor`)
- Profile YAML: destination candidates, sources, engines, retention, env file
- Destination auto-mount (uuid / label / device / pre-mounted path) + write test
- Consistent CoW snapshots, cleaned on every exit path (even Ctrl-C)
- Engines:
  - **btrfs-send → zstd** streams with real byte-counting progress (no `pv`)
  - **tar + zstd** whole-tree archives — any filesystem; honors `excludes`
  - **squashfs** single-file images (zstd) — portable, `unsquashfs` anywhere;
    `excludes` simple names are expanded into a depth ladder (mksquashfs has no `**`)
  - **borg** — deduplicated, incremental repokey archives; passphrase
    bootstrap or hard refusal (never invents one), prune, `excludes`
- Sources beyond trees (each one self-contained, root-free where possible):
  - **pg_dump** — `pg_dump -Fc` custom-format dumps (optionally as another user via `run_as`)
  - **podman_save** — save container images; optional `podman commit` of a live container first; use `run_as: <user>` when images live in a rootless store (keel launches podman inside that user's session via machinectl)
  - **systemd_state** — `systemctl list-unit-files` captured to YAML for bare-metal restore
- A source can use several engines — `methods: [btrfs, borg]` gives both a
  fast stream and a deduplicated copy from the *same* consistent snapshot
- `manifest.yaml` receipt per backup day (what was taken, where, how to restore)
- Retention: keep newest N day directories per host (+ borg keep_daily/weekly/monthly)
- TUI: capabilities / plan / profile / live log / restore — start a run with
  Enter; the restore tab drives the native restore
- CLI: `keel run` with `indicatif` counters, `--dry-run`, `-y`; `keel restore`
  — native plan+execute, or a self-contained RESTORE.sh for live-USB rescue

## Restore

Every backup day carries a `manifest.yaml` receipt — the record of what was
captured, where, and how to get it back. Two ways to bring a day back:

### Native restore (recommended)

`keel restore --day <dir> --native` loads the manifest, prints the per-source
plan, asks `Proceed? [y/N]`, then executes — all five engines run natively
(btrfs receive, tar, plain copy, squashfs, borg extract):

```sh
keel restore --day <backup-root>/<date>/<host> --native
# everything into a different tree (e.g. a freshly installed system):
keel restore --day <dir> --native --target-dir /mnt/newroot
# one source only — 1-based index or exact name — optionally pinned to
# one of its engines (btrfs-send, squashfs, tar, borg, plain):
keel restore --day <dir> --native --source 2 --method squashfs
```

- **Non-root is fine:** steps whose target you can't write are listed before
  the confirm prompt, shown as `⊘` at runtime, and gracefully skipped — the
  rest still runs if you wish.
- **borg needs the passphrase in the environment** (`BORG_PASSPHRASE` or
  `BORG_PASSCOMMAND`) — keel never prompts for it.
- `-y/--yes` skips the confirm; without a TTY (piped/CI) the plan is printed
  and nothing runs.
- Ctrl-C twice interrupts the running engine; keel reports the partial state
  and never rolls back what was already written.

### Bare-metal script (live-USB rescue)

`keel restore --day <dir>` without `--native` generates a self-contained
**`RESTORE.sh`** (no keel, no network — just the script + the day dir). Run
it as root from any Linux live image:

```sh
./RESTORE.sh --disk /dev/nvme0n1 [--yes]
# separate captured filesystems go to user-chosen targets:
./RESTORE.sh --disk /dev/nvme0n1 --fs-disk data=/dev/nvme0n1 --fs-disk data=/dev/nvme2n1
```

The script wipes the target disk, recreates the captured GPT layout (original
partition GUIDs), recreates filesystems with the captured labels + UUIDs, then
places every captured tree:

| captured source | restore |
|---|---|
| btrfs root, named subvolume | receive + rename to the captured name (fstab `subvol=` works first boot) |
| btrfs root, top-level | receive + flatten |
| btrfs subvolume, same fs as root | receive + rename into place |
| btrfs, separate (multi-device) filesystem | `--fs-disk` per member; recreates the RAID profile, stamps the UUID, receives |
| ext4/xfs, separate filesystem | `--fs-disk name=/dev/disk`; mkfs + UUID/label stamp + tar unpack |
| ext4/xfs tree, same fs as root | tar unpack into the restored root at the source path |
| squashfs / tar artifacts | squashfs: mount read-only + rsync (`--whole-file`); tar: zstd + tar unpack (any filesystem) |
| zfs / f2fs / ufs | manual hint with the exact create/mount/unpack path |
| borg-only sources | offsite by design — extract from the repo |

Device names are never trusted: the target disk is a CLI argument, separate
filesystems are `--fs-disk` arguments, and UUIDs/labels are stamped from the
manifest so the restored fstab resolves.

**Live-environment tools** (re-evaluated 2026-12-18, Kyo): before the first
destructive step the script checks the tools this day actually needs — base
tools (util-linux/coreutils: findmnt, lsblk, sfdisk, wipefs, mount, …), the
mkfs tools for each captured filesystem type, `rsync` for squashfs artifacts,
and `efibootmgr` when NVRAM was captured — and installs what's missing via
the first available package manager (network probe first; otherwise it dies
with the list BEFORE the disk is touched; offline path: `tools-portable/bin`).
`unsquashfs`/squashfs-tools are deliberately **not** fetched: squashfs images
restore by mount + rsync, and unsquashfs is only a last-resort fallback if a
mount ever fails — if it's absent then, the script reports FATAL before
anything is destroyed. Custom keel ISOs should bake the tools in; the
bootstrap then degrades from installer to sanity check.

### Restore in the TUI

The TUI's fifth tab (**restore**) does the same interactively: pick a backup
day, toggle which sources to restore, cycle each one's method engine and
target path, then Enter → confirm overlay → the native restore runs in a
privileged child (sudo elevation, same flow as a run). `b` on a borg source
opens a read-only browse overlay into the repo (unmounted on close). Steps
that need root you don't have are `⊘`-skipped; Ctrl-C twice interrupts.

## Plan (agreed 2026-12-13)

Phases, smallest steps, one commit each — implement only in order, after review:
**P1 run-correctness** (#8a ancestors ✅ `b63f5e4` → swap helper ✅ `ec355b5` → #8b run-side swap exclusion ✅ `2b494ad` → #4 suggest/doctor swap filter ✅ `015023c` → #8c per-stream failure policy ✅ `f7866aa` → #12 dedup ✅ `d1c7f11` → #15 RESTORE.sh gate ✅ `d1c7f11`) ✅ **P1 DONE** · **P2 restore robustness** (#16 dep bootstrap ✅ `34e5151` → #13 nested streams restorable ✅ `3f7a0c4`) ✅ **P2 DONE** · **P3 suggest intelligence** (#6 bare-metal sources ✅ `d80d9e8` → #5 dest UUID ✅ `dae5e05` → #5b TUI destination picker ✅) ✅ **P3 DONE** · **P4 TUI observability** (#7a error surfacing ✅ → #7b colors ✅ → #11 root elevation ✅) ✅ **P4 DONE** · **P5 progress** (#9 wiring → #10 estimates+bar) · **P6 TUI control surface** (#14 onboarding/editing → #18 full coverage + multi-profile) · **P7 packaging** (#17 musl). **P8 native restore** ✅ (native plan+execute for all five engines — btrfs receive, tar, plain, squashfs, borg extract; TUI restore tab; RESTORE.sh kept as the bare-metal escape hatch).

Decisions: (1) a run is `complete` iff every planned source has ≥1 ok method, else `partial` + PARTIAL RESTORE.sh; (2) #16 = pre-wipe check → auto-install via detected package manager when network exists → re-check → die if still missing; (3) #13 = generator consumes nested streams as named subvolumes; (4) ordering goal: first smoke test ASAP, bells and whistles after.

## Later phases

1. ~~tar+zstd engine (non-btrfs trees)~~ ✅ · ~~squashfs engine~~ ✅
2. ~~borg (env-file passphrase)~~ ✅ · ~~pg-dump, podman-save, systemd state~~ ✅
3. ~~GPT/EFI/creds bare-metal dump + generated live-media restore script~~ ✅
4. ~~**Swap auto-exclusion**~~ ✅ (bug, found on bedroom-PC — run-side `2b494ad`, suggest/doctor side `015023c`): `suggest`/`doctor` must never offer swap partitions or swap directories as sources. Detect active swap root-free (`/proc/swaps`, `swapon --output=NAME,TYPE`), plus fstab swap entries and conventional swap paths (`/swap*`, swapfiles), and filter them out of the suggestion list.
5. **Destination UUID + TUI device picker**: `suggest` gains an option to stamp the target backup device's partition UUID into the profile's `destination:` — ✅ done as `suggest --dest DEVICE|PATH|UUID` in `dae5e05` (root-free via /dev/disk/by-uuid; whole disk → first partition with a UUID; network mounts → clear error pointing at `kind: path`). When not given, the TUI lists candidate block devices (lsblk/sysfs, root-free) and lets the user pick one interactively — ✅ done: `d` opens the destination picker (physical disks + partitions with size/model/fs UUID/label/mount point, removable & dm flags), Enter stamps the chosen `DestinationCandidate` into the profile (replacing the candidate list) and rebuilds the plan — but does **not** write to disk (Kyo, 2026-12-13: picking must not auto-save). The profile goes `UNSAVED` and `s` commits it; a quit guard never discards unsaved changes silently. Saves are **targeted edits**: only the `destination:` node is replaced in the file as written, so `keel suggest` comments and every other field survive byte-for-byte (whole-document re-serialization is only the fallback for files without a top-level `destination:` key; empty optionals no longer serialize as `null`/`[]`). At run time the mount point gets `mkdir -p` semantics before the first mount attempt (`mount(8)` refuses a missing target dir — a fresh `/mnt/backup` used to fail every candidate with a confusing error). The stamp message reports the device's current mount point when it is already mounted (desktop auto-mounts). Root-free enumeration via `/sys/block` + udev `by-uuid`/`by-label` symlinks + `/proc/self/mountinfo`; virtual devices (loop/zram/ram/dm-) excluded; boot partitions (mmcblk*boot0, *rpmb) excluded.
6. ~~**`suggest` must emit bare-metal sources**~~ ✅ `d80d9e8`: it currently only emits btrfs subvolumes, so `/boot` trees, `kind: gpt` and `kind: efi` are missing from generated profiles — yet generated RESTORE.sh *hard-requires* the gpt dump ("no partition info found in this day") and needs /boot+ESP trees for a bootable clone. `suggest` should auto-add them when detected (gpt: disk holding `/`; efi: `efibootmgr` present; /boot: separate-partition trees), and `doctor` should warn when an OS root exists without a companion gpt source.
7. **TUI log tab: colors + no swallowed errors** (bug found in bedroom-PC smoke test): (a) ~~`spawn_run` drops `plan::run`'s `Err` (`let _ =`), so a run failing before the first event (e.g. the root check) shows "run finished with errors ✘ — see log" over an *empty* log — capture the error and render it (red, full context chain)~~ ✅ done (2026-12-13): `finish_run` captures the `Err`, appends `✘ run failed: {e:#}` (full anyhow chain, red bold) to the log, and an Err OVERRIDES a preceding `Done` flag — `plan::run` emits Done *before* it bails on failed sources, so source-level failures used to show DONE/✔; verified live as non-root (root-check error lands in the log). (b) ~~log lines should print in color in the TUI~~ ✅ verified + closed 2026-12-13: event lines were ALREADY styled since Phase 0 (gray · notes, cyan ▸ destination/manifest, yellow ▶ start, green ✔ done/complete, red ✘ failed), #7a added the red finish_run line, and content parity with the CLI sink is complete (every CLI println!/eprintln! has a TUI counterpart; the CLI prints nothing after plan::run returns). Only real gap found: the status-MESSAGE line was bold-but-uncolored → now inherits the run outcome via `msg_style()` (red after failed run, green after clean one, plain bold while running / for profile messages) + test; verified live: both the ✘ log line and the message render bold red.
8. **Nested-subvolume failures kill the whole run** (bedroom-PC, verified; root causes now precise): os-root auto-expansion tried to snapshot `/mnt` (`Not a Btrfs subvolume: EINVAL`) and `/swap` (`Text file busy` — active swapfile) → run incomplete → **no RESTORE.sh**. Two distinct bugs: (a) `/mnt` is NOT a `find` false-positive — `send_plan` step 2 auto-includes ancestors of every chosen subvolume **without checking they are real subvolumes**; `mnt` was added as the ancestor of `mnt/data` and snapshotted blind. Fix: intersect ancestor inclusion with the discovered set — ✅ done in `b63f5e4` (regression tests included). (b) `/swap` is a real subvolume holding an active swapfile → snapshot EBUSY; needs swap-awareness (same family as #4, `/proc/swaps`) — ✅ run-side done in `ec355b5`+`2b494ad` (swap helper + nested-target skip with note); suggest/doctor side done in `015023c` (#4). Plus a per-stream failure policy (one bad nested subvol must not kill the run) — ✅ done in `f7866aa` (complete = every source has ≥1 ok method). Interim workaround: `subvolumes: []` on the os source (root only) + standalone sources.
9. **btrfs-send progress invisible for extra/nested streams** (bedroom-PC, verified): the `extra` data stream showed no progress during the run (jumped near-done at completion); audit per-source progress wiring (SourceTotal/Progress keyed by idx) for standalone + nested btrfs streams. Same audit covers squashfs (bedroom-PC, verified): progress shows the full raw total immediately (a `du -sb` estimate taken up front) while the compressed image file counts up, and no percent is shown — raw-total vs compressed-written are different denominators, so a percent needs the #10 estimate work (e.g. expected-compressed via a ratio estimate, or mksquashfs file-growth vs an expected image size).
10. **Size estimates wrong — too large; pct stalls low; no visual bar** (bedroom-PC, verified): e.g. root stream displayed `15% · ETA 6m 24s` at the moment it finished (actual 38.9 GiB raw → 15.2 GiB compressed). Check estimate vs. progress denominators (raw vs compressed, per-source vs global) and add a real bar gauge to the CLI progress template.
11. ~~**TUI root elevation prompt**~~ ✅ done (2026-12-13): starting a run as non-root no longer dies on the root check. Design: **elevated child process, not a TUI re-exec** — the TUI stays unprivileged (profile saves keep user ownership; matches the existing `sudo keel run` workflow), only the backup work runs as root. Flow: Enter → `y` (non-root prompt: "START BACKUP AS ROOT? — sudo authentication prompt follows") → unsaved-profile guard (the child re-reads the profile from disk, so dirty edits must be saved or discarded first; the confirm layer closes so `s` stays reachable) → terminal teardown (raw mode + alt screen off) → `sudo -v` on the freed terminal (clean auth prompt — password, fingerprint, whatever PAM offers) → TUI loop re-enters → `sudo -- <exe> [--profile P] run --json-events` spawns the privileged child; its stdout carries one JSON `RunEvent` per line, parsed through the same `apply_event` the in-process run uses, `finish_run` on completion; child stderr surfaces as diagnostics. New CLI flag `run --json-events` (implies `--yes`): machine mode — events only on stdout, nothing else, diagnostics on stderr (as non-root it exits non-zero with empty stdout — the TUI never sees a partial stream). `RunEvent` gained `Serialize/Deserialize/PartialEq` — every variant round-trips through JSON (tested); the protocol is reusable for P5/P6. Ctrl+C during elevation quits the TUI (shared process group) but the terminal is already torn down, so it stays clean. Verified live: fake-sudo happy path (all event types stream through, DONE/✔), auth-failure path (red bold `✘ elevation failed: … — no run started` + message line, TUI survives, retry/cancel work), dirty-profile guard, cancel, real-sudo handoff (auth prompt renders on the freed terminal). Pairs with #7a (surface the error).
12. ~~**Dedup: nested prober vs explicit sources**~~ ✅ `d1c7f11` (bedroom-PC, verified in manifest): os-root nested expansion captured `home` and `mnt/data` even though the profile already listed them as standalone sources → every subvolume sent twice (~33G wasted). The restore generator ignores the nested duplicates (os path takes the first ok method; `plan_aux` works off the standalone entries), so this is waste, not corruption — but `nested_send_targets` must skip discovered subvolumes whose mount point matches another profile source path.
13. ~~**Nested subvolume streams are captured but never restored**~~ ✅ `3f7a0c4` (decision 3: generator receives every ok nested btrfs-send stream of the OS source as a named subvolume — extra.subvol recorded at capture (findmnt subvol= name, else mount-path slug), keel_recv_rename mkdir -p's parents for multi-level names, top-level-root days place into $MROOT, old manifests de-slugify, non-btrfs OS roots get a WARN; failed streams never referenced): the restore os-section consumes only the FIRST ok method (`rootfs.zst`); `plan_aux` skips the os entry; nested streams (`rootfs--X.zst`) are dead weight at restore time even when they are the only copy. Either the generator must receive nested streams as named subvolumes, or the planner must not capture what restore cannot place. Today the restore-safe shape is **standalone sources** (fs identity + `subvol:` field → IntoRoot/FreshFs placement).
14. **TUI onboarding & profile editing** (Kyo, bedroom-PC): on start with no profile → auto-run doctor + suggest (show detected capabilities, seed a starting profile); interactive source selection — select/deselect what gets backed up under which source, written back to `profile.yaml` (the profile tab is currently view-only); interactive destination picker — candidate devices from lsblk/sysfs (shared with #5 — ✅ done in #5b: `d` picker + `s` save); save edited profiles from the TUI.
15. ~~**Relax the incomplete → no-RESTORE.sh gate**~~ ✅ `d1c7f11` (Kyo): RESTORE.sh IS auto-generated at run end (`write_restore_script`), but the all-or-nothing `manifest.complete` gate left a partially-successful day with no script at all. Generate whenever a gpt capture exists, with a loud PARTIAL banner listing the failed sources (a few KB, harmless to have); keep the refusal only when the gpt capture is missing.
16. ~~**RESTORE.sh has no dependency bootstrap**~~ ✅ `34e5151` (Kyo, generated-script review): resolved as designed — root check first, then a pre-wipe bootstrap: command -v check over base + per-fstype + per-engine tools (+efibootmgr when NVRAM captured), missing → package mapping (btrfs-progs/util-linux/parted/e2fsprogs/xfsprogs/dosfstools/squashfs-tools), first available manager (dnf/apt-get/pacman/zypper) installs when DNS probe says network exists, re-check, still-missing → die with the list + tools-portable/bin as the offline path; --help made line-number-proof. Generated script verified with bash -n on synthetic day dirs: the template assumes the live image already has every tool — the header even says "No keel, no network — just this script + the day dir" — and there is no `command -v` check anywhere. If the target live-USB lacks a tool, the script dies *after* the WIPE step → dead disk. Old bash implementation had a dnf section that installed missing deps; expectation: same, and "prepared for the target liveusb". Tools the generated script invokes (verified against template): `btrfs`/`mkfs.btrfs` (btrfs-progs), `zstd`, `tar`, `unsquashfs` (squashfs-tools), `efibootmgr`, `mkfs.vfat` (dosfstools), `mkfs.xfs` (xfsprogs), `sfdisk`/`findmnt`/`lsblk`/`blockdev`/`wipefs`/`mount`/`umount`/`sync` (util-linux/coreutils), `partprobe` (parted). Design tension to resolve: "no network" vs dnf-install — likely a pre-wipe dependency check that (a) detects the package manager (dnf first, then apt/pacman/zypper) and installs what's missing when network exists, else dies with the explicit missing list BEFORE any destructive step; and/or (b) the offline `tools-portable/bin` bundle the script already PATH-hooks (day dir could carry static tools — the true no-network path).
17. `musl` static binary, packaging
18. **TUI = full control surface + multiple profiles** (Kyo): the TUI must cover *every* setting expressible in `profile.yaml` (no hand-editing required for anything — sources, methods, subvolume selection, destination, exclusions, retention, …) and support creating, switching between, and saving **multiple named profiles** (per-machine / per-scenario) instead of a single profile file. Extends #14 (which covers onboarding + source selection + destination picker).
19. ~~**RESTORE.sh: auto-place squashfs/tar-only aux sources**~~ ✅ (Kyo: "RESTORE.sh should do it all automatically"): a btrfs-subvolume source whose day only has a squashfs (or tar) artifact now gets a real placement block (mount top-level, `btrfs subvolume create`, `unsquashfs -d` / `tar -x -C`, umount) instead of the echoed `MANUAL:` hint — same-fs sources get `AuxPlan::IntoRootPackaged`, separate-fs sources carry `FreshFs{packaged}` (create subvol + unpack, or unpack straight in for top-level captures); btrfs streams stay preferred when both exist; Manual hint remains for borg-only / unknown-subvol shapes. Verified against the real bedroom-PC day (mnt_data.squashfs block generated, `bash -n` clean, regenerated in place; old script kept as RESTORE.sh.pre19). 3 tests added; 127/127 pass.
20. **Automated version increment** (Kyo, 2026-12-14): once 1.0 is reached — feature complete, everything tested and working — add a facility that automates version increments: bump the version in `Cargo.toml` (and any other version references), tag the release (`vX.Y.Z`), and keep the two in sync. Trigger is manual per release; the point is to remove the manual bookkeeping.
21. **TUI mouse support** (Kyo, 2026-12-14): the stack (crossterm 0.28 / ratatui 0.29) supports mouse natively but the TUI currently ignores it (`Event::Key` only). Later stage: enable mouse capture at startup (`EnableMouseTerminal`), handle `Event::Mouse` — click = select/toggle the row under the cursor (hit-test against the flat row model, same mapping the keyboard uses), scroll wheel = list navigation, hover = highlight. "Buttons" = clickable rows/regions with hover styling (ratatui has no built-in button widget; hit-testing rows is the idiomatic equivalent). Trade-off to note: mouse capture disables the terminal's native text selection while the TUI runs (Shift-click bypasses in most terminals). Fits naturally with the restore TUI (8e) and the novice-friendly UI push.
22. **P9 — keel-aware backup root: auto-detect backup days and offer restore** (Kyo, 2026-12-15): the keel executable sits (or is automatically placed by `run`) in the **backup root** — the directory that holds the day dirs (`<backup-root>/<date>/<host>/manifest.yaml`) — NOT inside a single day. Run from there (or with the exe's dir as the scan base), keel scans the backup root for backup days, lists them (date · host · complete/incomplete · sources), and offers the restore directly: TUI opens the restore tab preloaded with the picked day; CLI gets the day list as the `--day` picker. Rescue media becomes self-describing: USB stick = keel binary + backups, no path memorization, no flags to remember. The README documents this layout as the recommended rescue setup. Detection stays offer-only — nothing is ever restored without explicit selection.

## Quick start

```sh
# 1. See what this system can back up — and why some options are hidden
keel doctor

# 2. Generate a starting profile (btrfs sources pre-filled on this host)
keel suggest > ~/.config/keel/profile.yaml
#    → edit: set destination candidates (uuid/label/device), min_free, retention

# 3. Optional: secrets go in a locked-away env file, never in the profile
echo 'BORG_PASSPHRASE=...' > ~/secrets/keel.env && chmod 600 ~/secrets/keel.env
#    → reference it:  env_file: ~/secrets/keel.env

# 4. Inspect the plan (no writes)
keel plan

# 5. TUI: browse capabilities (press i to see hidden ones + why), plan, profile —
#    then start the run from the log tab with Enter. Running as non-root? The
#    TUI elevates on demand: Enter → y → sudo auth prompt → root child run.
keel

# 6. …or plain CLI
sudo keel run --dry-run
sudo keel run
```

## Profile sketch

```yaml
name: myhost
# env_file: ~/secrets/keel.env
destination:
  candidates:
    - kind: uuid
      uuid: "1234-abcd-…"        # tried in order until one mounts
  mount_point: /mnt/backup
  backups_dir: backups
  min_free: 50G
sources:
  - path: /
    category: os
    name: rootfs
  - path: /home
    category: home
    name: home
    methods: [squashfs]          # or [btrfs, borg, tar] — mix freely
    excludes:
      - cache                    # simple name → depth ladder for squashfs
  - kind: pg_dump                # any postgres database
    database: weather
    category: data
  - kind: podman_save            # container images (+ optional commit of a live container)
    images:
      - localhost/devenv:44
    category: containers
  - kind: systemd_state          # unit files + states for bare-metal restore
    category: extra
engines:
  zstd_level: 6
retention:
  keep: 4
```

Layout on the drive: `backups/YYYY-MM-DD/<host>/<category>/<name>.zst` + `manifest.yaml`.

## Distro compatibility & snapshot behavior

**Filesystems & engines.** btrfs-send needs a btrfs subvolume root; every
other engine (squashfs, tar, borg, plain) is filesystem-agnostic. Ubuntu and
Debian default to ext4 — btrfs-send simply isn't offered there (the seed
logic pins squashfs/tar for non-btrfs roots automatically); users who chose
btrfs at install get the full treatment. All runtime tools (tar, zstd,
rsync, squashfs-tools, borg, efibootmgr) exist in every major distro's
repos.

**Snapshots are btrfs-only.** On ext4/xfs/LVM/ZFS roots there is no
snapshot machinery: capture reads the LIVE tree (hot backup — a running
system can mutate mid-capture; a torn file is possible). A snapshot failure
on a real btrfs subvolume root is a HARD error — keel refuses to silently
degrade to a possibly-inconsistent live-tree capture. Trees holding active
swap are skipped with a warning (swapoff first if they must be backed up).
Fully consistent captures of any filesystem need an offline environment —
that's what the planned slim boot-ISO mode (keel as installer, tree frozen)
is for. LVM/ZFS snapshot support and fsfreeze-style quiescing are candidate
future additions.

**xattrs matter everywhere.** tar captures and restores with `--xattrs`:
on SELinux distros that's the difference between booting and a mislabeled
death spiral; on AppArmor distros (Ubuntu/Debian) it preserves
`security.capability` (file capabilities) and `user.*` attributes instead.

**Binary portability.** The default gnu build is dynamically linked against
the build host's glibc — a binary built on a recent Fedora will NOT start on
an older distro (e.g. Ubuntu 24.04, glibc 2.39). For broad distribution use
ship the static musl build (below) — then keel runs on any distro, no
glibc floor.

## Building

The repo is a Cargo workspace with four crates: `keel-core` (all backup /
restore logic), `keel-tui` (the interactive UI — ratatui/crossterm), and the
two binaries: `keel` (full: TUI + all subcommands) and `keel-cli` (headless
— physically cannot link the TUI crates).

```sh
cargo build --release                     # gnu (fastest) → keel + keel-cli
# headless CLI-only — keel-cli never compiles ratatui/crossterm:
cargo build --release -p keel-cli
# portable one-file:
rustup target add x86_64-unknown-linux-musl
cargo build --release --target x86_64-unknown-linux-musl -p keel -p keel-cli
```

The musl builds are fully static binaries — no glibc or library dependencies
(verified: static-pie, stripped, ~4.3 MB keel / ~3.1 MB keel-cli, full test
suite green on the musl target). Copy them to a USB stick or into any
live/rescue environment and they run as-is; only the engine binaries listed
below are still needed on the target system.

Requires at runtime: `btrfs-progs`, `zstd`, `tar` (GNU), `coreutils`
(df, find), `util-linux` (findmnt).
Optional per engine/source: `squashfs-tools` (mksquashfs; plus `rsync` for
the squashfs restore path), `borgbackup`, `efibootmgr` (UEFI NVRAM capture),
`postgresql` client (pg_dump), `podman`, `systemd` (systemctl).
Runs as root (snapshots, mounting); tree-free profiles can run unprivileged
if you drop the root check — today `keel run` always wants root.

## License

MIT — see [LICENSE](LICENSE).
