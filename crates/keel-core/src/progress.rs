//! Progress + ETA math for backup streams — the pure core of the progress bar.
//!
//! A backup stream reports `(done_bytes, total_bytes)` as it runs. When the
//! total is known (a preflight size estimate) the bar is **finite** and can
//! show bytes/total, a percentage, and an ETA. When the total is unknown the
//! bar falls back to **count-up** (raw bytes streamed, no percentage/ETA).
//!
//! Everything here is pure arithmetic + formatting over `(done, total,
//! elapsed)` so it is fully unit-testable without a live backup; wiring it to
//! indicatif and to the preflight estimator is the follow-up increment.

use std::time::{Duration, Instant};

/// How a progress bar should render, given whether its total is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BarMode {
    /// Known total — render bytes/total, percentage, and ETA.
    Finite(u64),
    /// Unknown total — count up (raw bytes streamed); no percentage/ETA.
    CountUp,
}

/// Percentage complete in `0.0..=100.0`, or `None` when the total is unknown
/// (zero). `done` above `total` clamps to 100.0 (streams can momentarily
/// overshoot an estimate).
pub fn pct(done: u64, total: u64) -> Option<f64> {
    if total == 0 {
        return None;
    }
    let p = (done as f64 / total as f64) * 100.0;
    Some(p.clamp(0.0, 100.0))
}

/// ETA from a start-of-run rate estimate: `remaining / (done / elapsed)`.
///
/// Returns `None` when the total is unknown, nothing has been done yet, or no
/// time has elapsed (rate undefined). Uses the average rate since the run
/// started, which is stable enough for a first-cut ETA.
pub fn eta(done: u64, total: u64, elapsed: Duration) -> Option<Duration> {
    if total == 0 || done == 0 || elapsed.is_zero() {
        return None;
    }
    let rate = done as f64 / elapsed.as_secs_f64(); // bytes/sec
    if rate <= 0.0 {
        return None;
    }
    let remaining = total.saturating_sub(done);
    Some(Duration::from_secs_f64(remaining as f64 / rate))
}

/// Human-readable duration: `2h 5m`, `4m 5s`, `45s`.
pub fn fmt_duration(d: Duration) -> String {
    let secs = d.as_secs();
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}h {m}m")
    } else if m > 0 {
        format!("{m}m {s}s")
    } else {
        format!("{s}s")
    }
}

/// One stream's progress at an instant: render mode + percentage + ETA.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StreamProgress {
    pub(crate) mode: BarMode,
    pub pct: Option<f64>,
    pub eta: Option<Duration>,
}

/// Snapshot a stream's progress from `(done, total_estimate, start)`.
///
/// A zero/absent estimate yields [`BarMode::CountUp`] with no percentage or
/// ETA; a positive estimate yields [`BarMode::Finite`] with both.
pub fn snapshot(done: u64, total: Option<u64>, start: Instant) -> StreamProgress {
    snapshot_inner(done, total, start.elapsed())
}

/// Same as [`snapshot`], with the elapsed time supplied (testability).
fn snapshot_inner(done: u64, total: Option<u64>, elapsed: Duration) -> StreamProgress {
    match total {
        Some(t) if t > 0 => StreamProgress {
            mode: BarMode::Finite(t),
            pct: pct(done, t),
            eta: eta(done, t, elapsed),
        },
        _ => StreamProgress {
            mode: BarMode::CountUp,
            pct: None,
            eta: None,
        },
    }
}

/// Text progress bar: 8-level partial-block fill (indicatif-style,
/// cosmetic C#1: `▏▎▍▌▋▊▉█`), `width` characters wide. The empty track is
/// SPACES (field-test [m:3784]): renderers paint a dark-grey BACKGROUND
/// behind them (TUI span `bg(DarkGray)` / CLI ANSI `\x1b[100m`), so the
/// fill glyphs sit on a grey track without a black gap — the old `░` fg
/// half-tone clashed with the finer ramp characters.
///
/// `None` (unknown total — or a source with no live progress signal, like
/// squashfs/borg) renders all-`▒` indeterminate. Percentage clamps, so an
/// overshooting stream never paints past the end. Resolution is eighths of
/// a cell, so a 40-cell bar moves in 1.25%-steps instead of 2.5%.
pub fn bar_glyphs(pct: Option<f64>, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    // Eighth-of-a-cell fill ramp: index = filled eighths (1..=8 → █ at 8);
    // index 0 = empty track (spaces — the renderer's background shows).
    const RAMP: [char; 9] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉', '█'];
    match pct {
        None => "▒".repeat(width),
        Some(p) => {
            let p = p.clamp(0.0, 100.0);
            // Total fill in eighths of a cell.
            let units = (p / 100.0) * width as f64 * 8.0;
            let full = (units / 8.0).floor() as usize; // whole cells filled
            let rem = (units - full as f64 * 8.0).round() as usize; // partial cell
            let mut s = String::with_capacity(width * 3);
            for i in 0..width {
                if i < full {
                    s.push(RAMP[8]);
                } else if i == full && rem > 0 {
                    s.push(RAMP[rem.min(8)]);
                } else {
                    s.push(RAMP[0]);
                }
            }
            s
        }
    }
}

