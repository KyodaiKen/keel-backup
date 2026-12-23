//! Host-adaptive starting-profile generation — the `keel suggest` logic.
//!
//! One code path for both callers (keel #14):
//! - the CLI `keel suggest` (prints the YAML + detection notes), and
//! - the TUI onboarding flow (seeds a starting profile from the same
//!   detection, so what you see on screen is exactly what the CLI gives).
//!
//! The generator contains no machine-specific facts: everything it knows
//! comes from runtime detection (root fs type, nested subvolumes, separate
//! /boot and ESP partitions, the GPT disk, efibootmgr presence, swap).

use anyhow::{anyhow, Result};

use crate::{detect, engine};

/// What [`generate`] produced: the YAML document (comments included — the
/// TUI save path writes it verbatim until the user's own edits replace
/// nodes) plus the human-readable detection notes the CLI prints to stderr.
#[derive(Debug, Clone)]
pub struct Suggestion {
    pub yaml: String,
    pub notes: Vec<String>,
}

/// Offline seed context (live-USB offline backup — Kyo eb158ad#B3): every
/// detection that reads the LIVE host's layout re-roots at the read-only
/// mount of the source disk, and the GPT source names the whole disk that
/// holds the mount (auto-detection would resolve "/" on the LIVE host —
/// the wrong disk, and on an overlay live root it fails outright).
#[derive(Debug, Clone)]
pub struct OfflineSeed {
    /// Read-only mount point of the offline source
    /// (e.g. `/mnt/keel-offline-fedora`).
    pub mount: std::path::PathBuf,
    /// Whole-disk name holding the mount (e.g. `sda`, `nvme0n1`) — the
    /// `kind: gpt` source device.
    pub gpt_disk: String,
    /// B1 (Kyo 2026-12-22): filesystem-top-relative path of the DEFAULT
    /// subvolume (e.g. `@`), resolved by the two-step mount in
    /// `tui::offline` (plain mount first → findmnt reports
    /// `subvolid=N,subvol=/PATH`). `None` = the top level itself is the
    /// default (or a non-btrfs source).
    pub root_subvol: Option<String>,
    /// Whether the mount shows the btrfs TOP LEVEL (`subvolid=5`) — then
    /// EVERY sibling subvolume (@home & friends) is visible as a directory
    /// and gets seeded. `false` = the mount shows only the default
    /// subvolume (the pre-B1 view: nested subvolumes only).
    pub top_level: bool,
    /// The source disk's EFI system partition (GPT type C12A7328), ro-
    /// mounted by the picker at `/mnt/keel-offline-<disk>-esp` alongside
    /// the root — the bootloader files themselves. `None` = the disk has
    /// no ESP, or the mount failed (the picker warns and the seed keeps
    /// the "not covered" NOTE).
    pub esp_mount: Option<std::path::PathBuf>,
    /// The ESP's mount point on the SOURCE system — resolved from that
    /// system's fstab (UUID/LABEL/device match) and carried as the
    /// manifest identity, because the restore side keys boot placement on
    /// `source:` under `/boot`. `None` = unresolved (captured, but the
    /// manifest identity stays the mount path — a loud WARN says so).
    pub esp_live: Option<String>,
}

/// Pure: parse an fstab into `subvol → live mount point` (B1 mapping).
/// btrfs entries carrying `subvol=NAME` map NAME (leading `/` trimmed) to
/// their mount point; `subvol=/NAME` and `subvol=NAME` normalise alike.
/// `subvid=N` entries are skipped (the name needs a btrfs-progs lookup the
/// pure fn cannot do — fstab rarely uses them). First entry wins.
pub(crate) fn parse_fstab_subvols(fstab: &str) -> std::collections::BTreeMap<String, String> {
    let mut map = std::collections::BTreeMap::new();
    for line in fstab.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 4 || f[2] != "btrfs" {
            continue;
        }
        let mount_point = f[1];
        for o in f[3].split(',') {
            if let Some(v) = o.strip_prefix("subvol=") {
                let v = v.trim_start_matches('/');
                if !v.is_empty() {
                    map.entry(v.to_string()).or_insert_with(|| mount_point.to_string());
                }
            }
        }
    }
    map
}

/// Read + parse the fstab inside the DEFAULT subvolume (the B1 mapping).
/// `<mount>/<root_subvol>/etc/fstab` when the mount shows the top level,
/// `<mount>/etc/fstab` otherwise. Missing/unreadable → empty map (the
/// heuristic naming takes over — subvolumes absent from fstab were not
/// auto-mounted on the live system anyway).
pub(crate) fn offline_fstab_map_at(
    mount: &std::path::Path,
    root_subvol: Option<&str>,
) -> std::collections::BTreeMap<String, String> {
    let dir = match root_subvol {
        Some(r) => mount.join(r),
        None => mount.to_path_buf(),
    };
    std::fs::read_to_string(dir.join("etc").join("fstab"))
        .map(|s| parse_fstab_subvols(&s))
        .unwrap_or_default()
}

