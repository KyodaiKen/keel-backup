//! twin: restore/gen/script.rs (`bash_wipe_layout` + `bash_filesystems`) — see
//! restore/TWIN.md (pairs row "a–c provisioning").
//!
//! Bare-metal stages (a)+(b)+(c) — disk provisioning: wipe, GPT layout via
//! sfdisk (original partition GUIDs), per-partition mkfs with the captured
//! labels + UUID stamps, then the btrfs subvolume layout (create every
//! captured subvol on a subvolid=5 mount + set-default `@`). The native
//! twin of RESTORE.sh's wipe/layout + filesystems + subvol blocks
//! ([`crate::restore::gen::script`]'s `bash_wipe_layout` + `bash_filesystems`
//! + the `IntoRootPackaged` subvol placement) — same commands, same order,
//! same WARN-on-stamp-failure posture. Kyo's locked design (2026-12-18):
//! native Rust is the primary restore path; "all enabled" must equal
//! RESTORE.sh's behavior.
//!
//! Flow (mirrors the bash script exactly):
//!   size gate → [confirm: type the disk name] → `wipefs -a` → sfdisk layout
//!   (captured disk path substituted; the dump usually carries none, so the
//!   substitution is a no-op-safe passthrough) → `partprobe` (best-effort)
//!   + 2 s settle → per-partition mkfs + UUID/label stamps.
//!
//! UUID/label resolution (same as bash): the capture's own partition-uuid
//! field wins; else the manifest's `fs:` identity matched to the partition
//! via the member device path; the label from the identity, else the role
//! defaults (efi → EFI-SYSTEM, boot → boot, root → root). Stamp failures
//! are WARN-and-continue (an unstamped UUID breaks the restored fstab —
//! loud, but not fatal, same as RESTORE.sh); mkfs failures are fatal.
//!
//! Device names: bash hardcodes `${DISK}p<N>` (nvme-style — Kyo's disks
//! all are). The native twin tries `<disk>p<N>` first, then `<disk><N>`
//! (sda-style) — identical on nvme, strictly better on sda.
//!
//! Stages (e) ESP + chroot post, (f) NVRAM replay and (g) the TUI disk
//! picker land on top of this module.

use std::collections::BTreeMap;
use std::fs;
use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};

use crate::restore::helpers::part_num_from_device;
use crate::restore::model::{capture_rel_of, find_kind, find_method, MManifest, MSource, PartitionInfo};

/// One partition's filesystem creation plan (resolved UUID/label included).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MkfsSpec {
    pub(crate) num: u32,
    /// Manifest fstype; the capture's empty fstype means swap (bash rule).
    pub(crate) fstype: String,
    /// May be empty (vfat labels get truncated to 11 chars at build time).
    pub(crate) label: String,
    /// May be empty (nothing to stamp).
    pub(crate) uuid: String,
}

/// What to run for one partition: the mkfs command (must succeed) plus an
/// optional UUID-stamp command (best-effort, WARN on failure) and an
/// optional pre-warning emitted before the mkfs (bad vfat serial etc.).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum MkfsPlan {
    Run {
        mkfs: Vec<String>,
        stamp: Option<Vec<String>>,
        pre_warn: Option<String>,
    },
    /// Unknown fstype — RESTORE.sh prints "skipping …" and moves on.
    Skip,
}

/// One btrfs subvolume to (re)create on the target (stage c).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SubvolSpec {
    /// Target partition number (the sfdisk layout recreates the captured
    /// numbering, so the member device's number IS the target's).
    pub(crate) part: u32,
    /// Subvolume name relative to the FS top (`@`, `@home`, …).
    pub(crate) name: String,
}

/// Everything needed to provision the target disk from one backup day.
#[derive(Debug)]
pub(crate) struct ProvisionSpec {
    /// sfdisk dump text (captured disk paths may appear in it).
    pub(crate) layout: String,
    /// gpt.info.yaml sidecar.
    pub(crate) info: PartitionInfo,
    /// One entry per captured partition, in capture order.
    pub(crate) mkfs: Vec<MkfsSpec>,
    /// Btrfs subvolumes to recreate after mkfs (stage c), capture order,
    /// deduplicated. Empty = no btrfs subvol layout to build.
    pub(crate) subvols: Vec<SubvolSpec>,
}

/// Load the provisioning spec from a day dir. Three tiers, same as the
/// script generator: (1) keel/3 capture dir (`gpt.txt` + `gpt.info.yaml`),
/// (2) keel/2 legacy (the artifact itself was the layout file), (3) pruned
/// capture dir — NOT supported natively yet (the generator unpacks the
/// packaged artifact; native fails cleanly instead). `Ok(None)` = no gpt
/// capture found at all.
pub(crate) fn load(day_dir: &Path) -> Result<Option<ProvisionSpec>> {
    let mtext = std::fs::read_to_string(day_dir.join("manifest.yaml"))
        .with_context(|| format!("reading {}", day_dir.join("manifest.yaml").display()))?;
    let m: MManifest =
        serde_yaml::from_str(&mtext).context("parsing manifest.yaml (not a keel day dir?)")?;

    let gpt_entry: &MSource = match find_kind(&m.entries, "gpt") {
        Some(s) => s,
        None => match find_method(&m.entries, "gpt") {
            Some((s, _)) => s,
            None => return Ok(None),
        },
    };

    // Tier 1: keel/3 capture dir — the plain files, no unpacking.
    let mut layout: Option<String> = None;
    let mut info: Option<PartitionInfo> = None;
    if let Some(cap) = capture_rel_of(gpt_entry) {
        let lp = day_dir.join(&cap).join("gpt.txt");
        let ip = day_dir.join(&cap).join("gpt.info.yaml");
        if lp.exists() && ip.exists() {
            layout = Some(read_layout(&lp)?);
            info = read_info(&ip)?;
        }
    }
    // Tier 2: keel/2 legacy — the artifact itself was the layout file.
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
            if lp.exists() && ip.exists() {
                layout = Some(read_layout(&lp)?);
                info = read_info(&ip)?;
            }
        }
    }
    let (Some(layout), Some(info)) = (layout, info) else {
        return Ok(None);
    };
    let mkfs = mkfs_specs(&info, &m.entries);
    let subvols = subvol_specs(&m.entries);
    Ok(Some(ProvisionSpec { layout, info, mkfs, subvols }))
}

