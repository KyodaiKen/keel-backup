//! twin: restore/gen/tail.rs `bash_nvram` — create-before-drop, ids_before
//! dedup, shared `artifacts::nvram_loaders` parser (cb4a6c4; restore/TWIN.md,
//! pair "f NVRAM replay").
//!
//! Bare-metal stage (f) — EFI NVRAM replay.
//!
//! `--finalize <DISK>` ends with this when the day carries an NVRAM
//! capture (efibootmgr -v text). The restored system's boot loader files
//! are on the provisioned disk, but the firmware's boot entries point at
//! the SOURCE machine's GPT partition UUIDs — on a fresh disk they are
//! dead entries. The replay:
//!
//!   1. parse the captured `efibootmgr -v` text into (GPT-partition-uuid,
//!      loader-path) pairs (`artifacts::nvram_loaders` — pure, field-tested),
//!   2. map each entry's captured GPT UUID to the PROVISIONED disk's
//!      partition (gpt.info.yaml UUID → partition number; fallback: the
//!      ESP partition),
//!   3. for every loader: `efibootmgr -c -d $DISK -p N -l <loader>` —
//!      CREATE FIRST; only after a successful create are stale entries
//!      for the same loader dropped (create-before-drop: a failed create
//!      after the drop bricks the boot — "Reboot and Select proper Boot
//!      device", field report). The live NVRAM is read again per entry
//!      (efibootmgr -v), the description normalized (backslash/tab →
//!      slash/space, lowercased — FAT is case-insensitive) and matched
//!      component-leading so `shim.efi` never matches `myshim.efi`;
//!      trailing hex data blobs (HD form) are tolerated (substring match),
//!   4. ONLY entries that existed BEFORE this replay may be dropped — the
//!      ids are diffed before/after the creates, so the fresh entries are
//!      never deleted by their own loader match,
//!   5. boot order: the captured BootOrder belongs to the source machine's
//!      firmware — replaying it would order unrelated entries. Instead the
//!      entries this replay CREATED go ahead of everything else; any
//!      pre-existing order (other OSes) follows untouched.
//!
//! Best effort by nature (firmware-dependent): no UEFI firmware, no
//! efibootmgr, or a failing create → a WARN, never a hard failure — the
//! ESP layout itself is already restored and the firmware's fallback path
//! \EFI\BOOT\BOOTX64.EFI usually saves the day.

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};

use super::provision::ProvisionSpec;
use crate::restore::artifacts::nvram_loaders;
use crate::restore::model::{capture_rel_of, find_kind, find_method, first_ok_artifact};

/// Pure: one live `efibootmgr -v` Boot entry line → (id, description).
/// The id is the bare hex part (`Boot0008* Limine` → `0008`); the
/// description is everything after it (used for the loader match). Only
/// lines shaped like `BootNNNN` match — `BootOrder:`/`BootCurrent:` never
/// do (BootOrder's ids are not four-hex-digit classes at line start).
pub(crate) fn nvram_entry_line(line: &str) -> Option<(String, String)> {
    let t = line.trim_start();
    let rest = t.strip_prefix("Boot")?;
    let hex: String = rest.chars().take(4).collect();
    if hex.len() != 4 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    // The id may carry the `*` active marker attached (Boot0008*).
    let after = &rest[4..];
    if let Some(r) = after.strip_prefix('*') {
        Some((hex, r.trim_start().to_string()))
    } else if after.starts_with(' ') {
        Some((hex, after.trim_start().to_string()))
    } else {
        None
    }
}

/// Pure: the boot ids present in `efibootmgr` plain output, one per line.
/// Matches `BootNNNN*` / `BootNNNN ` entry lines only — BootOrder:/
/// BootCurrent: never match the four-hex-digit class.
pub(crate) fn nvram_ids(out: &str) -> Vec<String> {
    out.lines().filter_map(lvram_id_of).collect()
}

fn lvram_id_of(line: &str) -> Option<String> {
    let t = line.trim_start();
    let rest = t.strip_prefix("Boot")?;
    let hex: String = rest.chars().take(4).collect();
    if hex.len() == 4 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
        let after = &rest[4..];
        if after.starts_with('*') || after.starts_with(' ') {
            return Some(hex);
        }
    }
    None
}

/// Pure: the boot order after putting the freshly created entries first.
/// `new` = ids created by this replay (capture order); `cur` = the live
/// BootOrder. Pre-existing entries keep their relative order after the
/// new ones; duplicates are dropped.
pub(crate) fn nvram_order_new(new: &[String], cur: &str) -> String {
    let mut out: Vec<String> = new.to_vec();
    for x in cur.split([',', ' ']).map(str::trim).filter(|s| !s.is_empty()) {
        if !out.iter().any(|n| n == x) {
            out.push(x.to_string());
        }
    }
    out.join(",")
}