/// B1 (Kyo 2026-12-22): the LIVE mount point of a subvolume — the manifest
/// identity RESTORE.sh and the restore side key on (the capture reads the
/// offline mount; the manifest must say `/home`, not
/// `/mnt/keel-offline-nvme0n1/@home`).
///
/// `rel` = the subvolume's path relative to the mount: in-fs path in
/// top-level mode (`@home`, `@var/lib/portables`), path inside the default
/// subvolume in fallback mode (`var/lib/portables`). `map` = the fstab
/// subvol→mount-point mapping (authoritative for auto-mounted subvolumes);
/// unmapped names fall back to the Fedora/Anaconda `@name → /name`
/// heuristic. Nested subvolumes extend their containing subvolume's live
/// path.
pub(crate) fn offline_live_path(
    rel: &str,
    root_subvol: Option<&str>,
    map: &std::collections::BTreeMap<String, String>,
    top_level: bool,
) -> String {
    let norm = rel.trim_start_matches('/');
    if let Some(mp) = map.get(norm) {
        return mp.clone();
    }
    let root_live = root_subvol
        .map(|r| map.get(r.trim_start_matches('/')))
        .flatten()
        .cloned()
        .unwrap_or_else(|| "/".to_string());
    let join = |root: &str, rest: &str| -> String {
        if root == "/" {
            format!("/{rest}")
        } else {
            format!("{root}/{rest}")
        }
    };
    if top_level {
        if let Some(rs) = root_subvol {
            let rs_n = rs.trim_start_matches('/');
            if norm == rs_n {
                return root_live; // the root subvolume itself
            }
            if let Some(rest) = norm.strip_prefix(&format!("{rs_n}/")) {
                return join(&root_live, rest); // nested under the root subvol
            }
        }
        // Sibling not in fstab: heuristic — strip a leading '@'.
        format!("/{}", norm.strip_prefix('@').unwrap_or(norm))
    } else {
        // Fallback mount: everything found sits inside the default subvol.
        join(&root_live, norm)
    }
}

/// Generate a starting profile for this host. `dest` stamps the destination
/// with the backup drive's filesystem UUID (CLI `--dest`; the TUI picker
/// stamps candidates after seeding instead, so onboarding passes `None`).
pub fn generate(dest: Option<&str>) -> Result<Suggestion> {
    generate_with(dest, None)
}