/// Stage (c) input: every tree source that lives in a named btrfs
/// subvolume, in capture order, deduplicated by (partition, name). The
/// partition comes from the fs identity's member device — `part_num_from_device`
/// handles every naming scheme (nvme0n1p2 / sda2 / loop0p1).
pub(crate) fn subvol_specs(entries: &[MSource]) -> Vec<SubvolSpec> {
    let mut out: Vec<SubvolSpec> = Vec::new();
    for src in entries {
        let (Some(sv), Some(fs)) = (&src.subvol, &src.fs) else { continue };
        if fs.fstype != "btrfs" {
            continue;
        }
        let part = fs
            .members
            .iter()
            .filter_map(|mem| part_num_from_device(&mem.device))
            .next();
        if let Some(part) = part {
            if !out.iter().any(|x| x.part == part && x.name == *sv) {
                out.push(SubvolSpec { part, name: sv.clone() });
            }
        }
    }
    out
}

/// Parse `btrfs subvolume list` output ("ID <oid> gen <g> top level <tl>
/// path <name>") into name → oid. Field-verified on lab-pc 2026-12-19: the
/// root `@` subvol IS listed by it (so set-default can resolve it).
pub(crate) fn parse_subvol_oids(list_out: &str) -> BTreeMap<String, u64> {
    let mut map = BTreeMap::new();
    for line in list_out.lines() {
        let Some(rest) = line.strip_prefix("ID ") else { continue };
        let Some((oid_part, name)) = rest.split_once(" path ") else { continue };
        if let (Some(oid), Some(name)) =
            (oid_part.split_whitespace().next().and_then(|s| s.parse::<u64>().ok()), name.split(' ').next())
        {
            map.insert(name.to_string(), oid);
        }
    }
    map
}

fn read_layout(lp: &Path) -> Result<String> {
    std::fs::read_to_string(lp).with_context(|| format!("reading GPT layout {}", lp.display()))
}

fn read_info(ip: &Path) -> Result<Option<PartitionInfo>> {
    let text = std::fs::read_to_string(ip)
        .with_context(|| format!("reading partition info {}", ip.display()))?;
    serde_yaml::from_str(&text)
        .with_context(|| format!("parsing {}", ip.display()))
        .map(Some)
}

/// Swap test for a NORMALIZED mkfs fstype. `mkfs_specs` turns the
/// capture's empty-fstype-means-swap convention into the literal
/// "swap", so downstream consumers (mount skips, uuid probes) must
/// test for BOTH shapes — the old `fstype.is_empty()` checks were dead
/// code and fed the swap partition to mount(8) (Kyo field report
/// 2026-12-23: "unknown file system type 'swap'").
pub(crate) fn is_swap(fstype: &str) -> bool {
    fstype.is_empty() || fstype.eq_ignore_ascii_case("swap")
}

