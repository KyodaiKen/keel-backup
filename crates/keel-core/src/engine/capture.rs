//! Phase 5 bare-metal capture: GPT layout, partition info, EFI NVRAM,
//! credentials — everything needed to rebuild a system disk from artifacts.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};
use serde::Serialize;

use super::proc::stderr_text;
use super::time::ts_utc;

/// Baseline credential files, relative to `/` (always captured when present;
/// absent baseline entries are recorded, not fatal).
pub(crate) const CREDS_BASELINE: [&str; 6] = [
    "etc/shadow",
    "etc/shadow-",
    "etc/gshadow",
    "etc/gshadow-",
    "etc/sudoers.d",
    "etc/machine-id",
];

/// One partition of the captured disk (partition-info artifact).
#[derive(Debug, Clone, Serialize)]
pub(crate) struct PartInfo {
    pub(crate) num: u32,
    /// First sector.
    pub start: u64,
    /// Length in sectors.
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    /// `vfat`, `btrfs`, `ext4`, … ("" when unknown — e.g. raw/swap).
    pub fstype: String,
    /// Role derived from live mounts: `efi`, `boot`, `root`, `home`, `swap`,
    /// the raw mountpoint for anything else, or "" when unmounted.
    pub(crate) role: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct PartitionInfoDoc {
    format: String,
    captured_utc: String,
    disk: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    sector_size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    size_bytes: Option<u64>,
    partitions: Vec<PartInfo>,
    /// Swap devices active at capture time (e.g. `/dev/nvme0n1p3` or a file).
    swaps: Vec<String>,
}

fn sys_str(path: &str) -> Option<String> {
    Some(std::fs::read_to_string(path).ok()?.trim().to_string())
}

/// Run a small read-only helper, returning trimmed stdout on success.
/// Run a command, return its (trimmed) stdout as a single value — the
/// first non-empty line. Used for single-value queries like
/// `findmnt -no FSTYPE <dev>` (one line per mountpoint; the first wins).
fn cmd_out(prog: &str, args: &[&str]) -> Option<String> {
    std::process::Command::new(prog)
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| {
            s.lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .map(String::from)
        })
}

/// Parse one /proc/self/mountinfo line into (major:minor, mountpoint).
/// Pure so it is unit-testable; `None` for malformed lines.
/// Parse one /proc/self/mountinfo line → (devpair, mountpoint, source devname).
///
/// The source device (e.g. `nvme0n1p3`) is the second field after the ` - `
/// separator. btrfs subvolume mounts report a pseudo devpair (like `0:38`)
/// that cannot be resolved through /sys/dev/block — the source field is the
/// reliable device identity, so prefer it over devpair resolution.
pub(crate) fn parse_mountinfo_line(line: &str) -> Option<(String, String, String)> {
    let (head, rest) = line.split_once(" - ").unwrap_or((line, ""));
    let fields: Vec<&str> = head.split_whitespace().collect();
    if fields.len() < 5 {
        return None;
    }
    let tfields: Vec<&str> = rest.split_whitespace().collect();
    let source = tfields.get(1).copied().unwrap_or("");
    let devname = source.strip_prefix("/dev/").unwrap_or(source).to_string();
    Some((fields[2].to_string(), fields[4].to_string(), devname))
}

/// Map of block device name (`nvme0n1p2`) → mountpoint, from mountinfo.
pub(crate) fn mountpoints() -> std::collections::BTreeMap<String, String> {
    let mut out = std::collections::BTreeMap::new();
    let Ok(text) = std::fs::read_to_string("/proc/self/mountinfo") else {
        return out;
    };
    for line in text.lines() {
        let Some((devpair, mp, devname)) = parse_mountinfo_line(line) else {
            continue;
        };
        let name = if devname.is_empty() {
            // No source in the line (tmpfs, …) — resolve the devpair via sysfs.
            let link = std::path::Path::new("/sys/dev/block").join(&devpair);
            std::fs::canonicalize(&link)
                .ok()
                .and_then(|t| t.file_name().and_then(|n| n.to_str().map(String::from)))
                .unwrap_or_default()
        } else {
            devname
        };
        if name.is_empty() {
            continue;
        }
        // A device may host several mounts (btrfs subvolumes: / and /home).
        // The root mount is the one that matters for role detection.
        if mp == "/" || !out.contains_key(&name) {
            out.insert(name, mp);
        }
    }
    out
}