/// [`generate`] with an optional OFFLINE source context: tree sources root
/// at `offline.mount` and pin tar/squashfs — NEVER btrfs: the offline mount
/// is read-only and the btrfs method needs write access for its snapshot.
/// The GPT source names `offline.gpt_disk` explicitly; the live host's
/// separate-/boot + ESP partition detection is skipped (it would describe
/// the LIVE USB's own layout, not the source's).
pub fn generate_with(dest: Option<&str>, offline: Option<&OfflineSeed>) -> Result<Suggestion> {
    let host = detect::hostname();
    let date = engine::date_local();
    let root = offline
        .map(|o| o.mount.clone())
        .unwrap_or_else(|| std::path::PathBuf::from("/"));
    let root_str = root.to_string_lossy().into_owned();
    let root_fs = detect::fs_type(&root);
    let subs_all = detect::find_nested_subvolumes(&[root_str.as_str()]);
    // Swap awareness (#4): never offer swap partitions/files/dirs as
    // sources — active swap, conventional root-level swap* paths, and fstab
    // swap entries with path specs.
    let swap_paths = crate::swap::all_known();
    let (subs, subs_swap) = crate::swap::split_swap(&subs_all, &swap_paths);

    // Seeded method per source (Kyo's seed priority, mirroring the
    // restore-side ENGINE_ORDER minus borg/plain): btrfs subvolume →
    // btrfs-send; other trees → squashfs when mksquashfs is on PATH,
    // tar otherwise. borg is never seeded (offsite by design — repo +
    // passphrase, slowest). squashfs earned its spot over tar once the
    // restore side became mount-ro + rsync (no unsquashfs dependency,
    // submount-gated capture) — field round 4, 2026-12.
    let sqfs_ok = detect::which("mksquashfs").is_some();
    let tree_method = seeded_tree_method(sqfs_ok);
    // Kyo 2026-12-23 (B3, field round 4): the OFFLINE seed carries
    // squashfs AND tar when mksquashfs is on PATH. The live ISO's
    // mksquashfs crashed on the rootfs capture (free(): invalid
    // pointer, twice), and a single-method source then ended the run
    // with NO restorable OS. tar is the rescue: present on every live
    // ISO, already supported by RESTORE.sh. Both methods run
    // (multi-method semantics); RESTORE.sh prefers squashfs.
    let offline_methods = if sqfs_ok { "squashfs, tar" } else { "tar" };

    let mut srcs = String::new();
    match offline {
        None => {
            if matches!(root_fs.as_deref(), Some("btrfs")) {
                srcs.push_str("  - path: /\n    category: os\n    name: rootfs\n    methods: [btrfs]\n");
                for s in &subs {
                    let name = s.trim_start_matches('/').replace('/', "_");
                    let cat = if s == "/home" { "home" } else { "extra" };
                    srcs.push_str(&format!("  - path: {s}\n    category: {cat}\n    name: {name}\n    methods: [btrfs]\n"));
                    if s == "/home" {
                        // P10a (Kyo, 2026-12-15): caches excluded out of the box,
                        // based on FELINE's start-backup HOME_EXCLUDES/BORG_HOME_EXCLUDES.
                        srcs.push_str(home_cache_excludes_yaml());
                    }
                }
            } else {
                srcs.push_str(&format!(
                    "  # No btrfs subvolumes detected — add your tree sources by hand.\n  # Best method on this host: {tree_method}{}\n  # (never borg for a local backup — offsite by design: repo + passphrase).\n  # e.g.  - path: /boot\n  #        category: boot\n  #        methods: [{tree_method}]\n",
                    if sqfs_ok { " (mksquashfs on PATH)" } else { " (mksquashfs not on PATH — tar it is)" }
                ));
            }
        }
        Some(o) => {
            // eb158ad#B3 + B1 (Kyo 2026-12-22): the offline mount is the
            // btrfs TOP LEVEL (subvolid=5) whenever the two-step mount in
            // `tui::offline` could set it up — then EVERY sibling subvolume
            // (@home & friends, siblings of @ in the top-level tree) is
            // visible as a directory and gets seeded. Fallback (top_level
            // false): the mount shows only the default subvolume — nested
            // subvolumes only, the pre-B1 view. Methods are squashfs/tar
            // ONLY (never btrfs — the mount is read-only and btrfs-send
            // needs write); with mksquashfs present BOTH are seeded so a
            // mksquashfs crash still leaves a restorable OS (B3 round 4).
            //
            // `path:` stays the CAPTURE path under the mount; the LIVE
            // identity (manifest `source:`) is attached by the TUI from the
            // same fstab/heuristic mapping (`offline_live_path`) — names
            // and categories below already use it so the seed reads like
            // the online one (home/cache/portables, not _@home/…).
            let root_subvol = o.root_subvol.as_deref();
            let fstab_map = offline_fstab_map_at(o.mount.as_path(), root_subvol);
            // Root source: the DEFAULT subvolume — its directory under the
            // top-level mount, or the mount itself (fallback / non-btrfs).
            let root_path = if o.top_level {
                match root_subvol {
                    Some(r) => o.mount.join(r),
                    None => o.mount.clone(),
                }
            } else {
                o.mount.clone()
            };
            srcs.push_str(&format!(
                "  - path: {}\n    category: os\n    name: rootfs\n    methods: [{offline_methods}]\n",
                root_path.display()
            ));
            if matches!(root_fs.as_deref(), Some("btrfs")) {
                for s in &subs {
                    let rel = std::path::Path::new(s)
                        .strip_prefix(o.mount.as_path())
                        .map(|r| r.to_string_lossy().trim_start_matches('/').to_string())
                        .unwrap_or_else(|_| s.clone());
                    if rel.is_empty() {
                        continue;
                    }
                    // The root subvolume's own directory IS the os source.
                    if o.top_level {
                        if let Some(rs) = root_subvol {
                            if rel == rs.trim_start_matches('/') {
                                continue;
                            }
                        }
                    }
                    let live = offline_live_path(&rel, root_subvol, &fstab_map, o.top_level);
                    let comp = live.rsplit('/').next().unwrap_or("").to_string();
                    let cat = if live == "/home" { "home" } else { "extra" };
                    let mut name = if comp.is_empty() {
                        "rootfs".to_string()
                    } else {
                        comp
                    };
                    // `@` and backtick are YAML reserved indicators — a
                    // plain scalar may not start with one (a subvolume
                    // named e.g. "@home" would break the seed's parse).
                    if name.starts_with('@') || name.starts_with('`') {
                        name = format!("_{name}");
                    }
                    srcs.push_str(&format!("  - path: {s}\n    category: {cat}\n    name: {name}\n    methods: [{offline_methods}]\n"));
                    if cat == "home" {
                        // P10a cache exclusions (same block as the online seed;
                        // they apply — tar/squashfs honour excludes, btrfs would not).
                        srcs.push_str(home_cache_excludes_yaml());
                    }
                }
            }
            // The ESP (GPT type C12A7328) is ro-mounted by the picker
            // alongside the root and captured as a tree source — the
            // bootloader files themselves (field bug 2026-12-23: the old
            // seed skipped it, so the restored disk had an empty ESP and
            // would not boot). Method is tar ONLY: the ESP is small, tar
            // is present on every live ISO, and the squashfs-crash rescue
            // dance does not apply. A SEPARATE /boot (not the ESP) still
            // lives on its own partition the picker does not mount.
            match (&o.esp_mount, &o.esp_live) {
                (Some(esp_mnt), _) => {
                    srcs.push_str(&format!(
                        "  # EFI system partition (GPT C12A7328) — the bootloader files\n  - path: {}\n    category: boot\n    name: esp\n    methods: [tar]\n",
                        esp_mnt.display()
                    ));
                    if let Some(live) = o.esp_live.as_deref() {
                        srcs.push_str(&format!(
                            "  # live path on the source system: {live} (from its fstab)\n"
                        ));
                    }
                }
                (None, _) => {
                    srcs.push_str(
                        "  # NOTE: the source disk's EFI system partition was NOT mounted\n");
                    srcs.push_str(
                        "  # (none found, or the mount failed) — the bare-metal set is\n");
                    srcs.push_str(
                        "  # incomplete. A separate /boot partition (not the ESP) is never\n");
                    srcs.push_str(
                        "  # covered by the offline picker either — extend the plan by hand.\n");
                }
            }
        }
    }

    // Bare-metal sources (#6): the generated RESTORE.sh hard-requires
    // the GPT dump (partition table + GUIDs) to recreate the layout on a
    // fresh disk, and a bootable clone needs the ESP / separate /boot trees.
    // Suggest them here instead of leaving them to be discovered by hand.
    let mut baremetal = String::new();
    let mut added_boot = false;
    let mut added_esp = false;
    match offline {
        None => {
            let root_dev = detect::device_of("/");
            // Separate /boot partition? Same device as / means it is part of the root
            // filesystem — already covered by the root source above.
            if let Some(boot_dev) = detect::device_of("/boot") {
                if root_dev.as_deref().map(|r| r != boot_dev).unwrap_or(true) {
                    baremetal.push_str(&format!(
                        "  # separate /boot partition ({boot_dev}) — not covered by the root source\n  - path: /boot\n    category: boot\n    name: boot\n    methods: [{tree_method}]\n"
                    ));
                    added_boot = true;
                }
            }
            // EFI system partition (bootloader files themselves).
            if let Some(esp_dev) = detect::device_of("/boot/efi") {
                if root_dev.as_deref().map(|r| r != esp_dev).unwrap_or(true) {
                    baremetal.push_str(&format!(
                        "  # EFI system partition — the bootloader files themselves\n  - path: /boot/efi\n    category: boot\n    name: esp\n    methods: [{tree_method}]\n"
                    ));
                    added_esp = true;
                }
            }
            // GPT layout of the root disk — always offered; RESTORE.sh needs it.
            let root_disk = detect::disk_for_mountpoint("/").unwrap_or_else(|| "<auto>".into());
            baremetal.push_str(&format!(
                "  # GPT partition layout of the disk holding / ({root_disk}) — RESTORE.sh\n  # hard-requires this dump to recreate the partition table.\n  - kind: gpt\n"
            ));
        }
        Some(o) => {
            // eb158ad#B3: the separate-/boot + ESP detection above reads the
            // LIVE host's layout (the live USB's own partitions) — skipped
            // offline. The GPT dump names the offline source's disk
            // explicitly; auto-detection would resolve "/" on the live USB
            // (wrong disk — and it fails outright on an overlay root).
            baremetal.push_str(&format!(
                "  # GPT partition layout of the offline source's disk ({}) — RESTORE.sh\n  # hard-requires this dump to recreate the partition table.\n  - kind: gpt\n    device: /dev/{}\n",
                o.gpt_disk, o.gpt_disk
            ));
        }
    }
    // UEFI NVRAM boot variables — only meaningful with efibootmgr present.
    // Same either way: efibootmgr reads the LIVE machine's NVRAM — which is
    // the machine being cloned from (correct for the offline seed too).
    let has_efi = detect::which("efibootmgr").is_some();
    if has_efi {
        baremetal.push_str("  # UEFI NVRAM boot variables (efibootmgr -v)\n  - kind: efi\n");
    } else {
        baremetal.push_str("  # UEFI NVRAM boot variables: efibootmgr not on PATH. On a UEFI machine:\n  #   sudo dnf install efibootmgr   (or your distro's equivalent)\n  # and add:  - kind: efi\n");
    }
    srcs.push('\n');
    srcs.push_str(&baremetal);

    // Destination candidate (#5): --dest stamps the backup drive's fs
    // UUID as a `kind: uuid` candidate instead of leaving `candidates: []`
    // for the user to fill in by hand.
    let candidates = match dest {
        Some(d) => {
            let uuid = detect::fs_uuid_for(d).ok_or_else(|| {
                anyhow!(
                    "--dest {d:?}: no filesystem UUID found — is it a block device, \n\
                     a mounted path, or an existing UUID? (network mounts have no fs \n\
                     UUID; use `kind: path` in the profile by hand)"
                )
            })?;
            format!("  candidates:\n    - kind: uuid\n      uuid: \"{uuid}\"\n")
        }
        None => "  candidates: []\n".to_string(),
    };

    let gen_line = match offline {
        None => format!("generated by `keel suggest` on {host} ({date})"),
        Some(_) => format!("generated by `keel suggest` in OFFLINE mode (source disk of a live-USB session) on {host} ({date})"),
    };
    let yaml = format!(
        r#"# keel profile — {gen_line}.
# Nothing here is personal to a machine: adjust paths/UUIDs to taste.
# Secrets (e.g. borg passphrases) go into the env_file, NEVER into this file.

name: {host}
description: daily system backup

# Locked-away file with KEY=VALUE lines, e.g. BORG_PASSPHRASE=... (chmod 600)
# env_file: ~/secrets/keel.env

destination:
  # Tried in order until one mounts and passes the write test.
  #   kind: uuid   →  - kind: uuid
  #                  uuid: "1234-abcd-..."
  #   kind: path   →  an already-mounted directory (used as-is)
  #   kind: device →  - kind: device
  #                   device: /dev/sdX
  #   kind: label  →  - kind: label
  #                  label: BACKUP
{candidates}
  mount_point: /mnt/backup
  backups_dir: backups
  min_free: 50G

sources:
  # Per-source extras (all optional):
  #   name: home                  # manifest label (defaults to the path name)
  #   category: home              # day-dir subdirectory (os/home/boot/…)
  #   methods: [btrfs, borg, tar, squashfs]  # default: btrfs on subvolumes, tar elsewhere; seeded sources pin the best method per source (btrfs on subvolumes, squashfs on other trees when mksquashfs is on PATH)
  #   excludes: ["ollama-models/blobs"]      # `**/name` is the portable form (tar+borg match any path ending in the component, squashfs ladders it); btrfs streams are whole-subvolume (excludes ignored there)
  # Tree extras beyond that: `path` (required), `name`, `category`.
  # Non-tree sources (kind:):  pg_dump {{database, user, host, port, run_as}}
  #                             podman_save {{images, commit {{container, tag}}, run_as}}
  #                             systemd_state {{}}
  #                             gpt {{device}} · efi {{}} · creds {{include}}
{srcs}
engines:
  zstd_level: 6
  zstd_threads: null   # null = auto

# methods:      # method settings (sources opt in via `methods: [btrfs, borg, tar, squashfs]`)
#   borg:
#     repo: /mnt/backup/borg-backups        # shared repo on the backup drive
#     passphrase_file: ~/secrets/borg.bp    # 0400, one line; opens pre-existing repos
#     compression: zstd,6
#     keep_daily: 2
#     keep_weekly: 4
#     keep_monthly: 12

retention:
  keep: 4              # keep the newest 4 day directories for this host
"#
    );

    let mut notes = Vec::new();
    match offline {
        None => {
            if matches!(root_fs.as_deref(), Some("btrfs")) {
                notes.push(format!(
                    "\n# detected btrfs on / — sources pre-filled ({} nested subvolume(s), methods: [btrfs])",
                    subs.len()
                ));
                if !subs_swap.is_empty() {
                    notes.push(format!("# skipped (swap-related): {}", subs_swap.join(", ")));
                }
            } else {
                notes.push(format!(
                    "\n# no btrfs detected on / ({root_fs:?}) — best method for tree sources here: [{tree_method}]"
                ));
            }
        }
        Some(o) => {
            notes.push(format!(
                "\n# offline source {} — tree sources use [{tree_method}] (the offline mount is read-only; btrfs-send needs write access)",
                o.mount.display()
            ));
            if let Some(esp_mnt) = &o.esp_mount {
                notes.push(format!(
                    "# ESP captured from {} (tar){}",
                    esp_mnt.display(),
                    o.esp_live
                        .as_deref()
                        .map(|l| format!(" — manifest identity {l}"))
                        .unwrap_or_default()
                ));
            }
        }
    }
    let mut bm = vec!["gpt"];
    if has_efi {
        bm.push("efi");
    }
    if added_boot {
        bm.push("/boot tree");
    }
    if added_esp {
        bm.push("ESP tree");
    }
    notes.push(format!("# bare-metal sources added: {}", bm.join(", ")));
    if let Some(d) = dest {
        notes.push(format!("# destination stamped from --dest {d:?}"));
    }
    Ok(Suggestion { yaml, notes })
}