/// twin: gen/script.rs `bash_filesystems` — same argv per fstype; UUID order
/// differs (manifest-first here, capture-first bash — TWIN.md lag L2).
///
/// UUID/label resolution per partition — the manifest `fs:` identity wins
/// (via the member device's partition number), else the gpt.info capture
/// uuid field; label from the identity, else role defaults; empty capture
/// fstype means swap ONLY with the swap role (increment 1, field bug
/// 2026-12-23).
///
/// WHY the manifest first (it used to mirror `bash_filesystems`, capture
/// field first): a day carries TWO UUID kinds. The gpt.info `uuid` field
/// is the GPT PARTITION GUID (sysfs `uuid` — sfdisk/NVRAM territory; the
/// partition-table replay preserves it), while the manifest `fs:` uuid is
/// the FILESYSTEM UUID (blkid at capture) — the one /etc/fstab references
/// and the one mkfs must stamp. On kernels without the sysfs `uuid` file
/// (FELINE's 7.3.10 exposes none) the capture field is empty anyway and
/// the manifest was already winning; on kernels that DO expose it the old
/// order stamped the partition GUID over the fs UUID and broke fstab
/// UUID= matching (vfat: the GUID is never a valid XXXX-XXXX serial →
/// pre-warning → random serial → /boot fails to mount on first boot).
pub(crate) fn mkfs_specs(info: &PartitionInfo, entries: &[MSource]) -> Vec<MkfsSpec> {
    let mut part_uuid: BTreeMap<u32, String> = BTreeMap::new();
    let mut part_label: BTreeMap<u32, String> = BTreeMap::new();
    for src in entries {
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
    info.partitions
        .iter()
        .map(|p| {
            // Field bug 2026-12-23 (lab-pc): the old empty→"swap" default
            // mkswap'd an ESP the capture recorded as fstype '' (unmounted
            // at capture time). Only the swap ROLE may become swap; an
            // unknown fstype stays empty → MkfsPlan::Skip (loud, not fatal).
            let fstype = if p.fstype.is_empty() {
                if p.role == "swap" { "swap".to_string() } else { String::new() }
            } else {
                p.fstype.clone()
            };
            let uuid = part_uuid
                .get(&p.num)
                .map(String::as_str)
                .filter(|u| !u.is_empty())
                .or_else(|| p.uuid.as_deref().filter(|u| !u.is_empty()))
                .unwrap_or("");
            let label = part_label.get(&p.num).map(String::as_str).unwrap_or_else(|| {
                match p.role.as_str() {
                    "efi" => "EFI-SYSTEM",
                    "boot" => "boot",
                    "root" => "root",
                    _ => "",
                }
            });
            MkfsSpec { num: p.num, fstype, label: label.to_string(), uuid: uuid.to_string() }
        })
        .collect()
}

/// twin: gen/script.rs `bash_wipe_layout`'s `/dev/KEELTARGET` sed dance
/// (TWIN.md, pairs row "a–c provisioning").
///
/// The layout text with the captured disk path swapped for the target's —
/// the native twin of the generator's `/dev/KEELTARGET` sed dance. sfdisk
/// dumps usually carry no device paths at all, so this is a no-op-safe
/// passthrough in the common case.
pub(crate) fn render_layout(layout: &str, captured_disk: &str, target_disk: &str) -> String {
    layout.replace(captured_disk, target_disk)
}

/// Size gate: the target must fit the captured layout (a smaller disk
/// bricks the copy — RESTORE.sh dies with the same message).
pub(crate) fn fits(target_bytes: u64, src_bytes: Option<u64>) -> bool {
    match src_bytes {
        Some(s) => target_bytes >= s,
        None => true,
    }
}

/// The exact argv per fstype (bash `mkfs_one`), with the UUID/label stamps.
/// vfat: no `-q`/`-L` in dosfstools — the label goes in via `-n` (≤11
/// chars), the captured "XXXX-XXXX" FAT serial becomes the volume ID via
/// `-i` (8 hex digits, dash stripped, uppercased); a malformed serial is a
/// pre-warning, not a failure.
pub(crate) fn mkfs_plan(spec: &MkfsSpec, dev: &str) -> MkfsPlan {
    let mut pre_warn: Option<String> = None;
    // Deferred init: every non-Skip arm assigns before the final read.
    let mut a: Vec<String>;
    let mut stamp: Option<Vec<String>> = None;
    match spec.fstype.as_str() {
        "btrfs" => {
            a = vec!["mkfs.btrfs".into(), "-f".into(), "-q".into()];
            if !spec.label.is_empty() {
                a.extend(["-L".into(), spec.label.clone()]);
            }
            a.push(dev.into());
            if !spec.uuid.is_empty() {
                // btrfstune -U PROMPTS without -f — the bash script learned
                // that in the field (blocks mid-restore on a TTY).
                stamp = Some(vec!["btrfstune".into(), "-f".into(), "-U".into(), spec.uuid.clone(), dev.into()]);
            }
        }
        "ext4" => {
            a = vec!["mkfs.ext4".into(), "-F".into(), "-q".into()];
            if !spec.label.is_empty() {
                a.extend(["-L".into(), spec.label.clone()]);
            }
            a.push(dev.into());
            if !spec.uuid.is_empty() {
                stamp = Some(vec!["tune2fs".into(), "-U".into(), spec.uuid.clone(), dev.into()]);
            }
        }
        "xfs" => {
            a = vec!["mkfs.xfs".into(), "-f".into(), "-q".into()];
            if !spec.label.is_empty() {
                a.extend(["-L".into(), spec.label.clone()]);
            }
            a.push(dev.into());
            if !spec.uuid.is_empty() {
                stamp = Some(vec!["xfs_admin".into(), "-U".into(), spec.uuid.clone(), dev.into()]);
            }
        }
        "vfat" => {
            a = vec!["mkfs.vfat".into()];
            if !spec.label.is_empty() {
                let truncated: String = spec.label.chars().take(11).collect();
                a.extend(["-n".into(), truncated]);
            }
            match spec.uuid.as_str() {
                "" => {}
                u if is_fat_serial(u) => {
                    let serial: String = u.chars().filter(|c| *c != '-').collect();
                    a.extend(["-i".into(), serial.to_uppercase()]);
                }
                u => {
                    pre_warn = Some(format!(
                        "vfat UUID '{u}' is not XXXX-XXXX — cannot stamp the volume ID; fstab UUID= may not match"
                    ));
                }
            }
            a.push(dev.into());
        }
        "swap" => {
            a = vec!["mkswap".into()];
            if !spec.uuid.is_empty() {
                a.extend(["-U".into(), spec.uuid.clone()]);
            }
            a.push(dev.into());
        }
        _ => return MkfsPlan::Skip,
    }
    MkfsPlan::Run { mkfs: a, stamp, pre_warn }
}

/// "XXXX-XXXX" FAT serial check (bash's `[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}`
/// case pattern).
fn is_fat_serial(u: &str) -> bool {
    let mut it = u.split('-');
    let (Some(a), Some(b), None) = (it.next(), it.next(), it.next()) else {
        return false;
    };
    let hex4 = |s: &str| s.len() == 4 && s.chars().all(|c| c.is_ascii_hexdigit());
    hex4(a) && hex4(b)
}

/// The partition device node for partition `num` on `disk`: nvme-style
/// `<disk>p<N>` first, then sda-style `<disk><N>`. After sfdisk + partprobe
/// + the settle sleep both candidates are real nodes when they exist.
pub(crate) fn resolve_part_disk(disk: &Path, num: u32) -> Result<PathBuf> {
    // Kernel naming: loop + nvme/mmc disks get the `pN` suffix APPENDED to
    // the disk name (/dev/loop0p1, /dev/nvme0n1p1); plain SCSI/SATA/USB
    // disks get a bare N (/dev/sda1). String-concat both — NEVER
    // `disk.join("pN")`, which makes /dev/loop0/p1 (a subpath that never
    // exists). Field bug, lab-pc E.0.4 (2026-12-18): the loop rehearsal
    // failed here with "partition p1 not found" although loop0p1 existed.
    let p = PathBuf::from(format!("{}p{}", disk.display(), num));
    if p.exists() {
        return Ok(p);
    }
    let plain = PathBuf::from(format!("{}{}", disk.display(), num));
    if plain.exists() {
        return Ok(plain);
    }
    bail!(
        "partition p{num} not found on {} after layout (tried {} and {}) — did sfdisk succeed?",
        disk.display(),
        p.display(),
        plain.display()
    );
}

/// Run one command, failing the run on non-zero exit (the bash script's
/// `set -e` + `step` semantics).
/// wipefs argv for the (a) wipe stage. The disk argument is MANDATORY —
/// `wipefs -a` without a device is a usage error. Field bug, lab-pc E.0.4
/// (2026-12-18): the hermetic loop rehearsal caught it before any real disk
/// was touched; a silent no-op would have let sfdisk run on a dirty disk.
fn wipe_argv(disk: &str) -> Vec<String> {
    vec!["wipefs".into(), "-a".into(), disk.into()]
}

pub(crate) fn run_must(argv: &[&str], what: &str) -> Result<()> {
    // Kyo 2026-12-23: every command that runs gets a log line.
    crate::runlog::cmd(argv);
    let (cmd, args) = argv.split_first().context("empty command")?;
    let st = Command::new(cmd).args(args).status().with_context(|| format!("spawning {what}"))?;
    if !st.success() {
        bail!("{what} failed (exit {})", st.code().map(|c| c.to_string()).unwrap_or_else(|| "?".into()));
    }
    Ok(())
}

/// Stages (a)+(b) against `disk`. The caller owns the root check + the
/// confirmation (`--yes` skips it — RESTORE.sh's YES=1 semantics); this
/// function re-checks root and the disk itself (never trust the caller on
/// a destructive operation). Prints the partition plan BEFORE the confirm.
pub(crate) fn run_provision(day_dir: &Path, disk: &Path, yes: bool) -> Result<()> {
    let spec = load(day_dir)?.context(
        "this day carries no gpt capture — cannot provision (re-run the backup with a gpt source)",
    )?;

    if !crate::mounts::is_root() {
        bail!("bare-metal provisioning needs root — re-run with sudo");
    }
    // Block-device check: `test -b` (coreutils — keel shells out for
    // everything already; no FFI needed).
    let tb = Command::new("test").args(["-b"]).arg(disk).status().context("spawning test -b")?;
    if !tb.success() {
        bail!("{} is not a block device — point --disk at a whole disk (e.g. /dev/nvme0n1)", disk.display());
    }

    // Size gate (bash: blockdev --getsize64, die when smaller).
    if let Some(src) = spec.info.size_bytes {
        let out = Command::new("blockdev")
            .args(["--getsize64"])
            .arg(disk)
            .output()
            .context("spawning blockdev --getsize64")?;
        let tgt: u64 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap_or(0);
        if !fits(tgt, Some(src)) {
            bail!(
                "target disk is smaller than the captured source (need {} bytes, have {tgt}) — the layout will not fit",
                crate::engine::human(src)
            );
        }
    }

    // Plan + the big red confirmation (type the disk name — RESTORE.sh's
    // posture; --yes skips).
    let name = disk
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| disk.display().to_string());
    println!();
    println!("===============================================================");
    println!("  [!]  THIS WILL DESTROY EVERYTHING ON  {disk:?}  [!]");
    println!("  The captured layout came from {} ({}).", spec.info.disk,
        spec.info.size_bytes.map(crate::engine::human).unwrap_or_else(|| "?".into()));
    println!("===============================================================");
    for s in &spec.mkfs {
        println!(
            "  p{}: {}  label={:?}  uuid={}",
            s.num,
            s.fstype,
            s.label,
            if s.uuid.is_empty() { "(none)".to_string() } else { s.uuid.clone() }
        );
    }
    println!();
    if !yes {
        if !std::io::stdin().is_terminal() {
            bail!("--disk needs a terminal to confirm — re-interactive, or pass --yes");
        }
        use std::io::Write as _;
        print!("Type the target disk name ({name}) to continue — anything else aborts: ");
        std::io::stdout().flush().ok();
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        if line.trim() != name {
            bail!("confirmation did not match {name} — aborted");
        }
    }

    // --- (a) WIPE + LAYOUT (original GPT partition GUIDs) ------------------
    println!("wiping {disk:?} and recreating the captured GPT layout");
    let argv = wipe_argv(&disk.display().to_string());
    let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
    run_must(&argv, "wipefs")?;
    let captured = format!("/dev/{}", spec.info.disk.strip_prefix("/dev/").unwrap_or(&spec.info.disk));
    let layout_text = render_layout(&spec.layout, &captured, &disk.display().to_string());
    let tmp = std::env::temp_dir().join(format!(
        "keel-layout-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0)
    ));
    std::fs::write(&tmp, &layout_text)
        .with_context(|| format!("writing layout {}", tmp.display()))?;
    // Kyo 2026-12-23: every command that runs gets a log line.
    crate::runlog::cmd(&["sfdisk", &disk.display().to_string()]);
    let sf = Command::new("sfdisk")
        .arg(disk)
        .stdin(std::fs::File::open(&tmp).context("opening the layout file")?)
        .status()
        .context("spawning sfdisk")?;
    let _ = std::fs::remove_file(&tmp);
    if !sf.success() {
        bail!("sfdisk failed (exit {}) — the layout was NOT recreated", sf.code().map(|c| c.to_string()).unwrap_or_else(|| "?".into()));
    }
    // partprobe best-effort + settle (bash: `partprobe || true` + sleep 2).
    crate::runlog::cmd(&["partprobe", &disk.display().to_string()]);
    let _ = Command::new("partprobe").arg(disk).stderr(std::process::Stdio::null()).status();
    std::thread::sleep(std::time::Duration::from_secs(2));

    // --- (b) FILESYSTEMS (original labels + UUIDs) --------------------------
    println!("creating filesystems with the captured labels and UUIDs");
    for s in &spec.mkfs {
        let dev = resolve_part_disk(disk, s.num)?;
        match mkfs_plan(s, &dev.display().to_string()) {
            MkfsPlan::Skip => {
                println!("  skipping {dev:?} (fstype '{}' — not restorable by this tool)", s.fstype);
            }
            MkfsPlan::Run { mkfs, stamp, pre_warn } => {
                if let Some(w) = &pre_warn {
                    eprintln!("  WARN: {w}");
                }
                let argv: Vec<&str> = mkfs.iter().map(|x| x.as_str()).collect();
                run_must(&argv, &format!("mkfs of {}", dev.display()))?;
                println!("  ok {} ({})", dev.display(), s.fstype);
                if let Some(st) = &stamp {
                    let sargv: Vec<&str> = st.iter().map(|x| x.as_str()).collect();
                    // Kyo 2026-12-23: every command that runs gets a log line.
                    crate::runlog::cmd(&sargv);
                    let ok = Command::new(sargv[0])
                        .args(&sargv[1..])
                        .status()
                        .map(|s| s.success())
                        .unwrap_or(false);
                    if !ok {
                        // Loud, not fatal — same as RESTORE.sh's `|| echo WARN`.
                        eprintln!(
                            "  WARN: could not stamp {} UUID on {} — fstab UUID= may not match",
                            s.fstype,
                            dev.display()
                        );
                    }
                }
            }
        }
    }

    // --- (c) BTRFS SUBVOLUME LAYOUT ---------------------------------------
    if !spec.subvols.is_empty() {
        println!("creating the captured btrfs subvolume layout");
        run_subvol_layout(disk, &spec.subvols)?;
    }

    println!();
    println!(
        "provisioning complete — {} now carries the captured layout.",
        disk.display()
    );
    println!(
        "next bare-metal stage: content re-targeted at the new partitions (until then: --target-dir, or RESTORE.sh)."
    );
    Ok(())
}

