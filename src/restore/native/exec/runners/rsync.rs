//! The rsync transport: [`run_rsync_into`] (two-pass: full, then no-xattrs
//! fallback), rsync_pass, parse_rsync_progress. Split out of the monolithic
//! runners.rs (refactor phase 1, 2026-12-25).

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};
use indicatif::{ProgressBar, ProgressStyle};

use super::progress::{LineProgress, TICKS};
use super::{Step, StepEvents};

/// twin: `keel_sq_mount_rsync`'s rsync leg + gen/aux.rs rsync blocks —
/// restore/TWIN.md, pair "d · rsync leg".
///
/// `rsync -aHAX --numeric-ids --no-i-r --whole-file --info=progress2 <mnt>/ <target>/` with a
/// byte-counted bar fed from rsync's own progress lines. The mount point is
/// read-only, so the restore only ADDS files — no --delete. On failure the
/// pass repeats WITHOUT `-X` (xattr failure — e.g. a live env whose kernel
/// has no SELinux LSM: security.selinux → EOPNOTSUPP, Kyo field report
/// 2026-12-17 — must not abort the restore; the first pass copied the data,
/// the retry is quick and only drops labels).
pub(super) fn run_rsync_into(step: &Step, mnt: &Path, bar: &ProgressBar, ev: Option<&StepEvents>) -> Result<u64> {
    let finite = step.raw_total.filter(|t| *t > 0);
    bar.set_style(
        ProgressStyle::with_template(match finite {
            Some(_) => "{spinner} {msg}  |  {bytes} / {total}  ETA {eta}  →  {prefix}",
            None => "{spinner} {msg}  |  {bytes} copied  →  {prefix}",
        })
        .unwrap()
        .tick_chars(TICKS),
    );
    bar.set_message(format!("restoring {} (squashfs)", step.name));
    bar.set_prefix(step.target.display().to_string());
    if let Some(t) = finite {
        bar.set_length(t);
    }

    let src = format!("{}/", mnt.display());
    let dst = format!("{}/", step.target.display());
    // --whole-file: the source is a read-only mount and this is a local
    // copy — the delta algorithm has nothing to gain, so skip its checksum
    // negotiation and copy whole files (Kyo 2026-12-18).
    let full = ["-aHAX", "--numeric-ids", "--no-i-r", "--whole-file", "--info=progress2"];
    // --no-i-r builds the full file list before the first byte moves; that
    // pause can look like a hang (Kyo field report 2026-12-17) — say what
    // is happening while the bar shows no progress yet.
    bar.set_message(format!("building restore index for {} …", step.name));
    // Piped stdout (TUI child) draws no bar — LineProgress emits throttled
    // text lines fed from rsync's own --info=progress2 bytes (b1), or JSON
    // Progress events when attached (incr. 2).
    let mut lp = LineProgress::bytes(&step.name, "squashfs", finite);
    if let Some(e) = ev {
        lp = lp.with_events(e);
    }
    let (ok1, _err1, n1) = rsync_pass(bar, &mut lp, &src, &dst, &full)?;
    bar.set_message(format!("restoring {} (squashfs)", step.name));
    if ok1 {
        lp.finish(Some(n1));
        return Ok(n1);
    }
    eprintln!(
        "  note: rsync failed — retrying WITHOUT extended attributes (filesystem may not support SELinux labels; first-boot relabel will fix the root)"
    );
    let nox = ["-aHA", "--numeric-ids", "--no-i-r", "--whole-file", "--info=progress2"];
    let (ok2, err2, n2) = rsync_pass(bar, &mut lp, &src, &dst, &nox)?;
    if !ok2 {
        bail!("`rsync` from the mounted image failed: {err2}");
    }
    // The failed first pass still moved n1 bytes — the run total counts both.
    lp.finish(Some(n1 + n2));
    Ok(n1 + n2)
}