/// Pure: does a live NVRAM description point at `want` (a normalized
/// loader path like `EFI/LIMINE/LIMINE_X64.EFI`)? The description is
/// normalized the same way (backslash/tab → slash/space, lowercased) and
/// matched component-leading: `/want`, `(want`, ` want`, or a prefix —
/// so `shim.efi` never matches `myshim.efi`, and a trailing hex data blob
/// glued to the path (HD form) is tolerated (substring).
pub(crate) fn desc_matches_loader(desc: &str, want: &str) -> bool {
    let dn = desc.replace('\\', "/").replace('\t', " ").to_lowercase();
    let want = want.to_lowercase();
    dn.contains(&format!("/{}", want))
        || dn.contains(&format!("({}", want))
        || dn.contains(&format!(" {}", want))
        || dn.starts_with(&want)
}

/// The NVRAM capture text of a day, same three-tier lookup as the script
/// generator: (1) keel/3 capture dir (`<cap>/nvram.txt`), (2) keel/2
/// legacy (the method's stream artifact WAS the text), (3) pruned —
/// unpack the packaged artifact offline. `Ok(None)` = no NVRAM capture.
pub(crate) fn load_nvram(day_dir: &Path) -> Result<Option<String>> {
    let mtext = std::fs::read_to_string(day_dir.join("manifest.yaml"))
        .with_context(|| format!("reading {}", day_dir.join("manifest.yaml").display()))?;
    let m: crate::restore::model::MManifest =
        serde_yaml::from_str(&mtext).context("parsing manifest.yaml (not a keel day dir?)")?;
    let efi_entry = find_kind(&m.entries, "efi").or_else(|| {
        find_method(&m.entries, "efi-nvram").map(|(s, _)| s)
    });
    let Some(s) = efi_entry else { return Ok(None) };

    // Tier 1: keel/3 capture dir.
    if let Some(cap) = capture_rel_of(s) {
        let p = day_dir.join(&cap).join("nvram.txt");
        if p.exists() {
            return Ok(Some(std::fs::read_to_string(&p)
                .with_context(|| format!("reading captured NVRAM {}", p.display()))?));
        }
    }
    // Tier 2: keel/2 legacy — the artifact itself was the text.
    if let Some((_, m2)) = find_method(&m.entries, "efi-nvram") {
        if let Some(rel) = &m2.stream_rel {
            let p = day_dir.join(rel);
            if p.exists() {
                return Ok(Some(std::fs::read_to_string(&p)
                    .with_context(|| format!("reading captured NVRAM {}", p.display()))?));
            }
        }
    }
    // Tier 3: pruned capture dir — unpack offline (never borg).
    if let Some((eng, art)) = first_ok_artifact(s) {
        if eng != "borg" {
            let tmp = day_dir.join(format!(".keel-unpack-efi-{}", s.name));
            let _ = std::fs::remove_dir_all(&tmp);
            if crate::restore::artifacts::unpack_artifact(&eng, &day_dir.join(&art), &tmp).is_ok() {
                let out = std::fs::read_to_string(tmp.join("nvram.txt")).ok();
                let _ = std::fs::remove_dir_all(&tmp);
                if out.is_some() {
                    return Ok(out);
                }
            }
        }
    }
    Ok(None)
}

fn efibootmgr(args: &[&str]) -> Option<String> {
    // Kyo 2026-12-23: every command that runs gets a log line.
    let mut argv: Vec<&str> = Vec::with_capacity(args.len() + 1);
    argv.push("efibootmgr");
    argv.extend_from_slice(args);
    crate::runlog::cmd(&argv);
    let out = Command::new("efibootmgr").args(args).output().ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        None
    }
}

/// Map a captured loader's GPT partition UUID to a partition NUMBER of the
/// provisioned disk (gpt.info.yaml UUID → num; fallback: the ESP partition,
/// generator parity `default_efi_part`).
fn loader_part(gpt: &Option<String>, spec: &ProvisionSpec) -> u32 {
    let by_uuid = |u: &str| {
        spec.info
            .partitions
            .iter()
            .find(|p| p.uuid.as_deref().map(|x| x.eq_ignore_ascii_case(u)).unwrap_or(false))
            .map(|p| p.num)
    };
    gpt.as_deref()
        .and_then(by_uuid)
        .or_else(|| {
            spec.info
                .partitions
                .iter()
                .find(|p| p.role == "efi" || p.fstype == "vfat")
                .map(|p| p.num)
        })
        .unwrap_or(1)
}