/// Stage (c): recreate the captured btrfs subvolume layout on the target.
/// Per partition: mount the FS top (subvolid=5) at a /mnt/keel-sv.* point
/// (sweep-compatible if a SIGKILL leaks it), `btrfs subvolume create` every
/// captured name, then — when `@` is among them — resolve its object id
/// from `btrfs subvolume list` and `set-default` it (a btrfs root without
/// the default subvol set does NOT boot). MountGuard's Drop tears the
/// mount down on every unwinding exit; the startup sweep is the SIGKILL
/// backstop. Mirrors RESTORE.sh's `IntoRootPackaged` placement block.
pub(crate) fn run_subvol_layout(disk: &Path, subvols: &[SubvolSpec]) -> Result<()> {
    let mut by_part: BTreeMap<u32, Vec<&str>> = BTreeMap::new();
    for s in subvols {
        by_part.entry(s.part).or_default().push(&s.name);
    }
    for (num, names) in by_part {
        let dev = resolve_part_disk(disk, num)?;
        let mk = Command::new("mktemp")
            .args(["-d", "/mnt/keel-sv.XXXXXX"])
            .output()
            .context("failed to spawn mktemp")?;
        if !mk.status.success() {
            bail!(
                "could not create a mount point under /mnt — run as root, or check /mnt exists and is writable"
            );
        }
        let mnt = PathBuf::from(String::from_utf8_lossy(&mk.stdout).trim().to_string());
        // Kyo 2026-12-23: every command that runs gets a log line.
        crate::runlog::cmd(&["mount", "-o", "subvolid=5", &dev.display().to_string(), &mnt.display().to_string()]);
        let m = Command::new("mount")
            .args(["-o", "subvolid=5"])
            .arg(&dev)
            .arg(&mnt)
            .stderr(std::process::Stdio::piped())
            .output()
            .context("failed to spawn mount")?;
        if !m.status.success() {
            let _ = std::fs::remove_dir(&mnt);
            bail!(
                "mount of {} (subvolid=5) failed: {}",
                dev.display(),
                String::from_utf8_lossy(&m.stderr).trim()
            );
        }
        let guard = crate::mounts::MountGuard::new(mnt.clone(), true);
        // Nested subvol names (`@/var/lib/portables`, c832d3a capture side)
        // need two things: PARENTS FIRST (a nested subvol is created INSIDE
        // its parent subvol — @ must exist before @/…; Kyo field report
        // 2026-12-19: `btrfs subvolume create` failed with ENOENT because
        // the manifest order put the nested name before @) and the parent
        // DIRECTORY to exist (a fresh FS top has no @/var/lib yet —
        // `create_dir_all` is a no-op when the parent is already a subvol).
        let mut ordered: Vec<&str> = names.clone();
        ordered.sort_by_key(|n| n.matches('/').count());
        for name in ordered {
            let target = mnt.join(name);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("creating the parent directory of subvol {name}"))?;
            }
            run_must(
                &["btrfs", "subvolume", "create", &target.display().to_string()],
                &format!("btrfs subvolume create {name}"),
            )?;
            println!("  ok subvol {name} (on {})", dev.display());
        }
        if names.contains(&"@") {
            // Kyo 2026-12-23: every command that runs gets a log line.
            crate::runlog::cmd(&["btrfs", "subvolume", "list", &mnt.display().to_string()]);
            let list = Command::new("btrfs")
                .args(["subvolume", "list"])
                .arg(&mnt)
                .stderr(std::process::Stdio::piped())
                .output()
                .context("failed to spawn btrfs subvolume list")?;
            if !list.status.success() {
                bail!("btrfs subvolume list failed on {}", mnt.display());
            }
            let oids = parse_subvol_oids(&String::from_utf8_lossy(&list.stdout));
            match oids.get("@") {
                Some(oid) => {
                    run_must(
                        &["btrfs", "subvolume", "set-default", &oid.to_string(), &mnt.display().to_string()],
                        "btrfs subvolume set-default",
                    )?;
                    println!("  ok default subvolume set to @ (ID {oid})");
                }
                None => bail!(
                    "@ was created but `btrfs subvolume list` does not show it — cannot set the default subvolume (a btrfs root without a default does NOT boot)"
                ),
            }
        }
        drop(guard); // explicit umount + rmdir before the next partition
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::restore::model::{MFsIdentity, MFsMember, MMethod};

    fn src(name: &str, kind: &str, fs: Option<MFsIdentity>) -> MSource {
        MSource {
            name: name.into(),
            source: format!("/{name}"),
            category: "os".into(),
            kind: kind.into(),
            fs,
            subvol: None,
            methods: vec![MMethod { engine: "tar".into(), ok: true, stream_rel: None, ..Default::default() }],
        }
    }

    fn part(num: u32, fstype: &str, role: &str, uuid: Option<&str>) -> crate::restore::model::InfoPart {
        crate::restore::model::InfoPart {
            num,
            uuid: uuid.map(|u| u.into()),
            fstype: fstype.into(),
            role: role.into(),
        }
    }

    fn info(parts: Vec<crate::restore::model::InfoPart>) -> PartitionInfo {
        PartitionInfo { disk: "/dev/nvme0n1".into(), size_bytes: Some(4_000_000_000_000), partitions: parts }
    }

    #[test]
    fn mkfs_specs_resolve_uuid_label_fs_identity_wins() {
        let entries = vec![
            // root: fs identity on p3 (member device), label from identity
            src("rootfs", "tree", Some(MFsIdentity {
                fstype: "btrfs".into(),
                uuid: "fs-uuid-root".into(),
                label: Some("fedora".into()),
                members: vec![MFsMember { device: "/dev/nvme0n1p3".into() }],
                data_raid: None,
                meta_raid: None,
            })),
            // efi: no identity — role defaults must kick in
        ];
        let i = info(vec![
            part(1, "vfat", "efi", None),
            part(2, "", "swap", None),
            part(3, "btrfs", "root", Some("capture-wins")),
        ]);
        let specs = mkfs_specs(&i, &entries);
        assert_eq!(specs.len(), 3);
        // p1: no identity → role default label; vfat; no uuid
        assert_eq!(specs[0].label, "EFI-SYSTEM");
        assert_eq!(specs[0].fstype, "vfat");
        assert_eq!(specs[0].uuid, "");
        // p2: empty capture fstype + swap role → swap (the only path to it)
        assert_eq!(specs[1].fstype, "swap");
        // p3: the manifest fs identity WINS over the gpt.info capture
        // field (two UUID kinds: partition GUID vs filesystem UUID — the
        // fs UUID is what fstab references; see mkfs_specs doc).
        assert_eq!(specs[2].uuid, "fs-uuid-root");
        assert_eq!(specs[2].label, "fedora");
        // Kyo field report 2026-12-23 (restore, lab-pc): mkfs_specs
        // NORMALIZES swap to the literal "swap" — every consumer that
        // skips swap must test is_swap(), not fstype.is_empty() (the
        // dead-code check fed p1's swap partition to mount(8)).
        assert!(is_swap(&specs[1].fstype), "normalized swap is swap");
        assert!(!is_swap(&specs[0].fstype) && !is_swap(&specs[2].fstype));
    }

    #[test]
    fn mkfs_specs_never_guesses_swap_for_unknown() {
        // Field bug 2026-12-23 (lab-pc): empty fstype + empty role (an ESP
        // the capture missed) must NOT become swap — it stays empty so
        // mkfs_plan Skips it loudly instead of destroying the partition.
        let i = info(vec![part(1, "", "", None)]);
        let specs = mkfs_specs(&i, &[]);
        assert_eq!(specs[0].fstype, "", "unknown fstype stays empty (Skip), not swap");
        let plan = mkfs_plan(&specs[0], "/dev/loop0p1");
        assert!(matches!(plan, MkfsPlan::Skip), "empty fstype must Skip");
    }

    #[test]
    fn is_swap_covers_both_shapes() {
        assert!(is_swap(""), "legacy empty shape");
        assert!(is_swap("swap") && is_swap("SWAP"));
        assert!(!is_swap("btrfs") && !is_swap("vfat") && !is_swap("ext4"));
    }

    #[test]
    fn mkfs_specs_capture_uuid_is_the_fallback() {
        // No manifest identity → the gpt.info capture field is the only
        // UUID (on kernels exposing the sysfs `uuid` file it is the GPT
        // partition GUID — vfat's -i pre-warns on it rather than stamping
        // a nonsense serial; btrfs/ext4/xfs still get A uuid).
        let i = info(vec![part(
            1,
            "vfat",
            "efi",
            Some("223B3FEE-D96A-47AB-9A8B-1A022F27F516"),
        )]);
        let specs = mkfs_specs(&i, &[]);
        assert_eq!(specs[0].uuid, "223B3FEE-D96A-47AB-9A8B-1A022F27F516");
    }

    #[test]
    fn mkfs_specs_falls_back_to_fs_identity() {
        let entries = vec![src("rootfs", "tree", Some(MFsIdentity {
            fstype: "btrfs".into(),
            uuid: "identity-uuid".into(),
            label: Some("fedora".into()),
            members: vec![MFsMember { device: "/dev/nvme0n1p3".into() }],
            data_raid: None,
            meta_raid: None,
        }))];
        let i = info(vec![part(3, "btrfs", "root", None)]);
        let specs = mkfs_specs(&i, &entries);
        assert_eq!(specs[0].uuid, "identity-uuid", "capture field empty → identity wins");
        assert_eq!(specs[0].label, "fedora");
    }

    #[test]
    fn render_layout_swaps_captured_disk_and_passes_through() {
        assert_eq!(
            render_layout("start=2048 /dev/nvme0n1p1", "/dev/nvme0n1", "/dev/loop0"),
            "start=2048 /dev/loop0p1"
        );
        // sfdisk dumps usually carry no device paths — no-op passthrough.
        let dump = "label: gpt\nstart=2048 size=999999 type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B\n";
        assert_eq!(render_layout(dump, "/dev/nvme0n1", "/dev/loop0"), dump);
    }

    #[test]
    fn fits_gates_on_captured_size() {
        assert!(fits(500, Some(400)));
        assert!(fits(400, Some(400)));
        assert!(!fits(399, Some(400)));
        assert!(fits(0, None), "unknown captured size never gates");
    }

    #[test]
    fn wipe_argv_carries_the_disk() {
        assert_eq!(wipe_argv("/dev/loop0"), vec!["wipefs", "-a", "/dev/loop0"]);
    }

    /// Partition-node naming (lab-pc E.0.4 regression): loop/nvme use the
    /// APPENDED `pN` suffix (/dev/loop0p1), plain disks a bare N
    /// (/dev/sda1) — never a `disk/pN` subpath.
    #[test]
    fn resolve_part_disk_finds_p_suffix_and_plain_forms() {
        let dir = std::env::temp_dir().join(format!("keel-partdisk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Loop form: loop0 + loop0p1 (no loop0/1 subpath).
        let loop0 = dir.join("loop0");
        std::fs::write(&loop0, b"").unwrap();
        let loop0p1 = dir.join("loop0p1");
        std::fs::write(&loop0p1, b"").unwrap();
        assert_eq!(resolve_part_disk(&loop0, 1).unwrap(), loop0p1);
        // Plain form: sda + sda1.
        let sda = dir.join("sda");
        std::fs::write(&sda, b"").unwrap();
        let sda2 = dir.join("sda2");
        std::fs::write(&sda2, b"").unwrap();
        assert_eq!(resolve_part_disk(&sda, 2).unwrap(), sda2);
        // Neither form → honest error.
        let ghost = dir.join("nvme9n9");
        std::fs::write(&ghost, b"").unwrap();
        assert!(resolve_part_disk(&ghost, 1).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mkfs_plan_btrfs_ext4_xfs_swap() {
        let s = |fs: &str, label: &str, uuid: &str| MkfsSpec {
            num: 3, fstype: fs.into(), label: label.into(), uuid: uuid.into(),
        };
        assert_eq!(
            mkfs_plan(&s("btrfs", "fedora", "u-1"), "/dev/loop0p3"),
            MkfsPlan::Run {
                mkfs: ["mkfs.btrfs", "-f", "-q", "-L", "fedora", "/dev/loop0p3"].map(String::from).to_vec(),
                stamp: Some(["btrfstune", "-f", "-U", "u-1", "/dev/loop0p3"].map(String::from).to_vec()),
                pre_warn: None,
            }
        );
        assert_eq!(
            mkfs_plan(&s("ext4", "", "u-2"), "/dev/loop0p3"),
            MkfsPlan::Run {
                mkfs: ["mkfs.ext4", "-F", "-q", "/dev/loop0p3"].map(String::from).to_vec(),
                stamp: Some(["tune2fs", "-U", "u-2", "/dev/loop0p3"].map(String::from).to_vec()),
                pre_warn: None,
            }
        );
        assert_eq!(
            mkfs_plan(&s("xfs", "x", ""), "/dev/loop0p3"),
            MkfsPlan::Run {
                mkfs: ["mkfs.xfs", "-f", "-q", "-L", "x", "/dev/loop0p3"].map(String::from).to_vec(),
                stamp: None,
                pre_warn: None,
            }
        );
        assert_eq!(
            mkfs_plan(&s("swap", "", "sw-u"), "/dev/loop0p2"),
            MkfsPlan::Run {
                mkfs: ["mkswap", "-U", "sw-u", "/dev/loop0p2"].map(String::from).to_vec(),
                stamp: None,
                pre_warn: None,
            }
        );
        assert_eq!(mkfs_plan(&s("f2fs", "", ""), "/dev/loop0p3"), MkfsPlan::Skip);
    }

    #[test]
    fn mkfs_plan_vfat_label_truncation_and_serial() {
        // -n truncates to 11 CHARS (printf '%.11s' in bash — the trailing
        // dash stays); -i uppercases the dash-stripped serial.
        assert_eq!(
            mkfs_plan(&MkfsSpec { num: 1, fstype: "vfat".into(), label: "EFI-SYSTEM-LONG".into(), uuid: "1234-ab56".into() }, "/dev/loop0p1"),
            MkfsPlan::Run {
                mkfs: ["mkfs.vfat", "-n", "EFI-SYSTEM-", "-i", "1234AB56", "/dev/loop0p1"].map(String::from).to_vec(),
                stamp: None,
                pre_warn: None,
            }
        );
        // malformed serial → pre-warning, no -i (bash's case-pattern else)
        let p = mkfs_plan(&MkfsSpec { num: 1, fstype: "vfat".into(), label: "".into(), uuid: "nope".into() }, "/dev/loop0p1");
        match p {
            MkfsPlan::Run { mkfs, pre_warn: Some(w), .. } => {
                assert_eq!(mkfs, ["mkfs.vfat", "/dev/loop0p1"].map(String::from).to_vec());
                assert!(w.contains("not XXXX-XXXX"), "{w}");
            }
            other => panic!("expected Run with pre_warn, got {other:?}"),
        }
        // empty uuid → no -i, no warning
        assert_eq!(
            mkfs_plan(&MkfsSpec { num: 1, fstype: "vfat".into(), label: "".into(), uuid: "".into() }, "/dev/loop0p1"),
            MkfsPlan::Run {
                mkfs: ["mkfs.vfat", "/dev/loop0p1"].map(String::from).to_vec(),
                stamp: None,
                pre_warn: None,
            }
        );
    }

    #[test]
    fn fat_serial_check() {
        assert!(is_fat_serial("1234-AB56"));
        assert!(is_fat_serial("abcd-abcd"));
        assert!(!is_fat_serial("12345-AB56"));
        assert!(!is_fat_serial("1234-AB5"));
        assert!(!is_fat_serial("1234-AB56-78"));
        assert!(!is_fat_serial("zzzz-ab56"));
        assert!(!is_fat_serial(""));
    }

    fn src_sv(name: &str, subvol: Option<&str>, fstype: &str, member: &str) -> MSource {
        MSource {
            subvol: subvol.map(|s| s.into()),
            ..src(name, "tree", Some(MFsIdentity {
                fstype: fstype.into(),
                uuid: "u".into(),
                label: None,
                members: vec![MFsMember { device: member.into() }],
                data_raid: None,
                meta_raid: None,
            }))
        }
    }

    /// Stage (c) input extraction: named btrfs subvols in capture order,
    /// deduplicated; non-btrfs / unnamed / unparseable-member entries skip.
    #[test]
    fn subvol_specs_extract_dedupe_and_skip() {
        let entries = vec![
            src_sv("rootfs", Some("@"), "btrfs", "/dev/nvme0n1p2"),
            src_sv("home", Some("@home"), "btrfs", "/dev/nvme0n1p2"),
            // duplicate of home → dropped
            src_sv("home2", Some("@home"), "btrfs", "/dev/nvme0n1p2"),
            // different partition, same name → kept
            src_sv("other", Some("@home"), "btrfs", "/dev/nvme0n1p5"),
            // non-btrfs → skipped even with a subvol name
            src_sv("boot", Some("boot"), "vfat", "/dev/nvme0n1p1"),
            // no subvol (top-level dir on the fs) → skipped
            src_sv("varlog", None, "btrfs", "/dev/nvme0n1p2"),
            // unparseable member device → skipped
            src_sv("weird", Some("@x"), "btrfs", "nonsense"),
        ];
        let sv = subvol_specs(&entries);
        assert_eq!(
            sv,
            vec![
                SubvolSpec { part: 2, name: "@".into() },
                SubvolSpec { part: 2, name: "@home".into() },
                SubvolSpec { part: 5, name: "@home".into() },
            ]
        );
    }

    /// `btrfs subvolume list` parsing (field-verified shape incl. the root
    /// `@` itself — lab-pc probe 2026-12-19).
    #[test]
    fn parse_subvol_oids_handles_real_list_output() {
        let out = "ID 256 gen 9 top level 5 path @\nID 257 gen 9 top level 5 path @home\nID 258 gen 12 top level 256 path sub/a\n";
        let map = parse_subvol_oids(out);
        assert_eq!(map.get("@").copied(), Some(256));
        assert_eq!(map.get("@home").copied(), Some(257));
        assert_eq!(map.get("sub/a").copied(), Some(258));
        assert_eq!(map.len(), 3);
        // garbage / empty input → empty map, never a panic
        assert!(parse_subvol_offs_noop().is_empty());
    }

    fn parse_subvol_offs_noop() -> BTreeMap<String, u64> {
        parse_subvol_oids("not a list line\n\nID abc path @\n")
    }
}