/// CLI twin of the TUI bar (field-test [m:3784]): the same glyphs wrapped in
/// ANSI — green foreground fill on a dark-grey background track (SGR 32 =
/// green fg, 100 = bright-black/dark-grey bg). indicatif measures `{msg}`
/// width with `console::measure_text_width`, which strips ANSI escapes first,
/// so embedding this in a progress message is width-safe.
pub(crate) fn ansi_bar(pct: Option<f64>, width: usize) -> String {
    let glyphs = bar_glyphs(pct, width);
    if glyphs.is_empty() {
        return glyphs;
    }
    format!("\x1b[32;100m{glyphs}\x1b[0m")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pct_basic_and_clamp() {
        assert_eq!(pct(50, 100), Some(50.0));
        assert_eq!(pct(0, 100), Some(0.0));
        assert_eq!(pct(100, 100), Some(100.0));
        assert_eq!(pct(150, 100), Some(100.0)); // overshoot clamps
        assert_eq!(pct(50, 0), None); // unknown total
    }

    #[test]
    fn eta_none_when_unknown_or_no_progress() {
        let d = Duration::from_secs(10);
        assert_eq!(eta(0, 100, d), None); // nothing done → no rate
        assert_eq!(eta(50, 0, d), None); // unknown total
        assert_eq!(eta(50, 100, Duration::ZERO), None); // no elapsed
    }

    #[test]
    fn eta_rate_based() {
        // 50 bytes in 10s → 5 B/s; 50 bytes remaining → 10s ETA.
        let e = eta(50, 100, Duration::from_secs(10)).unwrap();
        assert!((e.as_secs_f64() - 10.0).abs() < 0.001);
        // Nearly done → ETA near zero.
        let e2 = eta(99, 100, Duration::from_secs(10)).unwrap();
        assert!(e2.as_secs_f64() < 0.2);
    }

    #[test]
    fn eta_zero_when_done_meets_total() {
        let e = eta(100, 100, Duration::from_secs(10)).unwrap();
        assert_eq!(e, Duration::ZERO);
    }

    #[test]
    fn fmt_duration_units() {
        assert_eq!(fmt_duration(Duration::from_secs(45)), "45s");
        assert_eq!(fmt_duration(Duration::from_secs(60)), "1m 0s");
        assert_eq!(fmt_duration(Duration::from_secs(245)), "4m 5s");
        assert_eq!(fmt_duration(Duration::from_secs(3600 + 300)), "1h 5m");
        assert_eq!(fmt_duration(Duration::from_secs(7325)), "2h 2m");
    }

    #[test]
    fn snapshot_finite_vs_countup() {
        let start = Instant::now();
        // Known total → finite, with pct + eta.
        std::thread::sleep(Duration::from_millis(5));
        let f = snapshot(50, Some(100), start);
        assert_eq!(f.mode, BarMode::Finite(100));
        assert!(f.pct.unwrap() > 0.0);

        // Unknown / zero total → count-up, no pct/eta.
        let c = snapshot(50, None, start);
        assert_eq!(c.mode, BarMode::CountUp);
        assert_eq!(c.pct, None);
        assert_eq!(c.eta, None);
        let z = snapshot(50, Some(0), start);
        assert_eq!(z.mode, BarMode::CountUp);
    }

    #[test]
    fn bar_glyphs_fill_empty_and_indeterminate() {
        assert_eq!(bar_glyphs(None, 10), "▒▒▒▒▒▒▒▒▒▒");
        // empty track = spaces (the renderer paints the dark-grey bg behind)
        assert_eq!(bar_glyphs(Some(0.0), 10), "          ");
        assert_eq!(bar_glyphs(Some(50.0), 10), "█████     ");
        assert_eq!(bar_glyphs(Some(100.0), 10), "██████████");
        // overshoot clamps — never paints past the end
        assert_eq!(bar_glyphs(Some(150.0), 4), "████");
        // rounding: 49.5% of 10 = 4.95 cells → fifth cell 95% full rounds
        // to a full █ (C#1 eighth-resolution)
        assert_eq!(bar_glyphs(Some(49.5), 10), "█████     ");
        // 44.4% of 10 = 4.44 cells → 4 full + ▌ (4/8 of the fifth)
        assert_eq!(bar_glyphs(Some(44.4), 10), "████▌     ");
        assert_eq!(bar_glyphs(Some(50.0), 0), "");
    }

    #[test]
    fn bar_glyphs_eighth_resolution() {
        // 12.5% of 8 cells = exactly 1 full cell
        assert_eq!(bar_glyphs(Some(12.5), 8), "█       ");
        // 6.25% of 8 cells = ▌ (4/8) in the first cell
        assert_eq!(bar_glyphs(Some(6.25), 8), "▌       ");
        // every ramp level renders distinctly (C#1: 8 fill levels + empty)
        let mut seen = std::collections::HashSet::new();
        for i in 0..=8 {
            let p = (i as f64 / 8.0) * 100.0 / 8.0; // one-eighth-cell steps on width 8
            let g = bar_glyphs(Some(p), 8);
            seen.insert(g);
        }
        assert_eq!(seen.len(), 9, "ramp levels must be distinct");
        // negative/overshoot clamp on both ends
        assert_eq!(bar_glyphs(Some(-5.0), 4), "    ");
        assert_eq!(bar_glyphs(Some(105.0), 4), "████");
    }

    #[test]
    fn ansi_bar_wraps_glyphs_in_sgr() {
        // green fg (32) + dark-grey bg (100), reset after the glyphs
        assert_eq!(
            ansi_bar(Some(100.0), 3),
            "\x1b[32;100m███\x1b[0m"
        );
        assert_eq!(
            ansi_bar(None, 2),
            "\x1b[32;100m▒▒\x1b[0m"
        );
        // width 0 → empty (no stray escape codes)
        assert_eq!(ansi_bar(Some(50.0), 0), "");
        // the inner glyphs match bar_glyphs exactly
        let inner = ansi_bar(Some(44.4), 10);
        assert!(inner.starts_with("\x1b[32;100m") && inner.ends_with("\x1b[0m"));
        assert_eq!(
            &inner["\x1b[32;100m".len()..inner.len() - "\x1b[0m".len()],
            bar_glyphs(Some(44.4), 10)
        );
    }
}