/// Active swap devices (first field of /proc/swaps), files included.
pub(crate) fn swap_devices() -> Vec<String> {
    let Ok(text) = std::fs::read_to_string("/proc/swaps") else {
        return Vec::new();
    };
    text.lines()
        .skip(1)
        .filter_map(|l| l.split_whitespace().next())
        .map(str::to_string)
        .collect()
}

/// Build the partition-info document for a whole disk, joining live mounts
/// and swap onto each partition (all reads are /sys + /proc — no mounts,
/// no probing).
pub(crate) fn partition_info(disk: &str) -> Result<PartitionInfoDoc> {
    partition_info_at(
        &std::path::PathBuf::from(format!("/sys/block/{disk}")),
        disk,
    )
}

/// Testable core of [`partition_info`]: same, but with the sysfs base
/// (`/sys/block/<disk>`) injected.
pub(crate) fn partition_info_at(base: &std::path::Path, disk: &str) -> Result<PartitionInfoDoc> {
    let base = base.to_string_lossy().into_owned();
    if !Path::new(&base).is_dir() {
        bail!("{base} not found — is '{disk}' a whole disk on this host?");
    }
    let mounts = mountpoints();
    let swaps = swap_devices();
    let sector_size = sys_str(&format!("{base}/queue/logical_block_size"))
        .or_else(|| sys_str(&format!("{base}/queue/physical_block_size")))
        .and_then(|s| s.parse().ok());
    let size_bytes = sys_str(&format!("{base}/size"))
        .and_then(|s| s.parse().ok())
        .map(|sectors: u64| sectors.saturating_mul(sector_size.unwrap_or(512)));

    let mut parts: Vec<(u32, String)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&base) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            // /sys/block/<disk>/ entries are the FULL device names:
            // nvme0n1p1… for NVMe, sda1… for legacy.
            let Some(suffix) = n.strip_prefix(disk) else {
                continue;
            };
            let digits = suffix.strip_prefix('p').unwrap_or(suffix);
            if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
                parts.push((digits.parse().unwrap_or(0), n));
            }
        }
    }
    parts.sort_by_key(|(num, _)| *num);

    let mut partitions = Vec::new();
    for (num, name) in parts {
        let p = format!("{base}/{name}");
        let devname = name.clone();
        let mut fstype = std::fs::canonicalize(Path::new(&p).join("fs/type"))
            .ok()
            .and_then(|t| t.file_name().map(|f| f.to_string_lossy().into_owned()))
            .unwrap_or_default();
        // Many kernels don't expose fs/ at all — fall back to findmnt
        // (mounted partitions, no root needed), then blkid (probes the
        // superblock, needs root).
        if fstype.is_empty() {
            let dev = format!("/dev/{devname}");
            fstype = cmd_out("findmnt", &["-no", "FSTYPE", &dev])
                .or_else(|| cmd_out("blkid", &["-o", "value", "-s", "FSTYPE", &dev]))
                .unwrap_or_default();
        }
        let role = if fstype.is_empty() && swaps.iter().any(|s| crate::detect::disk_of(s) == devname || s == &devname || s == &format!("/dev/{devname}")) {
            "swap".to_string()
        } else if let Some(mp) = mounts.get(&devname) {
            match mp.as_str() {
                "/" => "root".to_string(),
                "/boot/efi" | "/efi" => "efi".to_string(),
                "/boot" => "boot".to_string(),
                "/home" => "home".to_string(),
                other => other.to_string(),
            }
        } else if swaps.iter().any(|s| s == &devname || s == &format!("/dev/{devname}")) {
            "swap".to_string()
        } else {
            String::new()
        };
        partitions.push(PartInfo {
            num,
            start: sys_str(&format!("{p}/start")).and_then(|s| s.parse().ok()).unwrap_or(0),
            size: sys_str(&format!("{p}/size")).and_then(|s| s.parse().ok()).unwrap_or(0),
            uuid: sys_str(&format!("{p}/uuid")),
            fstype,
            role,
        });
    }

    Ok(PartitionInfoDoc {
        format: "keel/partition-info/1".into(),
        captured_utc: ts_utc(),
        disk: disk.to_string(),
        sector_size,
        size_bytes,
        partitions,
        swaps,
    })
}

