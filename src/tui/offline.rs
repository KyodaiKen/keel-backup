//! Bug 3b1e608-2 (Kyo): OFFLINE backup — when a LIVE environment is
//! detected, the plan's tree sources point at the LIVE system's paths,
//! so a "backup" would capture the live session instead of the installed
//! system (Kyo: "I can't start an offline backup"). The source disk
//! picker mounts the installed system's partition read-only and REMAPS
//! every absolute tree source onto the mount point (method (a) — Kyo
//! 2026-12-21: "the engine should use method (a)"). The profile on disk
//! is never touched — the remap lives in the in-memory plan only.
//!
//! eb158ad#B3: a PRISTINE live-host seed (never edited) is RE-SEEDED
//! against the mounted disk instead of remapped — its GPT source
//! auto-resolves to "/" (the live USB's overlay root: the build fails
//! outright, which is why `b` did nothing).
//!
//! Kyo 1aaca6d#B1: the picker opens when the greeting menu's Manage/Start
//! entries fire in a live environment (NOT at startup — that covered the
//! menu with keys going to the invisible picker underneath), plus the
//! [Source] button / `o` and the start-confirm `y` path.
//! Kyo 1aaca6d#B2: the picker lists DISKS, not partitions — the plan's
//! GPT source needs the whole disk name (a partition like nvme0n1p2
//! fails the /sys/block check), so each row is a disk whose largest
//! unmounted fs partition is the ro-mount target.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use crossterm::event::KeyCode;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Block;
use ratatui::Frame;

use crate::engine::human;
use crate::profile::{self, SourceSpec};
use crate::restore::discover::{self, MountCandidate};
use crate::suggest;
use crate::tui::buttons;
use crate::tui::modals::overlay;
use crate::tui::state::State;

/// One offline SOURCE (Kyo 1aaca6d#B2): a whole disk + the filesystem
/// partition that carries it. The picker lists DISKS because the plan's
/// GPT source needs the whole disk name — a partition (`nvme0n1p2`)
/// fails the /sys/block check ("wrong device name?"). The disk's LARGEST
/// unmounted fs partition is the ro-mount target (the root fs dwarfs the
/// EFI/boot partitions).
#[derive(Debug, Clone)]
pub(crate) struct OfflineSource {
    /// Whole-disk kernel name (`nvme0n1`).
    pub(crate) disk: String,
    /// lsblk MODEL of the disk — display only.
    pub(crate) model: String,
    /// The mount target: the disk's largest unmounted fs partition.
    pub(crate) part: MountCandidate,
}

/// The open offline source picker: candidate disks (lsblk order) +
/// the cursor.
#[derive(Debug, Clone)]
pub(crate) struct OfflineSourcePicker {
    pub(crate) disks: Vec<OfflineSource>,
    pub(crate) sel: usize,
    /// The live-env reason that opened the picker (shown in the header).
    pub(crate) reason: String,
}

/// A mounted + remapped offline source (set after a successful pick;
/// the mount guard lives in the discovery held-guards registry — the
/// `/mnt/keel-*` sweep catches uncatchable leaks at the next restore).
#[derive(Debug, Clone)]
pub(crate) struct OfflineMount {
    pub(crate) dev: PathBuf,
    pub(crate) mnt: PathBuf,
    /// The disk's EFI system partition, ro-mounted alongside the root
    /// (field bug 2026-12-23: the old flow never captured the ESP, so the
    /// restored disk carried an empty ESP and would not boot). `None` =
    /// the disk has no ESP or the mount failed (warned, never fatal).
    pub(crate) esp: Option<OfflineEsp>,
}

/// The ro-mounted ESP of an offline source (see [`OfflineMount::esp`]).
#[derive(Debug, Clone)]
pub(crate) struct OfflineEsp {
    /// The ESP partition device (e.g. `/dev/nvme0n1p1`).
    pub(crate) dev: PathBuf,
    /// Its ro mount point: `/mnt/keel-offline-<disk>-esp`.
    pub(crate) mnt: PathBuf,
    /// The ESP's mount point on the SOURCE system (`/boot`, `/boot/efi`
    /// — resolved from that system's fstab): the manifest identity the
    /// restore side keys boot placement on. `None` = unresolved.
    pub(crate) live: Option<String>,
}

/// Pure: the ESP partition name from `lsblk -rn -o NAME,PARTTYPE /dev/<disk>`
/// output — the partition whose GPT type is C12A7328-F81F-11D2-BA4B-
/// 00A0C93EC93B (case-insensitive; lsblk prints it lowercase). The first
/// match wins (a GPT disk carries exactly one ESP). `None` = no ESP on
/// this disk — NOT an error: plenty of machines boot legacy/BIOS.
fn parse_esp_partition(lsblk_out: &str) -> Option<String> {
    const ESP_TYPE: &str = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b";
    for line in lsblk_out.lines() {
        let mut fields = line.split_whitespace();
        let (Some(name), Some(parttype)) = (fields.next(), fields.next()) else {
            continue;
        };
        if parttype.eq_ignore_ascii_case(ESP_TYPE) {
            return Some(name.to_string());
        }
    }
    None
}

/// Pure: the ESP's live mount point on the SOURCE system, from that
/// system's `/etc/fstab` — match the first entry whose device spec is
/// `UUID=<uuid>` (case-insensitive; vfat volume IDs), `LABEL=<label>`, or
/// the bare `/dev/<part>` path (basename match — fstab may name the same
/// partition directly). Swap-style mount points and comments are skipped.
/// `None` = the fstab does not name the ESP — the manifest identity stays
/// the mount path (the caller warns loudly).
fn esp_live_path_from_fstab(
    fstab: &str,
    uuid: Option<&str>,
    label: Option<&str>,
    part: &str,
) -> Option<String> {
    for line in fstab.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 2 {
            continue;
        }
        let (spec, mnt) = (fields[0], fields[1]);
        if mnt.starts_with('[') || mnt == "swap" || mnt == "none" {
            continue; // swap-style entries carry no real mount point
        }
        let matched = match spec.strip_prefix("UUID=") {
            Some(u) => uuid.map(|want| u.eq_ignore_ascii_case(want)).unwrap_or(false),
            None => match spec.strip_prefix("LABEL=") {
                Some(l) => label.map(|want| l == want).unwrap_or(false),
                None => {
                    // Bare /dev/ spec — match the partition by basename.
                    let base = spec.rsplit('/').next().unwrap_or("");
                    base == part
                }
            },
        };
        if matched {
            return Some(mnt.to_string());
        }
    }
    None
}

// ---- key actions ---------------------------------------------------------------

/// B1 (Kyo 2026-12-23): the disk's offline mount point is an ACTIVE
/// mount (this session's earlier pick, or a manual mount) — re-picking
/// that disk failed with the leftover-mount-point error, so the picker
/// must not offer it at all. Cancel remains the way to stay on the
/// current source.
fn offline_mount_active(mp: &Path) -> bool {
    mp.exists()
        && std::process::Command::new("mountpoint")
            .arg("-q")
            .arg(mp)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
}

/// B1: split the scanned disks into pickable + already-mounted (kept in
/// scan order; the skipped ones are named by disk for the status line).
fn filter_mounted_disks(disks: Vec<OfflineSource>) -> (Vec<OfflineSource>, Vec<String>) {
    let (kept, skipped): (Vec<_>, Vec<_>) = disks
        .into_iter()
        .partition(|d| !offline_mount_active(&offline_mountpoint(&d.disk)));
    (kept, skipped.into_iter().map(|d| d.disk).collect())
}

/// `y` on the start confirm in a LIVE env (with no offline source yet):
/// enumerate unmounted filesystem partitions and open the picker.
pub(crate) fn open_source_picker(st: &mut State) {
    match fetch_source_disks() {
        Ok(disks) if !disks.is_empty() => {
            let (disks, skipped) = filter_mounted_disks(disks);
            if disks.is_empty() {
                st.msg = format!(
                    "{} already mounted as an offline source — nothing else to pick; cancel (esc/q) to stay on it",
                    skipped.join(", ")
                );
                return;
            }
            let reason = crate::tui::restoretab::disks::live_env_reason()
                .unwrap_or_else(|| "live environment".into());
            let n = disks.len();
            st.offline_picker = Some(OfflineSourcePicker { disks, sel: 0, reason });
            st.msg = format!(
                "live environment detected — pick the disk to back up ({n} found){}; Enter mounts its filesystem ro + remaps the plan",
                if skipped.is_empty() {
                    String::new()
                } else {
                    format!(" — {} already mounted, cancel stays on it", skipped.join(", "))
                }
            );
        }
        Ok(_) => {
            st.msg = "no unmounted filesystem partitions found — mount the installed system's partition first (or its root is already mounted)".into();
        }
        Err(e) => {
            st.msg = format!("offline source scan failed: {e:#}");
            offline_err_dialog(
                st,
                "offline source scan failed",
                &e,
                "No disk was scanned — the picker stays closed; retry (y) or mount the source's partition manually.",
            );
        }
    }
}

