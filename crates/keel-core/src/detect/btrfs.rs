//! btrfs topology probing: members, RAID level, label, member serials.
//! Best-effort and root-free: parse `btrfs filesystem show/df` + sysfs.

/// Parse `btrfs filesystem show` output into member device paths.
///
/// Member lines look like `devid    1 size 0 used 0 path /dev/nvme0n1 MISSING`
/// — `path` is a mid-line token, so scan for it and take the following token.
pub(crate) fn btrfs_members_from_show(out: &str) -> Vec<String> {
    out.lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let mut dev = None;
            while let Some(tok) = it.next() {
                if tok == "path" {
                    dev = it.next();
                    break;
                }
            }
            dev.filter(|d| d.starts_with("/dev/")).map(|d| d.to_string())
        })
        .collect()
}

/// Parse `btrfs filesystem df` output into (data_raid, meta_raid).
pub(crate) fn btrfs_raid_from_df(out: &str) -> (Option<String>, Option<String>) {
    let mut data = None;
    let mut meta = None;
    for l in out.lines() {
        let t = l.trim();
        if let Some(rest) = t.strip_prefix("Data,") {
            data = Some(raid_token(rest));
        } else if let Some(rest) = t.strip_prefix("Metadata,") {
            meta = Some(raid_token(rest));
        }
    }
    (data, meta)
}

/// ` RAID0:` → `raid0`, ` single:` → `single`.
fn raid_token(rest: &str) -> String {
    rest.trim()
        .split(':')
        .next()
        .unwrap_or("")
        .trim()
        .to_lowercase()
}

/// Parse the `Label: '…'` value from `btrfs filesystem show` output.
pub(crate) fn btrfs_label_from_show(out: &str) -> Option<String> {
    for l in out.lines() {
        let t = l.trim();
        if let Some(rest) = t.strip_prefix("Label:") {
            let rest = rest.trim();
            if let Some(start) = rest.find('\'') {
                let after = &rest[start + 1..];
                if let Some(end) = after.find('\'') {
                    return Some(after[..end].to_string());
                }
            }
            return rest.split_whitespace().next().map(|s| s.to_string());
        }
    }
    None
}

/// Vendor serial of a block device via sysfs (world-readable).
pub(crate) fn member_serial(device: &str) -> Option<String> {
    let name = device.strip_prefix("/dev/")?;
    let p = format!("/sys/block/{name}/device/serial");
    std::fs::read_to_string(&p)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// stdout of a command as a String (empty on error) — for best-effort
/// topology probing.
pub(crate) fn stdout_of(prog: &str, args: &[&str]) -> String {
    std::process::Command::new(prog)
        .args(args)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default()
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn btrfs_members_from_show_two_devices() {
        let out = "Label: 'Data'  uuid: 4e9169ee-0de2-4cb8-bab9-a1b109ea26cc\n\
                   \tTotal devices 2 FS bytes used 106.98GiB\n\
                   \tdevid    1 size 0 used 0 path /dev/nvme0n1 MISSING\n\
                   \tdevid    2 size 0 used 0 path /dev/nvme2n1 MISSING\n";
        assert_eq!(btrfs_members_from_show(out), vec!["/dev/nvme0n1", "/dev/nvme2n1"]);
    }

    #[test]
    fn btrfs_members_from_show_single_device() {
        let out = "Label: ''  uuid: c9128c9a-51e9-42fd-aaaa-7874cff6d0f3\n\
                   \tTotal devices 1\n\
                   \tdevid    1 size 931G used 215G path /dev/nvme1n1p3\n";
        assert_eq!(btrfs_members_from_show(out), vec!["/dev/nvme1n1p3"]);
    }

    #[test]
    fn btrfs_raid_from_df_raid0() {
        let out = "Data, RAID0: total=112.00GiB, used=106.79GiB\n\
                   System, RAID1: total=32.00MiB, used=16.00KiB\n\
                   Metadata, RAID1: total=1.00GiB, used=192.95MiB\n";
        let (data, meta) = btrfs_raid_from_df(out);
        assert_eq!(data, Some("raid0".into()));
        assert_eq!(meta, Some("raid1".into()));
    }

    #[test]
    fn btrfs_raid_from_df_single_dup() {
        let out = "Data, single: total=215.00GiB, used=208.43GiB\n\
                   System, DUP: total=32.00MiB, used=48.00KiB\n\
                   Metadata, DUP: total=2.00GiB, used=1.48GiB\n";
        let (data, meta) = btrfs_raid_from_df(out);
        assert_eq!(data, Some("single".into()));
        assert_eq!(meta, Some("dup".into()));
    }

    #[test]
    fn btrfs_label_from_show_quoted_and_empty() {
        assert_eq!(btrfs_label_from_show("Label: 'Data'  uuid: x\n"), Some("Data".into()));
        assert_eq!(btrfs_label_from_show("Label: ''  uuid: x\n"), Some("".into()));
        assert_eq!(btrfs_label_from_show("uuid: x\n"), None);
    }
}