/// Normalize a disk reference (`nvme0n1`, `/dev/nvme0n1`) to a bare name.
pub(crate) fn disk_name(dev: &str) -> String {
    dev.trim().trim_start_matches("/dev/").trim().to_string()
}

/// `sfdisk -d <disk>` → raw layout text + partition-info YAML sidecar.
/// Both files are plain text, safe to diff, and are what the generated
/// RESTORE.sh replays onto the target disk. Returns the size of the sfdisk dump.
pub fn gpt(disk: &str, gpt_out: &Path, info_out: &Path) -> Result<u64> {
    let disk = disk_name(disk);
    if disk.is_empty() {
        bail!("gpt: empty disk name");
    }
    let devpath = format!("/dev/{disk}");
    if !Path::new(&devpath).exists() {
        bail!("gpt: {devpath} does not exist on this host");
    }
    let o = Command::new("sfdisk")
        .args(["-d", &devpath])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .context("failed to spawn sfdisk")?;
    if !o.status.success() {
        bail!(
            "`sfdisk -d {devpath}` failed ({}): {}",
            o.status.code().map(|c| c.to_string()).unwrap_or_default(),
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    let stdout = String::from_utf8_lossy(&o.stdout).into_owned();
    if stdout.trim().is_empty() {
        bail!("`sfdisk -d {devpath}` produced no output (no partition table?)");
    }
    std::fs::write(gpt_out, stdout.as_bytes())
        .with_context(|| format!("writing GPT dump to {}", gpt_out.display()))?;

    let mut info = partition_info(&disk)?;
    // Field bug 2026-12-23 (lab-pc): the offline capture recorded the ESP
    // as fstype '' (unmounted at capture time; blkid silent) and the
    // restore side's empty→swap rule then mkswap'd the ESP. The sfdisk
    // layout we JUST dumped carries the deterministic GPT type GUID — use
    // it to patch the probe gaps before serializing.
    apply_gpt_type_hints(&mut info, &disk, &stdout);
    let yaml = serde_yaml::to_string(&info).context("serializing partition info")?;
    std::fs::write(info_out, yaml.as_bytes())
        .with_context(|| format!("writing partition info to {}", info_out.display()))?;

    let size = std::fs::metadata(gpt_out).map(|m| m.len()).unwrap_or(0);
    if size == 0 {
        let _ = std::fs::remove_file(gpt_out);
        bail!("gpt dump is empty: {}", gpt_out.display());
    }
    Ok(size)
}

/// The UEFI spec's standard EFI System Partition GPT type GUID (lower
/// case; sfdisk prints it upper — compare case-insensitive).
pub(crate) const GPT_TYPE_ESP: &str = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b";

/// Patch probe gaps in `info` from an `sfdisk -d` layout: a partition whose
/// live probe came back empty (unmounted at capture time) gets `vfat`/`efi`
/// when its GPT type is the ESP GUID. Hints only FILL gaps — a detected
/// fstype or role is never overwritten.
pub(crate) fn apply_gpt_type_hints(info: &mut PartitionInfoDoc, disk: &str, layout: &str) {
    let prefix = format!("/dev/{disk}");
    for line in layout.lines() {
        // Partition lines look like `/dev/nvme0n1p1 : start=…, type=GUID, …`;
        // label/label-id lines never start with /dev/.
        let Some((dev, rest)) = line.split_once(':') else { continue };
        let Some(suffix) = dev.trim().strip_prefix(&prefix) else { continue };
        let digits = suffix.strip_prefix('p').unwrap_or(suffix);
        let Ok(num) = digits.parse::<u32>() else { continue };
        let Some(tpos) = rest.find("type=") else { continue };
        let type_val = rest[tpos + "type=".len()..]
            .split(',')
            .next()
            .unwrap_or("")
            .trim();
        if !type_val.eq_ignore_ascii_case(GPT_TYPE_ESP) {
            continue;
        }
        if let Some(p) = info.partitions.iter_mut().find(|p| p.num == num) {
            if p.fstype.is_empty() {
                p.fstype = "vfat".into();
            }
            // role: empty, OR an offline-mount artifact — the capture fills
            // roles from the LIVE mounts map, and on an offline capture that
            // map holds `/mnt/keel-offline-*` paths (field 2026-12-23:
            // gpt.info p1 said `role: /mnt/keel-offline-nvme0n1-esp`). A GPT
            // ESP type GUID IS the efi role — normalize both cases. Real
            // roles ("boot" for an ESP mounted at /boot online) survive.
            if p.role.is_empty() || p.role.starts_with("/mnt/keel-offline-") {
                p.role = "efi".into();
            }
        }
    }
}

/// `efibootmgr -v` → NVRAM boot variables text. Returns the file size.
pub(crate) fn efi_nvram(out: &Path) -> Result<u64> {
    let o = Command::new("efibootmgr")
        .arg("-v")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .context("failed to spawn efibootmgr (efibootmgr package missing?)")?;
    let stdout = String::from_utf8_lossy(&o.stdout).into_owned();
    if !o.status.success() && stdout.trim().is_empty() {
        bail!(
            "`efibootmgr -v` failed ({}): {}",
            o.status.code().map(|c| c.to_string()).unwrap_or_default(),
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    if stdout.trim().is_empty() {
        bail!("`efibootmgr -v` produced no output (no UEFI firmware or no variables readable)");
    }
    let mut text = String::new();
    text.push_str("# efibootmgr -v — NVRAM boot variables (captured by keel)\n");
    text.push_str(&stdout);
    if !stdout.ends_with('\n') {
        text.push('\n');
    }
    let warn_lossy = String::from_utf8_lossy(&o.stderr);
    let warn = warn_lossy.trim();
    if !warn.is_empty() {
        text.push_str("\n# efibootmgr stderr:\n#");
        for l in warn.lines() {
            text.push_str(" ");
            text.push_str(l);
            text.push('\n');
        }
    }
    std::fs::write(out, text.as_bytes())
        .with_context(|| format!("writing EFI NVRAM to {}", out.display()))?;
    Ok(std::fs::metadata(out).map(|m| m.len()).unwrap_or(0))
}

/// Credentials snapshot: baseline set (plus explicit `include` extras)
/// copied as *flat files* into `dir` (tar preserves permissions and
/// ownership; the packager methods then archive `dir` like any capture).
/// Baseline files that are absent are recorded in `missing`; explicit
/// include paths that do not exist are an error (typo guard).
/// Returns (bytes captured, present, missing).
pub fn creds(include: &[PathBuf], dir: &Path) -> Result<(u64, Vec<String>, Vec<String>)> {
    let mut present: Vec<String> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    let mut paths: Vec<String> = Vec::new();
    for b in CREDS_BASELINE {
        if Path::new("/").join(b).exists() {
            present.push(b.to_string());
            paths.push(b.to_string());
        } else {
            missing.push(b.to_string());
        }
    }
    for inc in include {
        if !inc.is_absolute() {
            bail!("creds: include path must be absolute (got {})", inc.display());
        }
        let rel = inc.strip_prefix("/").map(|r| r.to_string_lossy().into_owned()).unwrap_or_default();
        if rel.is_empty() {
            bail!("creds: refusing to snapshot / itself");
        }
        if !Path::new(inc).exists() {
            bail!("creds: explicitly included path does not exist: {} (typo guard)", inc.display());
        }
        if !present.iter().any(|p| p == &rel) && !paths.iter().any(|p| p == &rel) {
            present.push(rel.clone());
            paths.push(rel);
        }
    }
    if paths.is_empty() {
        bail!(
            "creds: nothing to snapshot — none of the baseline files {} are present (and no include: extras)",
            CREDS_BASELINE.join(", ")
        );
    }

    // tar --numeric-owner -C / <paths…>  |  tar -x --numeric-owner -C dir
    let mut targs: Vec<String> = vec![
        "-c".to_string(),
        "--numeric-owner".to_string(),
        "-C".to_string(),
        "/".to_string(),
    ];
    targs.extend(paths.iter().cloned());
    let mut tar_c = Command::new("tar")
        .args(&targs)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn `tar` (creds)")?;
    crate::engine::cleanup::register_child(tar_c.id());
    let mut tar_x = Command::new("tar")
        .args(["-x", "--numeric-owner", "-C"])
        .arg(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn `tar` (creds extract)")?;
    crate::engine::cleanup::register_child(tar_x.id());
    let mut t_out = tar_c.stdout.take().expect("stdout piped");
    let mut x_in = tar_x.stdin.take().expect("stdin piped");
    let pump: Result<(), String> = {
        let mut buf = [0u8; 1 << 16];
        loop {
            match t_out.read(&mut buf) {
                Ok(0) => break Ok(()),
                Ok(n) => {
                    if x_in.write_all(&buf[..n]).is_err() {
                        break Err("extract pipe broken (extractor exited?)".to_string());
                    }
                }
                Err(e) => break Err(format!("tar read: {e}")),
            }
        }
    };
    drop(x_in);
    if let Err(pe) = pump {
        bail!("creds copy pipe failed: {pe}");
    }
    let mut t_c_err = tar_c.stderr.take().expect("stderr piped");
    let mut t_x_err = tar_x.stderr.take().expect("stderr piped");
    let t_res = tar_c.wait().context("waiting for tar (creds)")?;
    let x_res = tar_x.wait().context("waiting for tar (creds extract)")?;
    if !t_res.success() {
        bail!(
            "creds tar failed ({}): {}",
            t_res.code().map(|c| c.to_string()).unwrap_or_default(),
            stderr_text(&mut t_c_err).trim()
        );
    }
    if !x_res.success() {
        bail!(
            "creds extract failed ({}): {}",
            x_res.code().map(|c| c.to_string()).unwrap_or_default(),
            stderr_text(&mut t_x_err).trim()
        );
    }

    let mut size: u64 = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(p) = stack.pop() {
        for e in std::fs::read_dir(&p).with_context(|| format!("scanning {}", p.display()))? {
            let e = e.with_context(|| format!("scanning {}", p.display()))?;
            let ft = e.file_type().with_context(|| format!("scanning {}", p.display()))?;
            if ft.is_dir() {
                stack.push(e.path());
            } else if ft.is_file() {
                size += e.metadata().with_context(|| format!("stat {}", e.path().display()))?.len();
            }
        }
    }
    if size == 0 {
        bail!("creds capture is empty (permission problem in source files?)");
    }
    Ok((size, present, missing))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_mountinfo_line_cases() {
        // real-world shaped line (Fedora btrfs root):
        //   36 35 253:5 / / btrfs rw,relatime,ssd,space_cache,subvolid=253,subvol=/... 0 0
        let line = "36 35 253:5 / / btrfs rw,relatime,ssd 0 0";
        let (dev, mp, src) = parse_mountinfo_line(line).expect("should parse");
        assert_eq!(dev, "253:5");
        assert_eq!(mp, "/");
        assert_eq!(src, ""); // no " - " separator in this synthetic line
        let line2 = "120 119 259:1 / /boot/efi - vfat /dev/nvme0n1p1 rw";
        let (dev2, mp2, src2) = parse_mountinfo_line(line2).expect("should parse");
        assert_eq!(dev2, "259:1");
        assert_eq!(mp2, "/boot/efi");
        assert_eq!(src2, "nvme0n1p1");
        // btrfs subvolume mount: pseudo devpair, but the source names the device
        let line3 = "46 1 0:38 /home /home rw,relatime shared:154 - btrfs /dev/nvme0n1p3 rw,subvol=/home";
        let (dev3, mp3, src3) = parse_mountinfo_line(line3).expect("should parse");
        assert_eq!(dev3, "0:38");
        assert_eq!(mp3, "/home");
        assert_eq!(src3, "nvme0n1p3");
        // malformed (too few fields)
        assert!(parse_mountinfo_line("1 2 3").is_none());
    }

    #[test]
    fn partition_info_live_btrfs_subvolumes() {
        // Real-host regression: btrfs subvolume mounts report a pseudo
        // devpair (0:38) in mountinfo — device identity must come from the
        // source field, and fstype from findmnt when sysfs fs/ is absent.
        //
        if crate::detect::running_in_container() {
            eprintln!("skipping: live host test (inside a container)");
            return;
        }
        // Target the disk that actually holds `/` (the same auto-detect keel
        // uses for the gpt source) — NVMe device names are NOT stable across
        // reboots, so a hardcoded name goes stale (nvme0n1 ↔ nvme1n1 swap,
        // observed 2026-11-28).
        let Some(disk) = crate::detect::disk_for_mountpoint("/") else {
            eprintln!("skipping: could not detect the disk holding /");
            return;
        };
        let info = partition_info(&disk).expect("parse real layout");
        let root_part = info
            .partitions
            .iter()
            .find(|p| p.role == "root")
            .expect("a partition mounted at / must exist");
        assert_eq!(root_part.fstype, "btrfs", "findmnt fallback must fill fstype");
    }

    #[test]
    fn gpt_type_hints_fill_esp_gaps_and_never_overwrite() {
        // Field bug 2026-12-23 (lab-pc): the offline capture recorded the
        // ESP as fstype '' (unmounted, blkid silent) → the restore side's
        // empty→swap rule mkswap'd it. The GPT type GUID patches that gap.
        let layout = "label: gpt\nlabel-id: 9622F96D-D9C1-43CA-A1DC-DFC471451176\n\
            /dev/nvme0n1p1 : start=        4096, size=     8388608, type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B, uuid=223B3FEE-D96A-47AB-9A8B-1A022F27F516\n\
            /dev/nvme0n1p2 : start=     8392704, size=  1945132392, type=4F68BCE3-E8CD-4DB1-96E7-FBCAF984B709, uuid=D566E20A-0711-410C-8E08-5A7A5C2207E7, name=\"root\"\n";
        let mut doc = PartitionInfoDoc {
            format: "keel/partition-info/1".into(),
            captured_utc: "t".into(),
            disk: "nvme0n1".into(),
            sector_size: None,
            size_bytes: None,
            partitions: vec![
                PartInfo { num: 1, start: 0, size: 0, uuid: None, fstype: "".into(), role: "".into() },
                PartInfo { num: 2, start: 0, size: 0, uuid: None, fstype: "btrfs".into(), role: "root".into() },
            ],
            swaps: vec![],
        };
        apply_gpt_type_hints(&mut doc, "nvme0n1", layout);
        // p1: empty probe + ESP GUID → vfat/efi filled.
        assert_eq!(doc.partitions[0].fstype, "vfat");
        assert_eq!(doc.partitions[0].role, "efi");
        // p2: detected fs + role untouched by the hint.
        assert_eq!(doc.partitions[1].fstype, "btrfs");
        assert_eq!(doc.partitions[1].role, "root");
        // A pre-filled role is never overwritten (e.g. ESP mounted at /boot
        // online → role "boot" from the mounts map must survive).
        let mut doc2 = PartitionInfoDoc {
            format: "keel/partition-info/1".into(),
            captured_utc: "t".into(),
            disk: "nvme0n1".into(),
            sector_size: None,
            size_bytes: None,
            partitions: vec![PartInfo { num: 1, start: 0, size: 0, uuid: None, fstype: "vfat".into(), role: "boot".into() }],
            swaps: vec![],
        };
        apply_gpt_type_hints(&mut doc2, "nvme0n1", layout);
        assert_eq!(doc2.partitions[0].role, "boot");
        assert_eq!(doc2.partitions[0].fstype, "vfat");
        // Field 2026-12-23 (round 9): an OFFLINE capture's mounts map holds
        // `/mnt/keel-offline-*` paths — that is an artifact, not a role; the
        // ESP GUID normalizes it to efi.
        let mut doc3 = PartitionInfoDoc {
            format: "keel/partition-info/1".into(),
            captured_utc: "t".into(),
            disk: "nvme0n1".into(),
            sector_size: None,
            size_bytes: None,
            partitions: vec![PartInfo { num: 1, start: 0, size: 0, uuid: None, fstype: "vfat".into(), role: "/mnt/keel-offline-nvme0n1-esp".into() }],
            swaps: vec![],
        };
        apply_gpt_type_hints(&mut doc3, "nvme0n1", layout);
        assert_eq!(doc3.partitions[0].role, "efi");
        // Non-ESP partitions keep offline-mount roles untouched.
        let layout_non_esp = layout.replace("C12A7328-F81F-11D2-BA4B-00A0C93EC93B", "4F68BCE3-E8CD-4DB1-96E7-FBCAF984B709");
        let mut doc4 = PartitionInfoDoc {
            format: "keel/partition-info/1".into(),
            captured_utc: "t".into(),
            disk: "nvme0n1".into(),
            sector_size: None,
            size_bytes: None,
            partitions: vec![PartInfo { num: 1, start: 0, size: 0, uuid: None, fstype: "btrfs".into(), role: "/mnt/keel-offline-nvme0n1".into() }],
            swaps: vec![],
        };
        apply_gpt_type_hints(&mut doc4, "nvme0n1", &layout_non_esp);
        assert_eq!(doc4.partitions[0].role, "/mnt/keel-offline-nvme0n1");
    }

    #[test]
    fn disk_name_normalizes() {
        assert_eq!(disk_name("nvme0n1"), "nvme0n1");
        assert_eq!(disk_name("/dev/nvme0n1"), "nvme0n1");
        assert_eq!(disk_name("  /dev/sda  "), "sda");
        assert_eq!(disk_name(""), "");
    }

    #[test]
    fn creds_baseline_is_stable() {
        assert!(CREDS_BASELINE.contains(&"etc/shadow"));
        assert!(CREDS_BASELINE.contains(&"etc/sudoers.d"));
        assert!(CREDS_BASELINE.contains(&"etc/machine-id"));
    }

    /// Regression: /sys/block/<nvme>/ entries are FULL names (nvme0n1p1…),
    /// not bare "p1". The old code matched none of them → `partitions: []`
    /// → restore couldn't find a root partition on any NVMe host.
    #[test]
    fn partition_info_nvme_full_names() {
        use std::fs;
        let base = std::env::temp_dir().join(format!("keel-pinfo-nvme-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("nvme0n1");
        let mk = |part: &str, fstype: &str| {
            let d = root.join(part);
            fs::create_dir_all(d.join("fs")).unwrap();
            let target = base.join(fstype);
            fs::write(&target, b"").unwrap();
            let _ = fs::remove_file(d.join("fs/type"));
            std::os::unix::fs::symlink(&target, d.join("fs/type")).unwrap();
            fs::write(d.join("start"), b"2048").unwrap();
            fs::write(d.join("size"), b"1048576").unwrap();
            fs::write(d.join("uuid"), format!("uuid-{part}")).unwrap();
        };
        mk("nvme0n1p1", "vfat");
        mk("nvme0n1p2", "ext4");
        mk("nvme0n1p3", "btrfs");
        fs::write(root.join("size"), b"1953525168").unwrap();
        fs::create_dir_all(root.join("queue")).unwrap();
        fs::write(root.join("queue/logical_block_size"), b"512").unwrap();

        let doc = partition_info_at(&base.join("nvme0n1"), "nvme0n1").expect("should parse");
        let _ = fs::remove_dir_all(&base);

        assert_eq!(doc.partitions.len(), 3, "all three NVMe partitions must be found: {:?}", doc.partitions);
        assert_eq!(doc.partitions[0].num, 1);
        assert_eq!(doc.partitions[2].num, 3);
        assert_eq!(doc.partitions[0].fstype, "vfat");
        assert_eq!(doc.partitions[2].fstype, "btrfs");
        assert_eq!(doc.partitions[0].start, 2048);
        assert_eq!(doc.partitions[0].size, 1048576);
        assert_eq!(doc.sector_size, Some(512));
    }
}
