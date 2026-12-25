//! Artifact unpacking (tar / btrfs-stream / squashfs) and the pure
//! NVRAM + partition-role helpers the generator needs.

use std::path::Path;
use anyhow::{bail, Context, Result};
use crate::restore::model::InfoPart;

/// Unpack a packaged artifact into `tmp` (tar / btrfs-stream / squashfs).
/// Borg archives are offsite by design — the generator refuses them with a
/// clear message instead.
pub(crate) fn unpack_artifact(engine: &str, art: &Path, tmp: &Path) -> Result<()> {
    std::fs::create_dir_all(tmp)
        .with_context(|| format!("creating {}", tmp.display()))?;
    let a = art.to_string_lossy().to_string();
    let t = tmp.to_string_lossy().to_string();
    let sh = match engine {
        "tar" => format!("zstd -dc \"{a}\" | tar -x -C \"{t}\""),
        "btrfs-send" => format!("zstd -dc \"{a}\" | btrfs receive \"{t}\""),
        "squashfs" => format!("unsquashfs -d \"{t}\" \"{a}\" -quiet"),
        other => bail!(
            "cannot unpack a `{other}` artifact offline — the RESTORE.sh generator needs a tar, squashfs or btrfs-stream artifact"
        ),
    };
    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg(&sh)
        .output()
        .with_context(|| format!("unpacking {a} ({engine})"))?;
    if !out.status.success() {
        bail!(
            "unpacking {} failed: {}",
            a,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Pure: extract the boot loader paths (e.g. `EFI/fedora/shimx64.efi`) from
/// `efibootmgr -v` text. Returns (GPT-partition-uuid-or-None, loader) pairs.
///
/// Handles both forms seen in the wild:
///   Boot0001* x  HD(1,GPT,<uuid>,…)/File(\EFI\FEDORA\GRUBX64.EFI)
///   Boot0005* Fedora  HD(1,GPT,<uuid>,0x800,0x12c000)/\EFI\fedora\shimx64.efi0000424f
///   (the trailing hex run is the entry's data blob, whose byte count the
///   following `data:` line gives — it is not part of the path)
pub(crate) fn nvram_loaders(text: &str) -> Vec<(Option<String>, String)> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let t = lines[i].trim_start();
        if t.starts_with("Boot") && lines[i].contains("HD(") {
            // trailing hex blob length from this entry's `data:` line
            let mut hex_chars = 0usize;
            for j in i + 1..lines.len().min(i + 4) {
                let dt = lines[j].trim_start();
                if dt.starts_with("Boot") {
                    break;
                }
                if let Some(rest) = dt.strip_prefix("data:") {
                    hex_chars = rest.split_whitespace().count() * 2;
                }
            }
            if let Some((gpt, loader)) = nvram_loader_line(t, hex_chars) {
                // Firmware keeps MULTIPLE NVRAM entries for one loader all
                // the time (field 2026-12-23, lab-pc: `Boot0001* Linux …/EFI\BOOT\…`
                // AND `Boot000F* UEFI OS …/\EFI\BOOT\…` — the same file in
                // two registration shapes). Both normalize to one loader;
                // replay each UNIQUE (partition, loader) once — duplicates
                // emitted identical efibootmgr creates in RESTORE.sh.
                if !out.iter().any(|(g, l)| *g == gpt && *l == loader) {
                    out.push((gpt, loader));
                }
            }
        }
        i += 1;
    }
    out
}

/// Pure: one `efibootmgr -v` Boot line → (GPT uuid, normalized loader).
fn nvram_loader_line(line: &str, trailing_hex: usize) -> Option<(Option<String>, String)> {
    // GPT partition uuid: HD(1,GPT,<uuid>,…)
    let gpt = line
        .find("HD(1,GPT,")
        .and_then(|i| {
            let rest = &line[i + "HD(1,GPT,".len()..];
            let j = rest.find(',')?;
            Some(rest[..j].to_ascii_lowercase())
        });

    // 1) File(…) node form
    if let Some(i) = line.find("File(") {
        if let Some(j) = line[i + 5..].find(')') {
            let raw = &line[i + 5..i + 5 + j];
            let norm: String = raw
                .trim_start_matches('\\')
                .chars()
                .map(|c| if c == '\\' { '/' } else { c })
                .collect();
            let norm = norm.trim_matches('/');
            if !norm.is_empty() {
                return Some((gpt, norm.to_string()));
            }
        }
    }
    // 2) bare path after the last HD(…) device node
    let last_hd = line.rfind("HD(")?;
    let close = line[last_hd..].find(')')?;
    let after = line[last_hd + close + 1..].to_string();
    let after = if after.len() > trailing_hex {
        after[..after.len() - trailing_hex].to_string()
    } else {
        String::new()
    };
    let norm: String = after
        .trim()
        .chars()
        .map(|c| if c == '\\' { '/' } else { c })
        .collect();
    let norm = norm.trim_matches('/');
    if norm.is_empty() {
        None
    } else {
        Some((gpt, norm.to_string()))
    }
}

/// Pure: pick the partition for a role (fallback: fstype scan).
pub(crate) fn pick_role<'a>(parts: &'a [InfoPart], role: &str, fallback_fs: &[&str]) -> Option<&'a InfoPart> {
    parts
        .iter()
        .find(|p| p.role == role)
        .or_else(|| parts.iter().find(|p| fallback_fs.iter().any(|fs| p.fstype == *fs)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::restore::model::InfoPart;

    #[test]
    fn nvram_loaders_file_node_form() {
        let text = "BootOrder: 0001,0000\n\
                    Boot0001* fedora    HD(1,10240,512000,5a3a-1b2c-3d4e-5f60-718293a4b5c6)/File(\\EFI\\FEDORA\\GRUBX64.EFI)\n";
        let out = nvram_loaders(text);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].1, "EFI/FEDORA/GRUBX64.EFI");
    }

    #[test]
    fn nvram_loaders_bare_path_with_data_blob() {
        // real efibootmgr -v capture (FELINE): bare path after HD(), plus the
        // trailing hex blob whose byte count the `data:` line gives.
        let text = "BootCurrent: 0005\n\
                    Timeout: 1 seconds\n\
                    BootOrder: 0005,0006\n\
                    Boot0005* Fedora\tHD(1,GPT,378aa539-675b-4631-a021-856a0d12943f,0x800,0x12c000)/\\EFI\\fedora\\shimx64.efi0000424f\n\
                      dp: 04 01 2a 00\n\
                    data: 00 00 42 4f\n\
                    Boot0006* UEFI: SanDisk\tPciRoot(0x0)/Pci(0x1d,0x0)/USB(7,0)/HD(1,MBR,0x959f14d0,0x800,0xf0f000)0000424f\n\
                    data: 00 00 42 4f\n";
        let out = nvram_loaders(text);
        // Boot0006 has no file path after HD() → only Boot0005 counts
        assert_eq!(out.len(), 1, "got: {out:?}");
        assert_eq!(out[0].0.as_deref(), Some("378aa539-675b-4631-a021-856a0d12943f"));
        assert_eq!(out[0].1, "EFI/fedora/shimx64.efi");
    }

    /// Field 2026-12-23 (lab-pc capture): the firmware kept TWO entries for
    /// the SAME loader — `Boot0001* Linux` (bare path) and `Boot000F* UEFI OS`
    /// (backslash-prefixed). Both normalize to one loader; the replay must
    /// emit ONE create per unique (partition, loader), not two identical
    /// efibootmgr blocks.
    #[test]
    fn nvram_loaders_dedups_same_loader() {
        // Real efibootmgr -v shapes: the bare-path entry carries only `dp:`
        // nodes (no `data:` line → no glued blob to strip); the UEFI OS
        // entry glues the trailing hex blob onto the path.
        let text = "BootCurrent: 000D\n\
                    BootOrder: 000F,0001\n\
                    Boot0001* Linux\tHD(1,GPT,223b3fee-d96a-47ab-9a8b-1a022f27f516,0x1000,0x800000)/EFI\\BOOT\\BOOTX64.EFI\n\
                      dp: 04 01 2a 00 / 7f ff 04 00\n\
                    Boot000F* UEFI OS\tHD(1,GPT,223b3fee-d96a-47ab-9a8b-1a022f27f516,0x1000,0x800000)/\\EFI\\BOOT\\BOOTX64.EFI0000424f\n\
                    data: 00 00 42 4f\n";
        let out = nvram_loaders(text);
        assert_eq!(out.len(), 1, "one loader replayed once, got: {out:?}");
        assert_eq!(out[0].0.as_deref(), Some("223b3fee-d96a-47ab-9a8b-1a022f27f516"));
        assert_eq!(out[0].1, "EFI/BOOT/BOOTX64.EFI");
    }

    #[test]
    fn nvram_loaders_ignores_non_boot_lines() {
        let text = "BootOrder: 0001\nBootCurrent: 0001\nTimeout: 0 seconds\n";
        assert!(nvram_loaders(text).is_empty());
    }

    #[test]
    fn pick_role_prefers_role_then_fstype() {
        let parts = vec![
            InfoPart { num: 1, uuid: None, fstype: "vfat".into(), role: "efi".into() },
            InfoPart { num: 2, uuid: None, fstype: "ext4".into(), role: "".into() },
            InfoPart { num: 3, uuid: None, fstype: "btrfs".into(), role: "root".into() },
        ];
        assert_eq!(pick_role(&parts, "efi", &["vfat"]).unwrap().num, 1);
        assert_eq!(pick_role(&parts, "boot", &["ext4", "xfs"]).unwrap().num, 2);
        assert_eq!(pick_role(&parts, "root", &["btrfs"]).unwrap().num, 3);
    }
}
