//! Snapshot/stream naming and UTC timestamp helpers.

use std::path::Path;

/// Sanitize a source path into a snapshot/stream name.
/// `/` → `rootfs`, `/home` → `home`, `/var/lib/portables` → `var_lib_portables`.
pub(crate) fn name_for(source: &Path) -> String {
    let s = source.to_string_lossy();
    if s == "/" {
        return "rootfs".into();
    }
    s.trim_start_matches('/').replace('/', "_")
}

/// Timestamp suffix for snapshots: UTC `YYYY-MM-DD-HH-MM-SS`.
pub fn ts_utc() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (y, mo, d, h, mi, s) = civil(secs);
    format!("{y:04}-{mo:02}-{d:02}-{h:02}-{mi:02}-{s:02}")
}

/// UTC date `YYYY-MM-DD` from unix seconds (civil_from_days).
pub(crate) fn date_utc(secs: i64) -> String {
    let (y, mo, d, _, _, _) = civil(secs);
    format!("{y:04}-{mo:02}-{d:02}")
}

/// Local calendar date `YYYY-MM-DD` — the "today" a human means when they
/// look at backups (a run at 00:30 local time belongs to the new day, not
/// the old UTC one). Asks the system `date` (coreutils), which honors the
/// local timezone; falls back to UTC when it is unavailable.
pub(crate) fn date_local() -> String {
    std::process::Command::new("date")
        .arg("+%F")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| s.len() == 10 && s.chars().filter(|c| *c == '-').count() == 2)
        .unwrap_or_else(|| {
            let secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            date_utc(secs)
        })
}

pub(crate) fn civil(secs: i64) -> (i64, i64, i64, i64, i64, i64) {
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let h = rem / 3600;
    let mi = (rem % 3600) / 60;
    let s = rem % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d, h, mi, s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(name_for(Path::new("/")), "rootfs");
        assert_eq!(name_for(Path::new("/home")), "home");
        assert_eq!(name_for(Path::new("/var/lib/portables")), "var_lib_portables");
    }

    #[test]
    fn civil_date() {
        // 1970-01-01 00:00:00 UTC
        assert_eq!(civil(0), (1970, 1, 1, 0, 0, 0));
        // 2026-01-01 00:00:00 UTC = 20454 days
        assert_eq!(civil(20454 * 86400), (2026, 1, 1, 0, 0, 0));
        // 2026-01-01 13:45:07 UTC
        assert_eq!(civil(20454 * 86400 + 13 * 3600 + 45 * 60 + 7), (2026, 1, 1, 13, 45, 7));
    }

    #[test]
    fn date_local_format() {
        let d = date_local();
        assert_eq!(d.len(), 10, "YYYY-MM-DD, got {d}");
        assert_eq!(d.chars().filter(|c| *c == '-').count(), 2);
        let y: i64 = d[..4].parse().unwrap();
        assert!((2024..2035).contains(&y), "sane year, got {d}");
    }
}