/// The best capture method for a NON-subvolume tree source on the seed
/// host: squashfs when mksquashfs is on PATH, tar otherwise. (Subvolume
/// sources always get `btrfs` — see `generate`.) Pure so the tests can
/// pin both branches without depending on the test host's PATH.
fn seeded_tree_method(mksquashfs_on_path: bool) -> &'static str {
    if mksquashfs_on_path {
        "squashfs"
    } else {
        "tar"
    }
}

/// P10a: the cache-exclusion block seeded onto the `/home` source.
///
/// Pattern base = FELINE's `~/.scripts/start-backup` (`HOME_EXCLUDES` +
/// `BORG_HOME_EXCLUDES`), normalised into keel's portable `**/name` form:
/// borg matches `-e` patterns against the FULL path (bare names match
/// nothing — pinned empirically, borg 1.4.5), GNU tar honours the same
/// form, and [`crate::engine::squashfs::squashfs_excludes`] expands it to
/// a depth ladder. The substring match (`*cache*` components like
/// `Code Cache`) is not expressible portably — start-backup used a borg
/// `re:` regex for it; keel offers that as a commented borg-only line
/// (tar/squashfs treat it as a literal and match nothing).
/// ⚠ The btrfs method streams the whole subvolume and IGNORES excludes —
/// the P10b warning surfaces that per source+method at plan/run time.
fn home_cache_excludes_yaml() -> &'static str {
    concat!(
        "    # caches excluded from this backup (portable `**/` form — tar +\n",
        "    # borg match any path ending in the component, squashfs ladders it).\n",
        "    # ⚠ the btrfs method streams the whole subvolume: excludes are\n",
        "    # IGNORED for btrfs (they still apply to tar/borg/squashfs streams).\n",
        "    excludes:\n",
        "      - \"**/.cache\"\n",
        "      - \"**/cache\"\n",
        "      - \"**/Cache\"\n",
        "      - \"**/.local/share/baloo\"\n",
        "    # Borg-only substring match (start-backup parity — catches `Code\n",
        "    # Cache` & friends; tar/squashfs treat the regex as a literal):\n",
        "    # - \"re:(?i).*/[^/]*cache[^/]*(/|$)\"\n",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P10a: the block's INDENTATION must produce a valid profile when
    /// embedded under a `  - path: /home` source entry (the seeded YAML is
    /// what users edit by hand — a broken shape here breaks onboarding).
    #[test]
    fn home_cache_excludes_block_parses_under_a_source() {
        let doc = format!(
            "name: T\ndestination:\n  mount_point: /mnt/backup\nsources:\n  - path: /home\n    category: home\n    name: home\n{}",
            home_cache_excludes_yaml()
        );
        let prof: crate::profile::Profile =
            serde_yaml::from_str(&doc).expect("seeded home block must parse");
        let crate::profile::SourceSpec::Tree { excludes, .. } = &prof.sources[0] else {
            panic!("expected a tree source");
        };
        assert_eq!(
            excludes
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>(),
            vec!["**/.cache", "**/cache", "**/Cache", "**/.local/share/baloo"],
            "commented regex must stay a comment, patterns exact"
        );
    }

    /// P10a: the seeded home block carries the start-backup cache patterns
    /// in keel's portable form + the commented borg-only regex.
    #[test]
    fn home_cache_excludes_block_patterns() {
        let b = home_cache_excludes_yaml();
        for p in [
            "**/.cache",
            "**/cache",
            "**/Cache",
            "**/.local/share/baloo",
        ] {
            assert!(b.contains(p), "missing {p}");
        }
        assert!(b.contains("re:(?i).*/[^/]*cache[^/]*(/|$)"), "borg regex missing");
        // The regex line ships commented (borg-only; inert elsewhere).
        for line in b.lines() {
            if line.contains("re:(?i)") {
                assert!(line.trim_start().starts_with('#'), "regex must ship commented: {line}");
            }
        }
    }

    /// The generated document must be a valid profile — this is what the
    /// TUI onboarding seeds from, so a parse failure here would break
    /// onboarding just as loudly as the CLI.
    #[test]
    fn generated_yaml_parses_as_profile() {
        let s = generate(None).expect("generate must work on any Linux host");
        let prof: crate::profile::Profile =
            serde_yaml::from_str(&s.yaml).expect("suggested YAML must parse");
        assert_eq!(prof.name, detect::hostname());
        assert!(prof.retention.keep == Some(4));
        // The GPT source is offered unconditionally (RESTORE.sh needs it).
        assert!(
            prof.sources
                .iter()
                .any(|s| matches!(s, crate::profile::SourceSpec::Gpt { .. })),
            "suggested profile must include the GPT layout source"
        );
        // P10a: where the host HAS a /home subvolume source, it must carry
        // the cache excludes (host-adaptive: skipped elsewhere, e.g. the
        // overlayfs container).
        let home_excludes = prof.sources.iter().find_map(|s| match s {
            crate::profile::SourceSpec::Tree { path, excludes, .. }
                if path == std::path::Path::new("/home") =>
            {
                Some(excludes)
            }
            _ => None,
        });
        if let Some(excludes) = home_excludes {
            assert!(
                excludes.iter().any(|e| e == "**/.cache"),
                "home source must seed cache excludes: {excludes:?}"
            );
        }
        // Notes exist and mention the bare-metal addition.
        assert!(s.notes.iter().any(|n| n.contains("bare-metal sources added")));
    }

    /// Seed priority (Kyo, 2026-12-18): non-subvolume trees get squashfs
    /// when mksquashfs is on PATH, tar otherwise — never borg, never an
    /// implicit default for the seeded sources (they pin `methods:`).
    #[test]
    fn seeded_tree_method_pins_squashfs_or_tar() {
        assert_eq!(seeded_tree_method(true), "squashfs");
        assert_eq!(seeded_tree_method(false), "tar");
    }

    /// Every tree source the seed emits must carry an explicit `methods:`
    /// list matching the host: btrfs subvolume sources → [btrfs]; other
    /// trees → [squashfs] when mksquashfs is on PATH, else [tar]. borg is
    /// never seeded.
    #[test]
    fn seeded_sources_pin_the_best_method_per_source() {
        let s = generate(None).expect("generate must work on any Linux host");
        let prof: crate::profile::Profile =
            serde_yaml::from_str(&s.yaml).expect("suggested YAML must parse");
        let tree_method = if detect::which("mksquashfs").is_some() {
            "squashfs"
        } else {
            "tar"
        };
        let mut tree_sources = 0;
        for src in &prof.sources {
            if let crate::profile::SourceSpec::Tree { path, methods, .. } = src {
                tree_sources += 1;
                let m = methods.as_ref().unwrap_or_else(|| {
                    panic!("{}: seeded tree source must pin methods: (got none)", path.display())
                });
                // Per-source rule: btrfs fs → [btrfs]; any other tree → the
                // host's best tree method (a separate ext4/vfat /boot or ESP
                // on a btrfs host is still a non-btrfs tree).
                let expect: Vec<String> = if detect::fs_type(path).as_deref() == Some("btrfs") {
                    vec!["btrfs".to_string()]
                } else {
                    vec![tree_method.to_string()]
                };
                assert_eq!(
                    m, &expect,
                    "{}: seeded method mismatch",
                    path.display()
                );
                assert!(!m.iter().any(|x| x == "borg"), "borg must never be seeded");
            }
        }
        // On a btrfs host at least / + its subvolumes are seeded; on other
        // hosts the seed may carry the bare-metal trees (/boot, ESP) or
        // nothing tree-shaped at all (e.g. the overlayfs container).
        if detect::fs_type(std::path::Path::new("/")).as_deref() == Some("btrfs") {
            assert!(tree_sources >= 1, "btrfs host must seed the root source");
        }
    }

    /// A bogus --dest must fail loudly with guidance, not silently.
    #[test]
    fn bogus_dest_errors_with_guidance() {
        let e = generate(Some("/no/such/device-or-path")).unwrap_err();
        let msg = format!("{e:#}");
        assert!(msg.contains("--dest"), "error must name the flag: {msg}");
        assert!(msg.contains("no filesystem UUID"), "error must explain: {msg}");
    }

    /// eb158ad#B3: the offline seed roots tree sources at the mount (never
    /// the live "/"), pins tar/squashfs — NEVER btrfs (the offline mount is
    /// read-only) — and names the GPT device explicitly (auto-detection
    /// would resolve "/" on the live USB: wrong disk, and it fails outright
    /// on an overlay root). `/etc` stands in for a mount: it is a plain
    /// directory on every Linux host, so the non-btrfs branch seeds exactly
    /// one tree source at the "mount" root.
    #[test]
    fn offline_seed_roots_at_the_mount_and_pins_safe_methods() {
        let seed = OfflineSeed {
            mount: std::path::PathBuf::from("/etc"),
            gpt_disk: "sda".into(),
            root_subvol: None,
            top_level: false,
            esp_mount: None,
            esp_live: None,
        };
        let s = generate_with(None, Some(&seed)).expect("offline seed must generate");
        let prof: crate::profile::Profile =
            serde_yaml::from_str(&s.yaml).expect("offline seed must parse");
        let tree_method = if detect::which("mksquashfs").is_some() {
            "squashfs"
        } else {
            "tar"
        };
        let mut roots = 0;
        let mut gpt = 0;
        for src in &prof.sources {
            match src {
                crate::profile::SourceSpec::Tree { path, methods, .. } => {
                    roots += 1;
                    assert_eq!(path, std::path::Path::new("/etc"), "tree must root at the mount");
                    let m = methods.as_ref().expect("offline tree must pin methods");
                    assert!(!m.iter().any(|x| x == "btrfs"), "offline seed must never pin btrfs (ro mount)");
                    assert!(m.iter().any(|x| x == tree_method), "must pin the host tree method");
                    // B3 round 4: tar is ALWAYS part of the offline seed —
                    // the rescue method when mksquashfs crashes mid-capture.
                    assert!(m.iter().any(|x| x == "tar"), "offline seed must always carry the tar rescue");
                    if tree_method == "squashfs" {
                        assert_eq!(m[0], "squashfs", "squashfs stays first (RESTORE.sh priority)");
                    }
                }
                crate::profile::SourceSpec::Gpt { device, .. } => {
                    gpt += 1;
                    assert_eq!(
                        device.as_deref(),
                        Some(std::path::Path::new("/dev/sda")),
                        "GPT must name the offline source disk explicitly"
                    );
                }
                _ => {}
            }
        }
        assert_eq!(roots, 1, "non-btrfs offline mount seeds exactly one tree source");
        assert_eq!(gpt, 1, "the GPT source must be seeded");
        assert!(s.yaml.contains("device: /dev/sda"), "GPT device must appear in the YAML");
        // The live-host "/" must not leak into the offline seed's tree paths.
        assert!(
            !prof.sources.iter().any(|src| matches!(src,
                crate::profile::SourceSpec::Tree { path, .. } if path == std::path::Path::new("/"))),
            "offline seed must not reference the live root"
        );
    }

    /// Field bug 2026-12-23 (the boot bug): the offline seed must capture
    /// the ESP as a tar tree source when the picker mounted it — the old
    /// seed skipped it, so the restored disk carried an EMPTY ESP and
    /// would not boot. The source is category `boot`, name `esp`, method
    /// tar ONLY (small tree, tar is on every live ISO).
    #[test]
    fn offline_seed_captures_the_esp_when_mounted() {
        let seed = OfflineSeed {
            mount: std::path::PathBuf::from("/etc"),
            gpt_disk: "sda".into(),
            root_subvol: None,
            top_level: false,
            esp_mount: Some(std::path::PathBuf::from("/mnt/keel-offline-sda-esp")),
            esp_live: Some("/boot".into()),
        };
        let s = generate_with(None, Some(&seed)).expect("offline seed must generate");
        let prof: crate::profile::Profile =
            serde_yaml::from_str(&s.yaml).expect("offline seed must parse");
        let esp = prof
            .sources
            .iter()
            .find_map(|src| match src {
                crate::profile::SourceSpec::Tree { path, category, name, methods, .. }
                    if category == "boot" =>
                {
                    Some((path.clone(), name.clone(), methods.clone()))
                }
                _ => None,
            })
            .expect("the ESP tree source must be seeded");
        assert_eq!(esp.0, std::path::Path::new("/mnt/keel-offline-sda-esp"));
        assert_eq!(esp.1.as_deref(), Some("esp"));
        assert_eq!(esp.2.as_deref(), Some(&["tar".to_string()][..]), "ESP is tar-only");
        assert!(s.yaml.contains("live path on the source system: /boot"));
        // No ESP mounted → the honest NOTE, no boot source.
        let seed2 = OfflineSeed {
            esp_mount: None,
            esp_live: None,
            ..seed.clone()
        };
        let s2 = generate_with(None, Some(&seed2)).expect("offline seed must generate");
        assert!(s2.yaml.contains("EFI system partition was NOT mounted"));
        let prof2: crate::profile::Profile =
            serde_yaml::from_str(&s2.yaml).expect("offline seed must parse");
        assert!(
            !prof2.sources.iter().any(|src| matches!(src,
                crate::profile::SourceSpec::Tree { category, .. } if category == "boot")),
            "without an ESP mount there must be no boot source"
        );
    }

    /// B1 (Kyo 2026-12-22): the fstab subvol→live-path mapping. Only btrfs
    /// entries with `subvol=` count; `subvol=/NAME` and `subvol=NAME`
    /// normalise alike; comments, non-btrfs lines and `subvid=` entries are
    /// skipped; the FIRST entry for a subvolume wins.
    #[test]
    fn fstab_subvol_map_parses_btrfs_entries() {
        let fstab = "# comment line\n\
                     UUID=aaa / btrfs subvol=@ 0 0\n\
                     UUID=aaa /home btrfs subvol=@home 0 0\n\
                     UUID=bbb /boot ext4 defaults 1 2\n\
                     UUID=aaa /var/cache btrfs subvol=/@cache 0 0\n\
                     UUID=aaa /srv btrfs subvid=300 0 0\n\
                     UUID=aaa /home btrfs subvol=@wrong 0 0\n\
                     \n\
                     UUID=ccc /data btrfs subvol=data 0 0\n";
        let map = parse_fstab_subvols(fstab);
        assert_eq!(map.get("@").map(String::as_str), Some("/"));
        assert_eq!(map.get("@home").map(String::as_str), Some("/home"), "first entry wins");
        assert_eq!(map.get("@cache").map(String::as_str), Some("/var/cache"), "leading / trimmed");
        assert_eq!(map.get("data").map(String::as_str), Some("/data"));
        assert!(!map.contains_key("300"), "subvid= entries are skipped");
        // First-wins is per SUBVOLUME NAME: the duplicate /home line names a
        // different (unused) subvolume, so it gets its own entry — harmless.
        assert_eq!(map.get("@wrong").map(String::as_str), Some("/home"));
        assert_eq!(map.len(), 5, "ext4 + subvid + comment lines contribute nothing");
    }

    /// B1: the live-path mapping every mode of the offline seed/manifest
    /// identity uses — fstab first, nested subvolumes extend their
    /// containing subvolume, unmapped names fall back to the @name → /name
    /// heuristic.
    #[test]
    fn offline_live_path_maps_all_modes() {
        let mut map = std::collections::BTreeMap::new();
        map.insert("@".to_string(), "/".to_string());
        map.insert("@home".to_string(), "/home".to_string());
        map.insert("@cache".to_string(), "/var/cache".to_string());

        // Top-level mode: fstab hits, root subvol, nested, heuristic.
        assert_eq!(offline_live_path("@home", Some("@"), &map, true), "/home");
        assert_eq!(offline_live_path("@", Some("@"), &map, true), "/", "the root subvol is /");
        assert_eq!(offline_live_path("@cache", Some("@"), &map, true), "/var/cache", "fstab beats the heuristic");
        assert_eq!(
            offline_live_path("@var/lib/portables", Some("@"), &map, true),
            "/var/lib/portables",
            "nested subvolumes extend the root's live path"
        );
        assert_eq!(offline_live_path("@srv", Some("@"), &map, true), "/srv", "heuristic for unmapped siblings");
        // Root subvol with a custom name (FELINE-style `root`), top-level
        // mode: nesting extends the root subvol's live path.
        assert_eq!(
            offline_live_path("root/var/lib/machines", Some("root"), &map, true),
            "/var/lib/machines"
        );
        // Fallback mode (mount = default subvol): everything is nested.
        assert_eq!(offline_live_path("var/lib/portables", Some("@"), &map, false), "/var/lib/portables");
        assert_eq!(offline_live_path("var/lib/portables", None, &map, false), "/var/lib/portables");
        // Unidentified root subvol + top level: heuristic only.
        assert_eq!(offline_live_path("@home", None, &map, true), "/home");
        // A root_live that is not "/" (fstab says the root subvol lives
        // elsewhere — exotic, but the join must not produce //).
        let mut map2 = std::collections::BTreeMap::new();
        map2.insert("@".to_string(), "/os".to_string());
        assert_eq!(offline_live_path("@/var/log", Some("@"), &map2, true), "/os/var/log");
    }
}