/// One rsync pass; drains the progress lines into the bar (and the piped
/// text lines). Returns (success, last error line seen on stderr, bytes
/// transferred — rsync's progress2 field 0 of the last update).
fn rsync_pass(
    bar: &ProgressBar,
    lp: &mut LineProgress,
    src: &str,
    dst: &str,
    args: &[&str],
) -> Result<(bool, String, u64)> {
    // --no-i-r: build the full file list BEFORE copying, so the progress2
    // total is known up front and the percentage never goes backwards (Kyo
    // field report 2026-12-17: incremental recursion discovers files
    // mid-copy → % fluctuates/drops).
    // Kyo 2026-12-23: every command that runs gets a log line.
    {
        let mut argv: Vec<&str> = vec!["rsync"];
        argv.extend_from_slice(args);
        argv.push(src);
        argv.push(dst);
        crate::runlog::cmd(&argv);
    }
    let mut rs = Command::new("rsync")
        .args(args)
        .arg(src)
        .arg(dst)
        // `--info=progress2` writes \r-separated updates to STDOUT (rsync
        // 3.5.2 verified on lab-pc 2026-12-19); real errors go to stderr.
        // BOTH pipes must be drained concurrently — a null'd stdout both
        // loses all progress and hides rsync's real error output, and an
        // unread pipe deadlocks the child once its buffer fills.
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn rsync")?;
    // stderr drained in parallel (concurrent-drain rule: pipes-after-wait
    // deadlocks); kept as text for the failure message.
    let err_h = rs.stderr.take().expect("stderr piped");
    let err_task = std::thread::spawn(move || {
        let mut err_h = err_h;
        let mut s = String::new();
        let _ = err_h.read_to_string(&mut s);
        s
    });
    let out_h = rs.stdout.take().expect("stdout piped");
    let mut reader = std::io::BufReader::new(out_h);
    let mut chunk: Vec<u8> = Vec::new();
    let mut buf = [0u8; 8192];
    let mut last_n: u64 = 0;
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                for &b in &buf[..n] {
                    if b == b'\r' || b == b'\n' {
                        // progress2 repaints one line with \r — split on
                        // BOTH so every repaint is a parseable update.
                        if let Ok(s) = std::str::from_utf8(&chunk) {
                            if let Some(pos) = parse_rsync_progress(s) {
                                bar.set_position(pos);
                                lp.tick(pos);
                                last_n = pos;
                            }
                        }
                        chunk.clear();
                    } else {
                        chunk.push(b);
                    }
                }
            }
            Err(_) => break,
        }
    }
    if !chunk.is_empty() {
        if let Ok(s) = std::str::from_utf8(&chunk) {
            if let Some(pos) = parse_rsync_progress(s) {
                bar.set_position(pos);
                lp.tick(pos);
                last_n = pos;
            }
        }
    }
    let st = rs.wait().context("waiting for rsync")?;
    let err_text = err_task.join().unwrap_or_default();
    let last_err = err_text
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_string();
    let err = if st.success() {
        String::new()
    } else if last_err.is_empty() {
        format!("exit {}", st.code().map(|c| c.to_string()).unwrap_or_default())
    } else {
        last_err
    };
    Ok((st.success(), err, last_n))
}

/// Parse rsync's `--info=progress2` update → the transferred-bytes field
/// (field 0). Grouping is LOCALE-dependent: en `8,388,608B`, de
/// `314.572.800B` (dot-grouped; the rate field then flips to comma
/// decimals — irrelevant, only field 0 is parsed). Byte counts are never
/// fractional, so stripping every `.`/`,` separator is unambiguous.
/// Non-progress chunks (blank) carry no leading number.
fn parse_rsync_progress(line: &str) -> Option<u64> {
    let t = line.trim();
    if t.is_empty() {
        return None;
    }
    let first = t.split_whitespace().next()?;
    let digits: String = first
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == ',' || *c == '.')
        .collect();
    if digits.is_empty() {
        return None;
    }
    let rest = &first[digits.len()..];
    // optional unit suffix (B / KB / MB / GB / TB, i-variants tolerated)
    let mult: u64 = match rest.trim_end_matches(|c: char| !c.is_ascii_alphabetic()).to_ascii_uppercase().as_str() {
        "" | "B" => 1,
        "K" | "KB" | "KIB" => 1024,
        "M" | "MB" | "MIB" => 1024 * 1024,
        "G" | "GB" | "GIB" => 1024 * 1024 * 1024,
        "T" | "TB" | "TIB" => 1024u64.pow(4),
        _ => return None,
    };
    let n: u64 = digits.chars().filter(|c| c.is_ascii_digit()).collect::<String>().parse().ok()?;
    n.checked_mul(mult)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rsync_progress_lines_parse() {
        // real rsync 3.5.2 --info=progress2 shapes (comma-grouped, B suffix)
        assert_eq!(parse_rsync_progress("            3B 100%       0B/s    0:00:00"), Some(3));
        assert_eq!(parse_rsync_progress("      32,768B   0%       0B/s    0:00:00"), Some(32768));
        assert_eq!(parse_rsync_progress("      8,388,608B 100%   1.67GB/s    0:00:00 (xfr#1, to-chk=0/1)"), Some(8388608));
        // de locale (lab-pc, rsync 3.5.2): dot-grouped bytes, comma-decimal rate
        assert_eq!(
            parse_rsync_progress("    314.572.800B 100%   1,36GB/s    0:00:00 (xfr#1, to-chk=0/2)"),
            Some(314_572_800)
        );
        assert_eq!(parse_rsync_progress("      32.768B   0%       0B/s    0:00:00"), Some(32768));
        // unit-suffix tolerance (defensive; current rsync only emits B)
        assert_eq!(parse_rsync_progress("    123,456B  42%   1.20MB/s    0:00:03"), Some(123456));
        assert_eq!(parse_rsync_progress("          0B   0%       0B/s    0:00:00 (xfr#0, to-chk=1/4)"), Some(0));
        // non-progress lines carry no leading number+unit
        assert_eq!(parse_rsync_progress("rsync error: some files/attrs were not transferred"), None);
        assert_eq!(parse_rsync_progress(""), None);
        assert_eq!(parse_rsync_progress("   "), None);
    }

}