/// lsblk → one row per disk that carries an unmounted real-filesystem
/// partition (Kyo 1aaca6d#B2: DISKS, not partitions — see OfflineSource).
pub(crate) fn fetch_source_disks() -> Result<Vec<OfflineSource>> {
    let out = std::process::Command::new("lsblk")
        .args(["-b", "-P", "-o", "NAME,PATH,FSTYPE,LABEL,SIZE,MOUNTPOINT,TYPE,MODEL"])
        .output()
        .context("running lsblk")?;
    if !out.status.success() {
        bail!(
            "lsblk failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(parse_offline_sources(&String::from_utf8_lossy(&out.stdout)))
}

/// Pure: lsblk -P output → the offline source rows (disks + their best
/// partition). A disk qualifies when at least one of its partitions
/// carries a real, unmounted filesystem (crypto/LVM/swap/mounted/loop
/// stay out — the same SKIP_FSTYPES the discovery parser uses). Child
/// matching: the partition name continues the disk name and the rest
/// starts with a digit or `p` (sda → sda1, nvme0n1 → nvme0n1p2; sdaa1 is
/// NOT sda's child). The LARGEST qualifying partition is the mount
/// target — the root fs dwarfs the EFI/boot partitions.
pub(crate) fn parse_offline_sources(out: &str) -> Vec<OfflineSource> {
    use crate::restore::discover::{parse_pairs, SKIP_FSTYPES};
    struct Row {
        name: String,
        path: String,
        fstype: String,
        label: String,
        size: u64,
        mount: String,
        dtype: String,
        model: String,
    }
    let rows: Vec<Row> = out
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|line| {
            let pairs = parse_pairs(line);
            let get = |k: &str| {
                pairs
                    .iter()
                    .find(|(kk, _)| kk == k)
                    .map(|(_, v)| v.clone())
                    .unwrap_or_default()
            };
            Row {
                name: get("NAME"),
                path: get("PATH"),
                fstype: get("FSTYPE"),
                label: get("LABEL"),
                size: get("SIZE").parse().unwrap_or(0),
                mount: get("MOUNTPOINT"),
                dtype: get("TYPE"),
                model: get("MODEL"),
            }
        })
        .collect();
    let mut v: Vec<OfflineSource> = Vec::new();
    for r in &rows {
        if r.dtype != "disk" || r.name.is_empty() {
            continue;
        }
        let best = rows
            .iter()
            .filter(|c| {
                c.dtype == "part"
                    && c.name.strip_prefix(r.name.as_str()).is_some()
                    && c.name[r.name.len()..]
                        .starts_with(|ch: char| ch.is_ascii_digit() || ch == 'p')
                    && !SKIP_FSTYPES.contains(&c.fstype.as_str())
                    && c.mount.is_empty()
                    && !c.path.is_empty()
            })
            .max_by_key(|c| c.size);
        if let Some(p) = best {
            v.push(OfflineSource {
                disk: r.name.clone(),
                model: r.model.clone(),
                part: MountCandidate {
                    dev: std::path::PathBuf::from(&p.path),
                    name: p.name.clone(),
                    fstype: p.fstype.clone(),
                    label: p.label.clone(),
                    size_bytes: p.size,
                },
            });
        }
    }
    v
}

pub(crate) fn offline_up(st: &mut State) {
    if let Some(p) = st.offline_picker.as_mut() {
        if p.sel > 0 {
            p.sel -= 1;
        }
    }
}

pub(crate) fn offline_down(st: &mut State) {
    if let Some(p) = st.offline_picker.as_mut() {
        p.sel = (p.sel + 1).min(p.disks.len().saturating_sub(1));
    }
}

/// `r`: re-run the partition scan (the cursor clamps to the new list).
pub(crate) fn offline_rescan(st: &mut State) {
    match fetch_source_disks() {
        Ok(disks) if !disks.is_empty() => {
            let (disks, skipped) = filter_mounted_disks(disks);
            if disks.is_empty() {
                st.msg = format!(
                    "rescan: {} already mounted as an offline source — the list is unchanged",
                    skipped.join(", ")
                );
                return;
            }
            let n = disks.len();
            if let Some(p) = st.offline_picker.as_mut() {
                p.sel = p.sel.min(n.saturating_sub(1));
                p.disks = disks;
            }
            st.msg = format!(
                "rescanned — {n} disk(s){}",
                if skipped.is_empty() {
                    String::new()
                } else {
                    format!(" ({} already mounted — not listed)", skipped.join(", "))
                }
            );
        }
        Ok(_) => st.msg = "rescan found no unmounted partitions — the list is unchanged".into(),
        Err(e) => {
            st.msg = format!("rescan failed: {e:#}");
            offline_err_dialog(
                st,
                "rescan failed",
                &e,
                "The picker stays open with the previous list — retry (r) or cancel (esc/q).",
            );
        }
    }
}

/// Esc/q: close the picker. The start confirm stays armed — `y` reopens
/// the picker, `n`/Esc cancels the start.
pub(crate) fn offline_close(st: &mut State) {
    st.offline_picker = None;
    st.msg = "offline source picker closed — y reopens it, n cancels the start".into();
}

/// Kyo 2026-12-22: an error during an overlay operation must surface as a
/// modal ON TOP of the open overlay — a status-bar line under the picker
/// is easy to miss. The dialog registers its rect with the click guard
/// like every other modal; OK (or Esc) closes it and the overlay
/// underneath stays open, as the message promises.
fn offline_err_dialog(st: &mut State, title: &str, e: &anyhow::Error, hint: &str) {
    let mut body: Vec<String> = crate::tui::render::wrap(&format!("{e:#}"), 84);
    body.push(String::new());
    body.push(hint.to_string());
    crate::tui::dialogs::open(
        st,
        crate::tui::dialogs::DialogState::confirm(title, &body, &[("OK", "close")]),
    );
}

/// Enter: mount the picked partition read-only, remap the plan's tree
/// sources onto it, rebuild the plan. The mount guard is held ONLY after
/// a successful rebuild — any failure tears the mount down (guard drop)
/// and the picker stays open with the reason in the message.
pub(crate) fn offline_pick_enter(st: &mut State) {
    let Some(c) = st
        .offline_picker
        .as_ref()
        .and_then(|p| p.disks.get(p.sel))
        .cloned()
    else {
        return;
    };
    match mount_and_remap(st, &c) {
        Ok(warn) => {
            st.offline_picker = None;
            // Read the record back (the persistent "offline mode is on"
            // state — the fields are what a future status indicator shows).
            if let Some(m) = st.offline_mount.as_ref() {
                let esp_note = m.esp.as_ref().map(|e| {
                    format!(
                        " · ESP {} captured from {}{}",
                        e.dev.display(),
                        e.mnt.display(),
                        e.live.as_deref()
                            .map(|l| format!(" (live {l})"))
                            .unwrap_or_default()
                    )
                });
                st.msg = format!(
                    "offline source {} mounted at {} — plan rebuilt against the offline source (see the plan tab); y starts the backup{}{}",
                    m.dev.display(),
                    m.mnt.display(),
                    esp_note.unwrap_or_default(),
                    warn.map(|w| format!(" · {w}")).unwrap_or_default()
                );
            }
        }
        Err(e) => {
            st.msg = format!("offline source failed: {e:#} — picker stays open");
            offline_err_dialog(
                st,
                "offline source failed",
                &e,
                "The picker stays open — fix the problem, pick another disk, or cancel (esc/q).",
            );
        }
    }
}

// ---- mount + remap ---------------------------------------------------------------

/// The mount point for an offline source: `/mnt/keel-offline-<name>` —
/// inside the sweep's `/mnt/keel-*` territory (uncatchable leaks get
/// swept at the next restore run, same posture as the discovery
/// auto-mounts).
fn offline_mountpoint(name: &str) -> PathBuf {
    Path::new("/mnt").join(format!("keel-offline-{name}"))
}

fn mount_and_remap(st: &mut State, c: &OfflineSource) -> Result<Option<String>> {
    let mp = offline_mountpoint(&c.disk);
    if mp.exists() {
        bail!(
            "{} already exists (leftover mount point?) — clear it or pick another disk",
            mp.display()
        );
    }
    std::fs::create_dir(&mp).with_context(|| format!("creating {}", mp.display()))?;
    let (root_subvol, top_level, warn) = match mount_offline_source(&c.part.dev, &mp) {
        Ok(v) => v,
        Err(e) => {
            let _ = std::fs::remove_dir(&mp);
            return Err(e);
        }
    };
    let guard = crate::mounts::MountGuard::new(mp.clone(), true);
    // Field bug 2026-12-23 (the boot bug): ro-mount the disk's ESP
    // alongside the root — never fatal, every failure warns and the seed
    // falls back to the "not covered" NOTE.
    let (esp, esp_warn) = mount_offline_esp(&c.disk, &mp, root_subvol.as_deref());
    let warn = match (warn, esp_warn) {
        (Some(a), Some(b)) => Some(format!("{a} · {b}")),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    // Re-pick (eb158ad#B3): release the previously held offline guards
    // FIRST — the old source's mounts must go before new ones are held
    // (and before the session's teardown pass sees both).
    if let Some(old) = st.offline_mount.as_ref() {
        let old_mnt = old.mnt.clone();
        discover::release_held(&old_mnt);
        if let Some(old_esp) = old.esp.as_ref() {
            let old_esp_mnt = old_esp.mnt.clone();
            discover::release_held(&old_esp_mnt);
        }
    }
    // Remap + rebuild BEFORE holding the guard: a failed build must not
    // leave the mount held (dropping the guard tears it down).
    let Some((pp, prof)) = st.profile.as_ref().cloned() else {
        drop(guard);
        bail!("no profile loaded — the plan tab should have one");
    };
    // Re-seed vs remap (eb158ad#B3): a PRISTINE live-host seed (never
    // edited) describes the LIVE root — its GPT source auto-resolves to
    // "/" (the overlay root on a live USB: the build fails outright, which
    // is exactly why `b` did nothing). Re-generate the seed against the
    // offline mount instead: detection roots at the mount, the GPT names
    // the source disk, methods are tar/squashfs (the ro mount forbids
    // btrfs snapshots). A user-edited profile keeps the remap path — its
    // explicit choices must survive.
    let (reseeded_yaml, remapped) = if st.seeded.is_some() && !st.profile_edited {
        // Kyo 1aaca6d#B2: the row IS the disk now — no disk_of() derivation
        // (it took a bare kernel name; the full /dev/ path fell through to
        // the partition name, which is what failed the /sys/block check).
        let seed = suggest::OfflineSeed {
            mount: mp.clone(),
            gpt_disk: c.disk.clone(),
            root_subvol: root_subvol.clone(),
            top_level,
            esp_mount: esp.as_ref().map(|e| e.mnt.clone()),
            esp_live: esp.as_ref().and_then(|e| e.live.clone()),
        };
        let sug = suggest::generate_with(None, Some(&seed))
            .map_err(|e| anyhow!("offline re-seed failed: {e:#}"))?;
        let p: profile::Profile = serde_yaml::from_str(&sug.yaml)
            .context("offline re-seed failed to parse")?;
        (Some(sug.yaml), p)
    } else {
        (
            None,
            remap_profile_paths(
                &prof,
                &mp,
                &c.disk,
                crate::detect::which("mksquashfs").is_some(),
            ),
        )
    };
    let mut plan = crate::plan::build_plan(&pp, &remapped)
        .context("plan rebuild against the mounted source failed")?;
    // B1 manifest identity: the manifest's `source:` must be the LIVE path
    // (RESTORE.sh keys on "/" for the OS; the restore side places by path)
    // while the capture reads `tree` — the offline mount. Without this the
    // offline manifest said `/mnt/keel-offline-nvme0n1` and RESTORE.sh
    // failed with "no restorable OS capture" (Kyo 2026-12-22).
    apply_offline_manifest_identity(&mut plan, &mp, root_subvol.as_deref(), top_level, esp.as_ref());
    st.plan = Some(plan);
    st.plan_err = None; // the rebuilt plan is good — no stale banner
    // The in-memory profile follows the plan — every edit path rebuilds
    // the plan from `st.profile`, so a stale (live-root) profile here
    // would silently undo the remap on the next edit.
    st.profile = Some((pp.clone(), remapped));
    if let Some(y) = reseeded_yaml {
        st.seeded = Some(y);
        st.profile_dirty = true; // re-seeded — not on disk until saved
        st.profile_edited = false;
        st.needs_name = true; // `s` asks for a name under profiles/
        st.name_set_in_editor = false;
        st.touched.insert("destination");
    } else {
        // Remapped user profile: the sources node now differs from the
        // file — mark it so a targeted save rewrites it consistently.
        st.touched.insert("sources");
    }
    st.offline_mount = Some(OfflineMount {
        dev: c.part.dev.clone(),
        mnt: mp.clone(),
        esp,
    });
    // The guards move into the held registry — they live for the session
    // (root first, then the ESP: teardown is innermost-first, and the two
    // are siblings, so the order between them does not matter).
    let mut guards = vec![guard];
    if let Some(e) = st.offline_mount.as_ref().and_then(|m| m.esp.clone()) {
        guards.push(crate::mounts::MountGuard::new(e.mnt.clone(), true));
    }
    discover::hold_guards(guards);
    Ok(warn)
}

/// Mount the offline source read-only (B1, Kyo 2026-12-22): btrfs gets a
/// TWO-STEP mount — first plain (the kernel mounts the DEFAULT subvolume),
/// then its identity is read from findmnt (`subvolid=N`, `subvol=/PATH`);
/// when that is not the top level, the mount is switched to `subvolid=5`
/// so EVERY sibling subvolume becomes visible. A plain mount hides @home
/// & friends: they are siblings of @ in the top-level tree, invisible
/// from inside @. If the top-level switch fails, the plain mount is
/// restored and detection degrades to the pre-B1 nested-subvolume view
/// (a warning says so). Non-btrfs: one plain mount.
///
/// Returns (default subvolume's in-fs path, top-level mounted, degrade
/// warning).
fn mount_offline_source(dev: &Path, mp: &Path) -> Result<(Option<String>, bool, Option<String>)> {
    let mount_cmd = |extra: &str| {
        let opts = if extra.is_empty() {
            "ro".to_string()
        } else {
            format!("ro,{extra}")
        };
        let mut cmd = std::process::Command::new("mount");
        cmd.arg("-o").arg(opts).arg(dev).arg(mp);
        cmd
    };
    let ok = |o: &std::io::Result<std::process::Output>| o.as_ref().map(|x| x.status.success()).unwrap_or(false);
    let out = mount_cmd("").output().context("spawning mount")?;
    if !out.status.success() {
        bail!(
            "mounting {} ro: {}",
            dev.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    // What did the kernel actually mount? findmnt reports the subvolume
    // identity in its OPTIONS field (verified: `subvolid=257,subvol=/root`).
    let line = match std::process::Command::new("findmnt")
        .args(["-n", "-o", "FSTYPE,OPTIONS"])
        .arg(mp)
        .output()
    {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        _ => String::new(),
    };
    let mut it = line.split_whitespace();
    let fstype = it.next().unwrap_or("");
    let opts = it.collect::<Vec<_>>().join(" ");
    if fstype != "btrfs" {
        return Ok((None, false, None));
    }
    let subvolid = crate::detect::findmnt_opt(&opts, "subvolid");
    // `subvol=/` (top-level mount) trims to empty → None (no subvol name).
    let subvol = crate::detect::findmnt_opt(&opts, "subvol")
        .map(|v| v.trim_start_matches('/').to_string())
        .filter(|v| !v.is_empty());
    if subvolid.as_deref() == Some("5") {
        // The top level itself is the default subvolume.
        return Ok((None, true, None));
    }
    // Default subvolume != top level → switch to `subvolid=5`. In-place
    // remount first (no unmount window), then umount+mount. EVERY success
    // is VERIFIED with a fresh findmnt (Kyo 2026-12-22 field report: a
    // switch that exited 0 but left the plain view behind made the re-seed
    // claim a top-level mount whose `@` directory did not exist — the plan
    // build then failed on the phantom `<mount>/@` path). Only a verified
    // subvolid=5 counts as top level; anything else falls through to the
    // next attempt, and the final plain restore degrades honestly (the
    // warning names what the mount actually shows).
    if mount_switch_verified(&mount_cmd("remount,subvolid=5").output(), mp) {
        return Ok((subvol, true, None));
    }
    let _ = std::process::Command::new("umount").arg(mp).output();
    if mount_switch_verified(&mount_cmd("subvolid=5").output(), mp) {
        return Ok((subvol, true, None));
    }
    if !ok(&mount_cmd("").output()) {
        bail!(
            "mounting {} ro (and restoring the plain mount after the subvolid=5 attempt failed)",
            dev.display()
        );
    }
    let seen = crate::detect::mounted_subvolid(mp).unwrap_or_else(|| "?".to_string());
    Ok((
        subvol,
        false,
        Some(format!(
            "could not mount the btrfs top level (subvolid=5) — the mount still shows subvolid={seen}; only the default subvolume is visible; sibling subvolumes may be missing from the plan"
        )),
    ))
}

/// A mount command succeeded AND the mount now really shows subvolid=5
/// (verify-don't-trust — see the switch comment above).
fn mount_switch_verified(out: &std::io::Result<std::process::Output>, mp: &Path) -> bool {
    out.as_ref().map(|x| x.status.success()).unwrap_or(false)
        && crate::detect::mounted_subvolid(mp).as_deref() == Some("5")
}

/// Field bug 2026-12-23 (the boot bug): ro-mount the source disk's EFI
/// system partition (GPT type C12A7328) at `/mnt/keel-offline-<disk>-esp`
/// alongside the root, so the seed can capture the bootloader files. NEVER
/// fatal — every failure path returns a loud WARN and `None` (the root
/// backup proceeds; the seed carries the "not covered" NOTE instead).
///
/// `root_mp` is the root mount whose `/etc/fstab` resolves the ESP's LIVE
/// mount point (the manifest identity the restore side keys on).
fn mount_offline_esp(
    disk: &str,
    root_mp: &Path,
    root_subvol: Option<&str>,
) -> (Option<OfflineEsp>, Option<String>) {
    let out = std::process::Command::new("lsblk")
        .args(["-rn", "-o", "NAME,PARTTYPE"])
        .arg(format!("/dev/{disk}"))
        .output();
    let lsblk = match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        Ok(o) => {
            return (
                None,
                Some(format!(
                    "lsblk could not read the partition types of /dev/{disk} ({}) — the ESP was not captured",
                    String::from_utf8_lossy(&o.stderr).trim()
                )),
            )
        }
        Err(e) => return (None, Some(format!("lsblk failed ({e}) — the ESP was not captured"))),
    };
    let Some(part) = parse_esp_partition(&lsblk) else {
        return (None, None); // no ESP on this disk — normal (legacy/BIOS machines)
    };
    let dev = PathBuf::from(format!("/dev/{part}"));
    let mp = offline_mountpoint(&format!("{disk}-esp"));
    if mp.exists() {
        if offline_mount_active(&mp) {
            // An active mount of THIS disk's ESP (manual mount, or a
            // previous session's leftover) — reuse it; no guard is held
            // over a mount we did not create (the /mnt/keel-* sweep is
            // the safety net, same posture as the root mount's B1 skip).
            let warn = format!("the ESP was already mounted at {} — reusing it", mp.display());
            return (
                Some(OfflineEsp {
                    dev,
                    mnt: mp,
                    live: esp_live_identity(&part, root_mp, root_subvol),
                }),
                Some(warn),
            );
        }
        return (
            None,
            Some(format!(
                "{} exists but is not a mount (leftover?) — the ESP was not captured; clear it and re-pick",
                mp.display()
            )),
        );
    }
    if let Err(e) = std::fs::create_dir(&mp) {
        return (
            None,
            Some(format!("creating {} failed ({e}) — the ESP was not captured", mp.display())),
        );
    }
    let mount = std::process::Command::new("mount")
        .arg("-o")
        .arg("ro")
        .arg(&dev)
        .arg(&mp)
        .output();
    let bad = match mount {
        Ok(o) if o.status.success() => None,
        Ok(o) => Some(format!(
            "mounting {} ro failed: {} — the ESP was not captured",
            dev.display(),
            String::from_utf8_lossy(&o.stderr).trim()
        )),
        Err(e) => Some(format!("mounting {} failed ({e}) — the ESP was not captured", dev.display())),
    };
    if let Some(w) = bad {
        let _ = std::fs::remove_dir(&mp);
        return (None, Some(w));
    }
    crate::runlog::cmd(&[
        "mount",
        "-o",
        "ro",
        &dev.display().to_string(),
        &mp.display().to_string(),
    ]);
    let live = esp_live_identity(&part, root_mp, root_subvol);
    (
        Some(OfflineEsp { dev, mnt: mp, live: live.clone() }),
        live.map(|_| None).unwrap_or_else(|| {
            Some(format!(
                "the ESP's fstab entry was not found on the source system — its manifest identity stays the mount path (boot placement on the restore side may need a hand)"
            ))
        }),
    )
}

/// Pure: candidate paths for the SOURCE system's fstab under an offline
/// root mount. In the top-level (subvolid=5) view the mount root holds the
/// subvolume DIRECTORIES — the fstab sits under the default subvolume
/// (`@/etc/fstab`), not directly at the mount (field 2026-12-23: the naive
/// single-path read missed it, the ESP identity never got stamped, and the
/// manifest said `source: /`). Plain view: the mount IS the default
/// subvolume — fstab directly under it.
fn fstab_candidate_paths(root_mp: &Path, root_subvol: Option<&str>) -> Vec<std::path::PathBuf> {
    let mut candidates = vec![root_mp.join("etc").join("fstab")];
    if let Some(r) = root_subvol.filter(|r| !r.is_empty() && *r != "/") {
        candidates.push(root_mp.join(r).join("etc").join("fstab"));
    }
    candidates
}

/// The ESP's live mount point from the SOURCE system's fstab (UUID/LABEL/
/// device match against blkid). Best effort: an unreadable fstab, a
/// missing blkid, or no matching entry → `None` (the caller warns).
fn esp_live_identity(part: &str, root_mp: &Path, root_subvol: Option<&str>) -> Option<String> {
    let fstab = fstab_candidate_paths(root_mp, root_subvol)
        .iter()
        .find_map(|p| std::fs::read_to_string(p).ok())?;
    let export = std::process::Command::new("blkid")
        .args(["-o", "export"])
        .arg(format!("/dev/{part}"))
        .output()
        .ok()?;
    if !export.status.success() {
        return None;
    }
    let mut uuid = None;
    let mut label = None;
    for line in String::from_utf8_lossy(&export.stdout).lines() {
        if let Some(v) = line.strip_prefix("UUID=") {
            uuid = Some(v.to_string());
        } else if let Some(v) = line.strip_prefix("LABEL=") {
            label = Some(v.to_string());
        }
    }
    esp_live_path_from_fstab(&fstab, uuid.as_deref(), label.as_deref(), part)
}

/// B1 manifest identity (Kyo 2026-12-22): give every tree source the LIVE
/// path as its manifest `source:` and the filesystem-top subvolume name as
/// its `subvol:`. The capture reads `tree` — the offline mount — but the
/// manifest identity RESTORE.sh and the restore side key on must describe
/// the SOURCE machine ("/" for the OS, "/home", …); the live-path
/// resolution in `run` would otherwise find the LIVE USB's own subvolumes.
/// The fs identity block resolves from the mount path at run time (correct
/// device) and is untouched.
fn apply_offline_manifest_identity(
    plan: &mut crate::plan::Plan,
    mp: &Path,
    root_subvol: Option<&str>,
    top_level: bool,
    esp: Option<&OfflineEsp>,
) {
    let map = suggest::offline_fstab_map_at(mp, root_subvol);
    for it in plan.items.iter_mut() {
        let Some(tree) = it.tree.as_deref() else { continue };
        // The ESP mount is NOT under the root mount — it is its own
        // partition. Its manifest identity is the SOURCE system's live
        // path (/boot, /boot/efi — from that system's fstab), because
        // the restore side keys boot placement on `source:` under /boot.
        // Unresolved (no fstab match) → keep the mount path (the picker
        // already warned) and leave the item untouched.
        if let Some(e) = esp {
            if tree == e.mnt.as_path() {
                if let Some(live) = &e.live {
                    it.manifest_source = Some(live.clone());
                }
                continue;
            }
        }
        let Ok(rel) = tree.strip_prefix(mp) else { continue };
        let rel = rel.to_string_lossy().trim_start_matches('/').to_string();
        it.manifest_source = Some(if rel.is_empty() {
            "/".to_string()
        } else {
            suggest::offline_live_path(&rel, root_subvol, &map, top_level)
        });
        it.manifest_subvol = if rel.is_empty() {
            // The mount itself is the root: its subvolume is the default.
            root_subvol.map(|s| s.trim_start_matches('/').to_string())
        } else {
            // Subvolume root under the mount → its filesystem-top name
            // ("@home", "@/var/lib/portables" → "@var/lib/portables").
            crate::detect::subvol_path_from_top(tree)
        };
    }
}

/// Pure: clone the profile, re-root every ABSOLUTE tree source path at
/// `mnt` (`/` becomes the mount point itself), give a device-less GPT
/// source the offline disk (eb158ad#B3: auto-detection resolves "/" on the
/// LIVE host — wrong disk, and it fails outright on an overlay root), and
/// swap the tree methods for the read-only offline world (df2315e#B2).
/// An EXPLICIT GPT device is a deliberate choice and passes through.
/// Relative creds paths and pg/podman/systemd-state sources pass through
/// untouched — the remap is for the live filesystem trees only.
///
/// Kyo 1aaca6d#B2: `disk` is the picker row's WHOLE disk (passed in, not
/// re-derived from the mountinfo — the round-trip could hand back the
/// partition name, which fails the plan's /sys/block check).
///
/// Kyo df2315e#B1: a plan may ALREADY carry paths from a previous offline
/// remap (saved after mounting) — those get the stale `/mnt/keel-offline-*`
/// prefix REPLACED with `mnt`, not prepended onto (the old behaviour built
/// a nonexistent nested path and the plan could not run).
///
/// Kyo df2315e#B2: `btrfs` leaves the method list — the ro mount can never
/// satisfy a snapshot stream, and the btrfs PACKAGER needs one. Replaced
/// by the seed rule: squashfs AND tar when `sqfs_ok` (mksquashfs on
/// PATH — the live ISO's mksquashfs crashed on the rootfs capture twice,
/// Kyo 2026-12-23 B3 round 4; tar is the rescue so the source always
/// ends with a successful method), tar alone otherwise. Other methods
/// (borg, tar, …) pass through.
pub(crate) fn remap_profile_paths(
    prof: &profile::Profile,
    mnt: &Path,
    disk: &str,
    sqfs_ok: bool,
) -> profile::Profile {
    let mut out = prof.clone();
    for s in out.sources.iter_mut() {
        match s {
            SourceSpec::Tree {
                path,
                methods,
                ..
            } => {
                if path.is_absolute() {
                    *path = remap_tree_path(path, mnt);
                }
                if let Some(mlist) = methods {
                    let mut kept: Vec<String> = Vec::new();
                    let mut had_btrfs = false;
                    for m in mlist {
                        if m.eq_ignore_ascii_case("btrfs") {
                            had_btrfs = true;
                        } else {
                            kept.push(m.clone());
                        }
                    }
                    let mut changed = had_btrfs;
                    if had_btrfs && kept.is_empty() {
                        // B3 round 4 (Kyo 2026-12-23): seed squashfs AND
                        // tar when mksquashfs is present — the live ISO's
                        // mksquashfs crashed on the rootfs capture
                        // (free(): invalid pointer); tar is the rescue so
                        // the source always ends with a successful method.
                        // RESTORE.sh prefers squashfs.
                        if sqfs_ok {
                            kept.push("squashfs".to_string());
                        }
                        kept.push("tar".to_string());
                    } else if kept.iter().any(|m| m.eq_ignore_ascii_case("squashfs"))
                        && !kept.iter().any(|m| m.eq_ignore_ascii_case("tar"))
                    {
                        // B3 round 4 follow-up: a plan SAVED after an
                        // earlier offline remap carries the single-method
                        // [squashfs] seed — the btrfs-only swap above never
                        // fires for it, so it would re-enter the run with no
                        // fallback. Any squashfs-bearing list without tar
                        // gets the rescue appended (offline world only).
                        kept.push("tar".to_string());
                        changed = true;
                    }
                    if changed {
                        *methods = Some(kept);
                    }
                }
            }
            SourceSpec::Gpt { device, .. } => {
                if device.is_none() {
                    *device = Some(PathBuf::from(disk));
                }
            }
            _ => {}
        }
    }
    out
}

/// Re-root ONE absolute tree path at the offline mount (df2315e#B1):
/// `/` becomes the mount itself; a path already under a stale
/// `/mnt/keel-offline-*` mount gets that prefix REPLACED (saved plans
/// carry the previous remap); an ESP mount (`<old-disk>-esp`) remaps to
/// the NEW mount's sibling ESP point; any other absolute path is
/// relative to `/`.
fn remap_tree_path(path: &Path, mnt: &Path) -> PathBuf {
    if path == Path::new("/") {
        return mnt.to_path_buf();
    }
    let s = path.to_string_lossy().into_owned();
    const PREFIX: &str = "/mnt/keel-offline-";
    if let Some(rest) = s.strip_prefix(PREFIX) {
        // ESP mount remap (field bug 2026-12-23): `<old-disk>-esp` with
        // no separator → the NEW mount's sibling ESP point
        // (`/mnt/keel-offline-<new-disk>-esp`). Kernel disk names never
        // contain '-', so the suffix is unambiguous.
        if let Some(base) = rest.strip_suffix("-esp") {
            if !base.is_empty() && !base.contains('/') {
                return PathBuf::from(format!("{}-esp", mnt.display()));
            }
        }
        // `rest` = `<old-disk-segment>/<in-disk path>` — or the whole old
        // mount point when there is no separator (re-root at `mnt`).
        return match rest.find('/') {
            Some(i) => mnt.join(&rest[i + 1..]),
            None => mnt.to_path_buf(),
        };
    }
    mnt.join(s.strip_prefix('/').unwrap_or(s.as_str()))
}

// ---- rendering -------------------------------------------------------------------

/// The open offline source picker — centered, content-sized box (house
/// pattern: NOT a full-area box). Rows: name · fstype · label · size.
/// Buttons: Mount + remap / Rescan / Cancel (keys keep working in
/// parallel — Kyo's buttons-everywhere directive).
pub(crate) fn render_offline_picker(f: &mut Frame, st: &mut State, area: ratatui::layout::Rect) {
    let Some(p) = st.offline_picker.as_ref() else { return; };
    let w = area.width.saturating_sub(4).clamp(60, 110);

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::styled(
        " LIVE ENVIRONMENT — pick the offline source ",
        Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
    ));
    lines.push(Line::styled(
        format!(" ({})", p.reason),
        Style::default().fg(Color::DarkGray),
    ));
    lines.push(Line::from(Span::raw("")));
    let dim = Style::default().fg(Color::DarkGray);
    let sel_style = Style::default().bg(Color::Blue).fg(Color::White);
    for (i, d) in p.disks.iter().enumerate() {
        let base = if i == p.sel { sel_style } else { Style::default() };
        let size = if d.part.size_bytes > 0 {
            format!(" · {}", human(d.part.size_bytes))
        } else {
            String::new()
        };
        let model = if d.model.is_empty() {
            String::new()
        } else {
            format!(" · {}", d.model)
        };
        // Line 1: the DISK (Kyo 1aaca6d#B2 — rows are disks now).
        lines.push(Line::styled(format!(" {}{}{}", d.disk, size, model), base));
        // Line 2: the partition that will mount (the disk's largest fs).
        let label = if d.part.label.is_empty() {
            String::new()
        } else {
            format!(" \"{}\"", d.part.label)
        };
        let psize = if d.part.size_bytes > 0 {
            format!(" · {}", human(d.part.size_bytes))
        } else {
            String::new()
        };
        lines.push(Line::styled(
            format!(
                "     {} · {}{}{}",
                d.part.dev.display(),
                d.part.fstype,
                label,
                psize
            ),
            if i == p.sel { sel_style } else { dim },
        ));
    }
    lines.push(Line::from(Span::raw("")));
    lines.push(Line::styled(
        " ↑↓ move · the disk's largest filesystem partition mounts READ-ONLY; tree sources remap onto it",
        dim,
    ));

    // Bug 3b1e608-2: buttons (keys in parallel). One flex row: 18 + 14 +
    // 18 + 2×2 gaps = 54 ≤ 60 min width.
    let btns = vec![
        buttons::BtnSpec::new("off:mount", "Mount", None).with_hint(" (enter)"),
        buttons::BtnSpec::new("off:rescan", "Rescan", Some('r')),
        buttons::BtnSpec::new("off:cancel", "Cancel", None).with_hint(" (esc/q)"),
    ];
    let bar_h = 3u16;

    let h = (lines.len() as u16 + bar_h + 2)
        .min(area.height.saturating_sub(2))
        .max(7);
    let parea = ratatui::layout::Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };
    // Modal contract (Kyo 12-22): clicks outside this rect are swallowed
    // while the picker is open — the plan-view buttons behind it (New,
    // Source, …) must not fire through the overlay.
    st.hits.overlay_rects.push(parea);
    let content_h = h.saturating_sub(2 + bar_h) as usize;
    // Rows sit at 3 + i*2 within the content (header, reason, blank).
    let sel_line = 3 + p.sel.saturating_mul(2);
    let start = sel_line
        .saturating_sub(content_h.saturating_sub(2))
        .min(lines.len().saturating_sub(content_h));
    let visible: Vec<Line> = lines
        .iter()
        .skip(start)
        .take(content_h)
        .cloned()
        .collect();

    overlay(
        f,
        parea,
        Block::default()
            .borders(ratatui::widgets::Borders::ALL)
            .title(" offline source ")
            .border_style(Style::default().fg(Color::Yellow)),
        visible,
        true,
        (0, 0),
    );

    // Day-style rows register as OfflineDisk (click-to-select; both lines
    // of a partition hit-test together)…
    for i in 0..p.disks.len() {
        let vis_idx = (3 + i * 2).saturating_sub(start);
        if vis_idx < content_h {
            crate::tui::mouse::register(
                &mut st.hits,
                buttons::RowKind::OfflineDisk,
                i,
                ratatui::layout::Rect {
                    x: parea.x + 1,
                    y: parea.y + 1 + vis_idx as u16,
                    width: w.saturating_sub(2),
                    height: 2,
                },
            );
        }
    }
    // …and the buttons below fire them (click-release inside).
    let pressed = st.hits.pressed.clone();
    let hover = st.hits.hover.clone();
    buttons::draw_button_bar(
        f,
        &mut st.hits,
        ratatui::layout::Rect {
            x: parea.x + 1,
            y: parea.y + parea.height - 1 - bar_h,
            width: w.saturating_sub(2),
            height: bar_h + 1,
        },
        &btns,
        pressed.as_deref(),
        hover.as_deref(),
    );
}

// ---- key layer --------------------------------------------------------------------

/// The offline source picker swallows its own keys — ↑↓ move · Enter
/// mounts + remaps · r rescans · Esc/q closes (house pattern: the overlay
/// owns its key block). Sits above the confirm layer: it only ever opens
/// from the start confirm in a live environment.
pub(crate) fn key_offline(st: &mut State, ev: crossterm::event::KeyEvent) -> bool {
    if st.offline_picker.is_none() {
        return false;
    }
    match ev.code {
        KeyCode::Up => offline_up(st),
        KeyCode::Down => offline_down(st),
        KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => offline_pick_enter(st),
        KeyCode::Char('r') | KeyCode::Char('R') => offline_rescan(st),
        KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('Q') => offline_close(st),
        _ => {}
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::state::State;

    fn tree(path: &str) -> SourceSpec {
        SourceSpec::Tree {
            active: true,
            path: PathBuf::from(path),
            category: "os".into(),
            name: None,
            methods: None,
            excludes: Vec::new(),
            subvolumes: crate::profile::SubvolumeSelection::All,
            per: Vec::new(),
        }
    }

    // Profile/SourceSpec have NO Default impls — construct manually.
    fn prof_with(sources: Vec<SourceSpec>) -> profile::Profile {
        profile::Profile {
            name: "test".into(),
            description: None,
            env_file: None,
            destination: profile::Destination {
                candidates: vec![],
                mount_point: PathBuf::from("/mnt/test-dest"),
                backups_dir: "backups".into(),
                min_free: None,
            },
            sources,
            engines: Default::default(),
            methods: Default::default(),
            retention: Default::default(),
        }
    }

    #[test]
    fn remap_prepends_absolute_tree_paths() {
        let p = prof_with(vec![
            tree("/"),
            tree("/home"),
            tree("/etc"),
            SourceSpec::Creds {
                active: true,
                include: Vec::new(),
                methods: None,
                name: Some("creds".into()),
                category: "creds".into(),
            },
        ]);
        let mnt = Path::new("/mnt/keel-offline-sda2");
        let out = remap_profile_paths(&p, mnt, "sda", false);
        let paths: Vec<String> = out
            .sources
            .iter()
            .filter_map(|s| match s {
                SourceSpec::Tree { path, .. } => Some(path.display().to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(paths, vec!["/mnt/keel-offline-sda2", "/mnt/keel-offline-sda2/home", "/mnt/keel-offline-sda2/etc"]);
    }

    #[test]
    fn remap_leaves_relative_paths_alone() {
        // A relative tree path (not a live-fs absolute) passes through —
        // the remap only rewrites ABSOLUTE paths.
        let p = prof_with(vec![tree("relative/path")]);
        let out = remap_profile_paths(&p, Path::new("/mnt/x"), "sda", false);
        match &out.sources[0] {
            SourceSpec::Tree { path, .. } => assert_eq!(path, Path::new("relative/path")),
            _ => unreachable!(),
        }
    }

    fn tree_methods(path: &str, methods: Vec<String>) -> SourceSpec {
        SourceSpec::Tree {
            active: true,
            path: PathBuf::from(path),
            category: "os".into(),
            name: None,
            methods: Some(methods),
            excludes: Vec::new(),
            subvolumes: crate::profile::SubvolumeSelection::All,
            per: Vec::new(),
        }
    }

    /// Kyo df2315e#B2: offline backups do not need snapshots — a saved plan
    /// pinned `btrfs` (the live host's method) gets the seed-rule replacement
    /// (squashfs + tar when mksquashfs is on PATH, tar alone otherwise);
    /// other methods pass through.
    #[test]
    fn remap_swaps_btrfs_method_for_offline() {
        let p = prof_with(vec![
            tree_methods("/", vec!["btrfs".into()]),
            tree_methods("/home", vec!["btrfs".into(), "borg".into()]),
            tree_methods("/etc", vec!["tar".into()]),
        ]);
        let out =
            remap_profile_paths(&p, Path::new("/mnt/keel-offline-sda"), "sda", false);
        let m: Vec<Vec<String>> = out
            .sources
            .iter()
            .filter_map(|s| match s {
                SourceSpec::Tree { methods, .. } => methods.clone(),
                _ => None,
            })
            .collect();
        assert_eq!(m[0], vec!["tar".to_string()], "[btrfs] -> [tar] (no mksquashfs)");
        assert_eq!(m[1], vec!["borg".to_string()], "[btrfs, borg] -> [borg]");
        assert_eq!(m[2], vec!["tar".to_string()], "tar passes through");
        let out2 =
            remap_profile_paths(&p, Path::new("/mnt/keel-offline-sda"), "sda", true);
        match &out2.sources[0] {
            SourceSpec::Tree { methods, .. } => assert_eq!(
                methods,
                &Some(vec!["squashfs".to_string(), "tar".to_string()]),
                "[btrfs] -> [squashfs, tar] (mksquashfs present; tar = B3-round-4 rescue)"
            ),
            _ => unreachable!(),
        }
    }

    /// B3 round 4 follow-up: a plan SAVED after an earlier offline remap
    /// carries the single-method [squashfs] seed — the btrfs swap never
    /// fires for it, so the tar rescue must still be appended or the run
    /// re-enters with no fallback. Lists already carrying tar, or without
    /// squashfs, stay untouched.
    #[test]
    fn remap_appends_tar_rescue_to_saved_squashfs_lists() {
        let p = prof_with(vec![
            tree_methods("/", vec!["squashfs".into()]),
            tree_methods("/home", vec!["squashfs".into(), "borg".into()]),
            tree_methods("/etc", vec!["tar".into()]),
            tree_methods("/var", vec!["borg".into()]),
        ]);
        let out = remap_profile_paths(&p, Path::new("/mnt/keel-offline-sda"), "sda", true);
        let m: Vec<Vec<String>> = out
            .sources
            .iter()
            .filter_map(|s| match s {
                SourceSpec::Tree { methods, .. } => methods.clone(),
                _ => None,
            })
            .collect();
        assert_eq!(
            m[0],
            vec!["squashfs".to_string(), "tar".to_string()],
            "[squashfs] -> [squashfs, tar] (saved single-method seed)"
        );
        assert_eq!(
            m[1],
            vec!["squashfs".to_string(), "borg".to_string(), "tar".to_string()],
            "rescue appended, the user's methods stay"
        );
        assert_eq!(m[2], vec!["tar".to_string()], "no squashfs -> untouched");
        assert_eq!(m[3], vec!["borg".to_string()], "borg-only -> untouched");
    }

    /// Kyo df2315e#B1: a saved plan carries the PREVIOUS remap — the stale
    /// `/mnt/keel-offline-*` prefix gets REPLACED, not prepended onto (the
    /// old behaviour built a nonexistent nested path).
    #[test]
    fn remap_replaces_stale_offline_prefix() {
        let p = prof_with(vec![
            tree("/mnt/keel-offline-sdb/home"),
            tree("/mnt/keel-offline-sdb"),
            tree("/var"),
        ]);
        let out = remap_profile_paths(&p, Path::new("/mnt/keel-offline-sda"), "sda", false);
        let paths: Vec<String> = out
            .sources
            .iter()
            .filter_map(|s| match s {
                SourceSpec::Tree { path, .. } => Some(path.display().to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(
            paths,
            vec![
                "/mnt/keel-offline-sda/home",
                "/mnt/keel-offline-sda",
                "/mnt/keel-offline-sda/var",
            ]
        );
    }

    #[test]
    fn picker_open_close_roundtrip() {
        // Hermetic: no lsblk/mount here — the state machine only.
        let mut st = State::new(None);
        assert!(st.offline_picker.is_none());
        st.offline_picker = Some(OfflineSourcePicker {
            disks: vec![OfflineSource {
                disk: "sda".into(),
                model: String::new(),
                part: MountCandidate {
                    dev: "/dev/sda2".into(),
                    name: "sda2".into(),
                    fstype: "ext4".into(),
                    label: "root".into(),
                    size_bytes: 1000,
                },
            }],
            sel: 0,
            reason: "test".into(),
        });
        offline_down(&mut st);
        assert_eq!(st.offline_picker.as_ref().unwrap().sel, 0); // clamped: one disk
        // The guarded mouse vocabulary: inert when closed, closes when open.
        crate::tui::mouse::fire_command(&mut st, "off:cancel");
        assert!(st.offline_picker.is_none(), "off:cancel closes the picker");
        crate::tui::mouse::fire_command(&mut st, "off:mount");
        assert!(st.offline_picker.is_none(), "off:mount inert when closed");
    }

    /// Kyo 1aaca6d#B2 fixture: lsblk -P rows covering the edge cases —
    /// a disk with EFI+root partitions (the LARGEST wins), a crypto-only
    /// disk (no row), an nvme disk with one mounted partition (skipped)
    /// and one unmounted (the target), plus loop/zram noise.
    const FIXTURE: &str = concat!(
        "NAME=\"sda\" PATH=\"/dev/sda\" FSTYPE=\"\" LABEL=\"\" SIZE=\"960197124096\" MOUNTPOINT=\"\" TYPE=\"disk\" MODEL=\"Samsung SSD 970 EVO Plus\"\n",
        "NAME=\"sda1\" PATH=\"/dev/sda1\" FSTYPE=\"vfat\" LABEL=\"EFI\" SIZE=\"536870912\" MOUNTPOINT=\"\" TYPE=\"part\" MODEL=\"\"\n",
        "NAME=\"sda2\" PATH=\"/dev/sda2\" FSTYPE=\"ext4\" LABEL=\"root\" SIZE=\"955000000000\" MOUNTPOINT=\"\" TYPE=\"part\" MODEL=\"\"\n",
        "NAME=\"sdb\" PATH=\"/dev/sdb\" FSTYPE=\"\" LABEL=\"\" SIZE=\"500107862016\" MOUNTPOINT=\"\" TYPE=\"disk\" MODEL=\"Kingston SUV500\"\n",
        "NAME=\"sdb1\" PATH=\"/dev/sdb1\" FSTYPE=\"crypto_LUKS\" LABEL=\"\" SIZE=\"500107862016\" MOUNTPOINT=\"\" TYPE=\"part\" MODEL=\"\"\n",
        "NAME=\"nvme0n1\" PATH=\"/dev/nvme0n1\" FSTYPE=\"\" LABEL=\"\" SIZE=\"1000204886016\" MOUNTPOINT=\"\" TYPE=\"disk\" MODEL=\"WD Blue\"\n",
        "NAME=\"nvme0n1p1\" PATH=\"/dev/nvme0n1p1\" FSTYPE=\"vfat\" LABEL=\"\" SIZE=\"1073741824\" MOUNTPOINT=\"/boot\" TYPE=\"part\" MODEL=\"\"\n",
        "NAME=\"nvme0n1p2\" PATH=\"/dev/nvme0n1p2\" FSTYPE=\"btrfs\" LABEL=\"fedora\" SIZE=\"999000000000\" MOUNTPOINT=\"\" TYPE=\"part\" MODEL=\"\"\n",
        "NAME=\"loop0\" PATH=\"/dev/loop0\" FSTYPE=\"squashfs\" LABEL=\"\" SIZE=\"1073741824\" MOUNTPOINT=\"/snap/x\" TYPE=\"loop\" MODEL=\"\"\n",
        "NAME=\"zram0\" PATH=\"/dev/zram0\" FSTYPE=\"swap\" LABEL=\"\" SIZE=\"8589934592\" MOUNTPOINT=\"\" TYPE=\"disk\" MODEL=\"\"\n",
    );

    #[test]
    fn parse_offline_sources_lists_disks_not_partitions() {
        let v = parse_offline_sources(FIXTURE);
        assert_eq!(v.len(), 2, "sda + nvme0n1 qualify; sdb (crypto-only) and zram0 (no fs part) do not");
        assert_eq!(v[0].disk, "sda");
        assert_eq!(v[0].model, "Samsung SSD 970 EVO Plus");
        assert_eq!(v[0].part.name, "sda2", "the LARGEST fs partition wins (root over EFI)");
        assert_eq!(v[0].part.fstype, "ext4");
        assert_eq!(v[1].disk, "nvme0n1");
        assert_eq!(v[1].part.name, "nvme0n1p2", "the mounted /boot partition is skipped");
        assert_eq!(v[1].part.fstype, "btrfs");
    }

    #[test]
    fn parse_offline_sources_empty_input() {
        assert!(parse_offline_sources("").is_empty());
    }

    /// B1 manifest identity: the offline plan's tree sources carry MOUNT
    /// paths (the capture reads them), but the manifest identity must be
    /// the LIVE path — RESTORE.sh keys on `source == "/"` and failed with
    /// "no restorable OS capture" when the manifest said
    /// `/mnt/keel-offline-nvme0n1` (Kyo 2026-12-22).
    #[test]
    fn offline_manifest_identity_maps_mount_paths_to_live() {
        let mp = PathBuf::from("/mnt/keel-offline-nvme0n1");
        let item = |idx: usize, rel: Option<&str>| crate::plan::PlanItem {
            idx,
            name: format!("n{idx}"),
            source: rel.map(|r| mp.join(r).to_string_lossy().into_owned()).unwrap_or_default(),
            tree: rel.map(|r| mp.join(r)),
            excludes: Vec::new(),
            spec: tree(rel.unwrap_or("")),
            category: "os".into(),
            methods: Vec::new(),
            manifest_source: None,
            manifest_subvol: None,
        };
        let mut plan = crate::plan::Plan {
            profile_path: PathBuf::from("/x"),
            profile_name: "t".into(),
            destination: "d".into(),
            day_dir: PathBuf::from("/y"),
            items: vec![item(0, Some("")), item(1, Some("@home")), item(2, Some("@var/lib/portables"))],
            skipped: Vec::new(),
        };
        // No fstab inside the test mount → heuristic mapping (@name → /name).
        apply_offline_manifest_identity(&mut plan, &mp, Some("@"), true, None);
        assert_eq!(plan.items[0].manifest_source.as_deref(), Some("/"), "the mount root IS /");
        assert_eq!(plan.items[0].manifest_subvol.as_deref(), Some("@"), "root subvol from findmnt");
        assert_eq!(plan.items[1].manifest_source.as_deref(), Some("/home"));
        assert_eq!(plan.items[2].manifest_source.as_deref(), Some("/var/lib/portables"));
        // Fallback mode (mount = default subvol): nested paths extend the
        // root's live path the same way.
        let mut plan2 = crate::plan::Plan {
            items: vec![item(0, Some("")), item(1, Some("var/lib/portables"))],
            ..plan.clone()
        };
        apply_offline_manifest_identity(&mut plan2, &mp, Some("@"), false, None);
        assert_eq!(plan2.items[0].manifest_source.as_deref(), Some("/"));
        assert_eq!(plan2.items[0].manifest_subvol.as_deref(), Some("@"));
        assert_eq!(plan2.items[1].manifest_source.as_deref(), Some("/var/lib/portables"));
    }

    /// Field bug 2026-12-23 (the boot bug): the ESP source's manifest
    /// identity is the SOURCE system's live path (/boot, /boot/efi) — the
    /// restore side keys boot placement on `source:` under /boot, and a
    /// mount path (`/mnt/keel-offline-…-esp`) would place nowhere.
    #[test]
    fn offline_manifest_identity_stamps_the_esp_live_path() {
        let mp = PathBuf::from("/mnt/keel-offline-nvme0n1");
        let esp_mnt = PathBuf::from("/mnt/keel-offline-nvme0n1-esp");
        let esp = OfflineEsp {
            dev: PathBuf::from("/dev/nvme0n1p1"),
            mnt: esp_mnt.clone(),
            live: Some("/boot".into()),
        };
        let item = |idx: usize, tree_path: PathBuf| crate::plan::PlanItem {
            idx,
            name: format!("n{idx}"),
            source: tree_path.to_string_lossy().into_owned(),
            tree: Some(tree_path),
            excludes: Vec::new(),
            spec: tree("x"),
            category: "os".into(),
            methods: Vec::new(),
            manifest_source: None,
            manifest_subvol: None,
        };
        let mut plan = crate::plan::Plan {
            profile_path: PathBuf::from("/x"),
            profile_name: "t".into(),
            destination: "d".into(),
            day_dir: PathBuf::from("/y"),
            items: vec![item(0, mp.clone()), item(1, esp_mnt.clone())],
            skipped: Vec::new(),
        };
        apply_offline_manifest_identity(&mut plan, &mp, Some("@"), true, Some(&esp));
        assert_eq!(plan.items[0].manifest_source.as_deref(), Some("/"));
        assert_eq!(
            plan.items[1].manifest_source.as_deref(),
            Some("/boot"),
            "the ESP carries its LIVE path, not the mount"
        );
        // Unresolved live path → the item keeps NO stamp (the picker
        // warned; the mount path stays the identity, loudly).
        let esp_unresolved = OfflineEsp {
            live: None,
            ..esp.clone()
        };
        let mut plan2 = plan.clone();
        plan2.items[1].manifest_source = None;
        apply_offline_manifest_identity(&mut plan2, &mp, Some("@"), true, Some(&esp_unresolved));
        assert_eq!(plan2.items[1].manifest_source, None);
    }

    /// The ESP partition from lsblk PARTTYPE output (case-insensitive;
    /// the first C12A7328 match wins; other partitions never match).
    #[test]
    fn parse_esp_partition_finds_the_gpt_esp() {
        let out = "nvme0n1p1 c12a7328-f81f-11d2-ba4b-00a0c93ec93b\n\
                   nvme0n1p2 0fc63daf-8483-4772-8e79-3d5d6e8477de\n";
        assert_eq!(parse_esp_partition(out).as_deref(), Some("nvme0n1p1"));
        // Uppercase GUIDs (sfdisk-style output) match too.
        let upper = "sda1 C12A7328-F81F-11D2-BA4B-00A0C93EC93B\nsda2 0FC63DAF-8483-4772-8E79-3D5D6E8477DE";
        assert_eq!(parse_esp_partition(upper).as_deref(), Some("sda1"));
        // No ESP → None (legacy/BIOS disks are normal).
        assert_eq!(parse_esp_partition("sda1 0fc63daf-8483-4772-8e79-3d5d6e8477de\n"), None);
        assert_eq!(parse_esp_partition(""), None);
        // Garbage lines never panic.
        assert_eq!(parse_esp_partition("weird line\n\n   "), None);
    }

    /// The ESP live path from the source system's fstab: UUID= (the vfat
    /// volume ID, case-insensitive), LABEL=, or the bare /dev/ partition —
    /// comments and swap-style entries skipped; the FIRST match wins.
    #[test]
    fn esp_live_path_matches_uuid_label_and_dev() {
        let fstab = "# comment\n\
                     UUID=deadbeef-0000-0000-0000-000000000000 / ext4 0 0\n\
                     swap / swap swap - - -\n\
                     UUID=710D-7353 /boot vfat defaults 0 2\n\
                     LABEL=ESP2 /boot/efi vfat defaults 0 2";
        assert_eq!(
            esp_live_path_from_fstab(fstab, Some("710d-7353"), None, "nvme0n1p1").as_deref(),
            Some("/boot"),
            "UUID match is case-insensitive (vfat volume IDs)"
        );
        assert_eq!(
            esp_live_path_from_fstab(fstab, None, Some("ESP2"), "sda1").as_deref(),
            Some("/boot/efi")
        );
        assert_eq!(
            esp_live_path_from_fstab("/dev/nvme0n1p1 /boot vfat 0 2\n", None, None, "nvme0n1p1")
                .as_deref(),
            Some("/boot")
        );
        assert_eq!(esp_live_path_from_fstab(fstab, Some("nope"), None, "x"), None);
        // A swap entry never counts as a live path.
        assert_eq!(
            esp_live_path_from_fstab("UUID=aaa [swap] swap - - -\n", Some("aaa"), None, "sda3"),
            None
        );
    }

    /// Field 2026-12-23: the ESP identity read `root_mp/etc/fstab` naively —
    /// in the top-level (subvolid=5) view the fstab lives under the default
    /// subvolume (`@/etc/fstab`), so the resolution always missed and the
    /// manifest carried `source: /` for the ESP. Both views must be covered.
    #[test]
    fn fstab_candidates_cover_top_level_and_plain_views() {
        let mp = std::path::Path::new("/mnt/keel-offline-nvme0n1");
        // Top-level view: mount root + default subvolume.
        let c = fstab_candidate_paths(mp, Some("@"));
        assert_eq!(c[0], mp.join("etc/fstab"));
        assert_eq!(c[1], mp.join("@").join("etc/fstab"));
        // Plain view / non-btrfs: the mount IS the root.
        let c = fstab_candidate_paths(mp, None);
        assert_eq!(c, vec![mp.join("etc/fstab")]);
        // Degenerate subvol names never produce a doubled path.
        assert_eq!(fstab_candidate_paths(mp, Some("")), vec![mp.join("etc/fstab")]);
        assert_eq!(fstab_candidate_paths(mp, Some("/")), vec![mp.join("etc/fstab")]);
    }

    /// Kyo df2315e#B1 family: a saved ESP source remaps to the NEW disk's
    /// sibling ESP point (not the root mount, not a nested path).
    #[test]
    fn remap_tree_path_handles_the_esp_suffix() {
        let new_mnt = Path::new("/mnt/keel-offline-sda");
        assert_eq!(
            remap_tree_path(Path::new("/mnt/keel-offline-nvme0n1-esp"), new_mnt),
            PathBuf::from("/mnt/keel-offline-sda-esp")
        );
        // The plain old mount point still re-roots at the new mount.
        assert_eq!(
            remap_tree_path(Path::new("/mnt/keel-offline-nvme0n1"), new_mnt),
            PathBuf::from("/mnt/keel-offline-sda")
        );
        // In-disk paths still re-root under the new mount.
        assert_eq!(
            remap_tree_path(Path::new("/mnt/keel-offline-nvme0n1/@home"), new_mnt),
            PathBuf::from("/mnt/keel-offline-sda/@home")
        );
    }

    /// Kyo 2026-12-22 field round (the phantom-path bug): the offline
    /// re-seed must root the os source at `<mount>/<default subvol>` when
    /// the two-step mount verified the btrfs TOP LEVEL. With a real
    /// top-level view the subvol directory exists (created here) — the
    /// generated YAML must parse and its tree path must exist, or the plan
    /// build fails on a phantom path.
    #[test]
    fn offline_reseed_yaml_roots_at_subvol_dir() {
        let dir = std::env::temp_dir().join(format!("keel-reseed-probe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("@/etc")).unwrap();
        let seed = suggest::OfflineSeed {
            mount: dir.clone(),
            gpt_disk: "nvme0n1".into(),
            root_subvol: Some("@".into()),
            top_level: true,
            esp_mount: None,
            esp_live: None,
        };
        let s = suggest::generate_with(None, Some(&seed)).expect("seed");
        let p: profile::Profile = serde_yaml::from_str(&s.yaml).expect("parse");
        let tree = p
            .sources
            .iter()
            .find_map(|sp| match sp {
                SourceSpec::Tree { path, .. } => Some(path.clone()),
                _ => None,
            })
            .expect("a tree source");
        assert_eq!(tree, dir.join("@"), "the os source roots at <mount>/<subvol>");
        assert!(tree.exists(), "the subvol dir exists under a real top-level view");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