/// Drop stale live entries pointing at `loader` — ONLY entries that existed
/// before this replay (`ids_before`), create-first guarantee enforced by
/// the caller. Returns the ids dropped (for the log).
fn drop_stale_loader(loader: &str, ids_before: &[String]) -> Vec<String> {
    let Some(out) = efibootmgr(&["-v"]) else { return Vec::new() };
    let mut dropped = Vec::new();
    for line in out.lines() {
        let Some((id, desc)) = nvram_entry_line(line) else { continue };
        if !ids_before.iter().any(|b| *b == id) {
            continue; // created by THIS replay — never dropped
        }
        if desc_matches_loader(&desc, loader) {
            println!("  - dropping stale NVRAM entry Boot{id} (loader: {loader})");
            if efibootmgr(&["-b", &id, "-B"]).is_some() {
                dropped.push(id);
            } else {
                println!("  WARN: could not drop NVRAM entry Boot{id}");
            }
        }
    }
    dropped
}

/// Stage (f): replay the captured NVRAM boot entries onto the running
/// machine's firmware. Best effort — returns `Ok(())` with warnings when
/// nothing could be done (no UEFI, no efibootmgr, empty capture); only a
/// day WITHOUT an NVRAM capture is a clean no-op the caller skips.
pub(crate) fn run_nvram_replay(day_dir: &Path, disk: &Path, spec: &ProvisionSpec, yes: bool) -> Result<()> {
    let Some(nvram) = load_nvram(day_dir)? else {
        println!("  (no EFI NVRAM capture in this day — nothing to replay)");
        return Ok(());
    };
    if !Path::new("/sys/firmware/efi").exists() {
        println!("  (no UEFI firmware — NVRAM replay skipped; the ESP layout itself was restored)");
        return Ok(());
    }
    if Command::new("efibootmgr").arg("-V").output().is_err() {
        println!("  (no efibootmgr — NVRAM replay skipped; the ESP layout itself was restored)");
        return Ok(());
    }

    let loaders = nvram_loaders(&nvram);
    if loaders.is_empty() {
        println!("  (no boot entries found in the capture)");
        return Ok(());
    }

    println!();
    println!("===============================================================");
    println!("  EFI NVRAM replay — best effort, firmware-dependent");
    println!("===============================================================");
    for (gpt, l) in &loaders {
        let part = loader_part(gpt, spec);
        println!("  + create: p{part} -l \"{l}\"{}", gpt.as_deref().map(|g| format!(" (from GPT {g})")).unwrap_or_default());
    }
    println!("  stale entries for the same loaders are dropped AFTER a");
    println!("  successful create (create-before-drop); the captured");
    println!("  BootOrder is NOT replayed — fresh entries go first instead.");
    println!("===============================================================");
    if !yes {
        if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
            anyhow::bail!("--finalize needs a terminal to confirm — re-interactive, or pass --yes");
        }
        use std::io::Write as _;
        print!("Replay NVRAM boot entries? [y/N] ");
        std::io::stdout().flush().ok();
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        if !matches!(line.trim(), "y" | "Y" | "yes") {
            anyhow::bail!("confirmation not given — aborted");
        }
    }

    let disk_s = disk.display().to_string();
    let ids_before: Vec<String> = efibootmgr(&[])
        .map(|o| nvram_ids(&o))
        .unwrap_or_default();

    let mut created_any = false;
    for (gpt, l) in &loaders {
        let part = loader_part(gpt, spec);
        let part_s = part.to_string();
        // CREATE FIRST — only a successful create may drop stale entries.
        // NO --file-dev-path here (field-verified 2026-12-20): that flag
        // creates a locator-less File()-only device path; the firmware
        // cannot resolve it at boot, drops the entry on the next reboot and
        // falls back to \EFI\BOOT. The default form carries the HD(GPT)
        // partition GUID the firmware needs — identical to its own entries.
        let created = efibootmgr(&["-c", "-d", &disk_s, "-p", &part_s, "-l", l]).is_some();
        if created {
            println!("  + boot entry created: {l} (p{part})");
            created_any = true;
            drop_stale_loader(l, &ids_before);
        } else {
            println!("  WARN: could not create a boot entry for {l} — firmware may need the fallback path \\EFI\\BOOT\\BOOTX64.EFI");
        }
    }

    // Boot order: diff the id set before/after the creates — exact, no
    // description-form parsing. The captured BootOrder belongs to the
    // source machine's firmware and is never replayed.
    if created_any {
        let cur = efibootmgr(&[]).unwrap_or_default();
        let ids_now = nvram_ids(&cur);
        let new_ids: Vec<String> = ids_now
            .iter()
            .filter(|x| !ids_before.contains(x))
            .cloned()
            .collect();
        if new_ids.is_empty() {
            println!("  (no boot entries were created — boot order untouched)");
        } else {
            let cur_order = cur
                .lines()
                .find_map(|l| l.strip_prefix("BootOrder:"))
                .unwrap_or("")
                .trim()
                .to_string();
            let order = nvram_order_new(&new_ids, &cur_order);
            let order_s = order.clone();
            match efibootmgr(&["-o", &order_s]) {
                Some(_) => println!("  + boot order: {order} (restored entries first)"),
                None => println!("  WARN: could not set boot order ({order})"),
            }
        }
    } else {
        println!("  (no boot entries were created — boot order untouched)");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_line_parses_boot_ids() {
        assert_eq!(
            nvram_entry_line("Boot0008* UEFI OS\tHD(1,GPT,...)").unwrap().0,
            "0008"
        );
        assert_eq!(
            nvram_entry_line("Boot0000* Limine\tHD(1,GPT,...)").unwrap().0,
            "0000"
        );
        // BootOrder:/BootCurrent: never match.
        assert!(nvram_entry_line("BootOrder: 0008,0000").is_none());
        assert!(nvram_entry_line("BootCurrent: 0008").is_none());
        assert!(nvram_entry_line("Timeout: 1 seconds").is_none());
        // No space/star after the id → not an entry line.
        assert!(nvram_entry_line("Boot0008X foo").is_none());
    }

    #[test]
    fn ids_extracts_entry_ids_only() {
        let out = "BootCurrent: 0005\nTimeout: 1 seconds\nBootOrder: 0005,0006\nBoot0005* Fedora\tHD(...)\nBoot0006* UEFI: SanDisk\tPciRoot(...)\n";
        assert_eq!(nvram_ids(out), vec!["0005".to_string(), "0006".to_string()]);
    }

    #[test]
    fn order_puts_new_first_keeps_old_relative() {
        let got = nvram_order_new(&["0009".to_string(), "000a".to_string()], "0005,0009,0006");
        assert_eq!(got, "0009,000a,0005,0006");
        // Nothing new → unchanged.
        assert_eq!(nvram_order_new(&[], "0005,0006"), "0005,0006");
    }

    #[test]
    fn desc_match_is_component_leading() {
        // File() node form.
        assert!(desc_matches_loader(
            r#"File(\EFI\FEDORA\GRUBX64.EFI)"#,
            "EFI/FEDORA/GRUBX64.EFI"
        ));
        // Bare HD form with trailing hex blob.
        assert!(desc_matches_loader(
            r#"HD(1,GPT,uuid)/\EFI\fedora\shimx64.efi0000424f"#,
            "EFI/fedora/shimx64.efi"
        ));
        // Abbreviated File() (efibootmgr --file-dev-path form).
        assert!(desc_matches_loader(r#"EFI\BOOT\BOOTX64.EFI"#, "EFI/BOOT/BOOTX64.EFI"));
        // Component boundary: shim.efi must NOT match myshim.efi.
        assert!(!desc_matches_loader(r#"File(\EFI\myshim.efi)"#, "shim.efi"));
        // Case-insensitive (FAT).
        assert!(desc_matches_loader(r#"File(\EFI\limine\limine_x64.efi)"#, "EFI/LIMINE/LIMINE_X64.EFI"));
    }

    #[test]
    fn loader_part_maps_gpt_uuid_then_falls_back() {
        use crate::restore::model::{InfoPart, PartitionInfo};
        let spec = ProvisionSpec {
            layout: String::new(),
            info: PartitionInfo {
                disk: "/dev/loop0".into(),
                size_bytes: None,
                partitions: vec![
                    InfoPart { num: 1, uuid: Some("71DD-7353".into()), fstype: "vfat".into(), role: "efi".into() },
                    InfoPart { num: 2, uuid: Some("d8ed24d6".into()), fstype: "btrfs".into(), role: "root".into() },
                ],
            },
            mkfs: vec![],
            subvols: vec![],
        };
        // Known GPT UUID → its partition.
        assert_eq!(loader_part(&Some("71dd-7353".into()), &spec), 1);
        // Unknown UUID → ESP fallback.
        assert_eq!(loader_part(&Some("deadbeef".into()), &spec), 1);
        // No UUID at all → ESP fallback.
        assert_eq!(loader_part(&None, &spec), 1);
    }
}
