//! Piped-progress machinery: the TICKS spinner frames, [`LineProgress`] —
//! the throttled plain-text ▸ line emitter for piped stdout (b1, Kyo
//! 2026-12-19: event-tick vs text-tick cadences; JSON-event mode) — and
//! [`fmt_tick`]. Split out of the monolithic runners.rs (refactor phase 1,
//! 2026-12-25).

use std::io::IsTerminal as _;
use std::time::{Duration, Instant};

use super::StepEvents;
use crate::plan::{emit, EventArc, RunEvent};

/// Spinner frames, same set as `cmd_run`'s bars.
pub(super) const TICKS: &str = "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏";

/// b1 (Kyo 2026-12-19): when stdout is a PIPE — the TUI's restore child,
/// CI, `| tee` — indicatif draws NOTHING, so the run looks frozen until the
/// ✔/✘ status line lands minutes later. These helpers emit throttled
/// plain-text progress lines instead (the TUI log panel streams them; the
/// ▸ prefix gets cyan via `style_restore_line`). On a TTY every method is a
/// no-op — the bars keep drawing as before.
pub(super) struct LineProgress {
    piped: bool,
    label: String,
    total: Option<u64>,
    start: Instant,
    last: Option<Instant>,
    interval: Duration,
    /// Kyo 2026-12-19: the EVENT ticks run at a separate (fast) cadence —
    /// capture parity means the TUI bars move like the capture bars (~100
    /// ms), while the ▸ TEXT lines stay at the slow cadence (a text line
    /// per 100 ms would drown the log). Two instants, two intervals.
    last_ev: Option<Instant>,
    ev_interval: Duration,
    /// Increment 2 (Kyo 2026-12-19): JSON event emitter — when Some, ticks
    /// become `RunEvent::Progress`/`Note` on the sink (the TUI draws bars,
    /// capture parity) and NO text lines print (stdout stays JSON-clean).
    events: Option<(EventArc, usize)>,
}

/// Kyo 2026-12-19: event-tick cadence — "make it like when capturing
/// (100ms)". The runners' poll loop sleeps 120 ms, so this is the
/// effective rate (poll-bound), matching the capture side.
const EV_TICK: Duration = Duration::from_millis(100);

/// Text-line cadence (▸ lines in piped non-event mode — keep slow).
const TEXT_TICK: Duration = Duration::from_secs(2);

impl LineProgress {
    /// Byte-counted shape (tar/btrfs/rsync): `total` = the source's stream
    /// size when known, else the line counts up.
    pub(super) fn bytes(name: &str, engine: &str, total: Option<u64>) -> Self {
        Self::with_interval(
            format!("{name} ({engine})"),
            total,
            !std::io::stdout().is_terminal(),
            TEXT_TICK,
        )
    }
    /// Text shape (borg): the tick carries borg's own progress line — no
    /// byte counter exists on that side.
    pub(super) fn text(name: &str, engine: &str) -> Self {
        Self::with_interval(
            format!("{name} ({engine})"),
            None,
            !std::io::stdout().is_terminal(),
            TEXT_TICK,
        )
    }
    fn with_interval(label: String, total: Option<u64>, piped: bool, interval: Duration) -> Self {
        LineProgress {
            piped,
            label,
            total,
            start: Instant::now(),
            last: None,
            interval,
            last_ev: None,
            ev_interval: EV_TICK,
            events: None,
        }
    }
    /// Attach the JSON event emitter (increment 2): ticks become
    /// `RunEvent::Progress`/`Note` on the sink instead of ▸ text lines.
    pub(super) fn with_events(mut self, ev: &StepEvents) -> Self {
        self.events = Some((ev.sink.clone(), ev.idx));
        self
    }
    /// Throttled byte tick (call from the runner's poll loop). Event ticks
    /// run at [`EV_TICK`] (100 ms — capture parity, Kyo 2026-12-19); text
    /// ticks at the slow cadence (log spam guard).
    pub(super) fn tick(&mut self, raw: u64) {
        if self.events.is_some() {
            if !self.allow_ev() {
                return;
            }
            if let Some((sink, idx)) = &self.events {
                emit(sink, &RunEvent::Progress { idx: *idx, raw, written: raw });
            }
            return;
        }
        if !self.allow() {
            return;
        }
        if !self.piped {
            return;
        }
        let line = fmt_tick(raw, self.total, self.start.elapsed());
        println!("  > {} — {line}", self.label);
    }
    /// Throttled text tick (borg's progress line verbatim).
    pub(super) fn tick_text(&mut self, text: &str) {
        let t = text.trim();
        if t.is_empty() || !self.allow() {
            return;
        }
        if let Some((sink, _)) = &self.events {
            // borg has no byte counter — its progress line lands in the
            // log as a Note; the bar counts up (no total, no stall).
            emit(sink, &RunEvent::Note(t.to_string()));
            return;
        }
        if !self.piped {
            return;
        }
        println!("  > {} — {}", self.label, t);
    }
    /// Final line (always emitted in piped mode): bytes moved + elapsed.
    pub(super) fn finish(&mut self, raw: Option<u64>) {
        if self.events.is_some() {
            return; // SourceDone carries the bytes
        }
        if !self.piped {
            return;
        }
        let took = crate::runlog::hum_dur(self.start.elapsed());
        let body = match raw {
            Some(n) => format!("{} in {took}", crate::restore::native::dryrun::human_bytes(n)),
            None => format!("done in {took}"),
        };
        println!("  > {} — {body}", self.label);
    }
    fn allow(&mut self) -> bool {
        let now = Instant::now();
        if let Some(t) = self.last {
            if now.duration_since(t) < self.interval {
                return false;
            }
        }
        self.last = Some(now);
        true
    }
    /// Event-tick throttle — separate instant from the text ticks so the
    /// two cadences never interfere.
    fn allow_ev(&mut self) -> bool {
        let now = Instant::now();
        if let Some(t) = self.last_ev {
            if now.duration_since(t) < self.ev_interval {
                return false;
            }
        }
        self.last_ev = Some(now);
        true
    }
}

/// One progress line body: "4.2 GiB / 15.6 GiB (27%) · 1m 12s" — the total
/// and percent drop out when the estimate is unknown (count-up). u128 math:
/// the raw stream can pass a low estimate without overflowing.
fn fmt_tick(raw: u64, total: Option<u64>, took: Duration) -> String {
    let r = crate::restore::native::dryrun::human_bytes(raw);
    let denom = match total.filter(|t| *t > 0) {
        Some(t) => {
            let pct = ((raw as u128) * 100 / (t as u128)).min(u128::from(u64::MAX));
            format!("{} / {} ({}%)", r, crate::restore::native::dryrun::human_bytes(t), pct)
        }
        None => r,
    };
    format!("{denom} · {}", crate::runlog::hum_dur(took))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    // Increment 2 (2026-12-19): events mode — ticks become Progress/Note
    // on the sink, text lines are suppressed, finish() stays silent
    // (SourceDone carries the bytes).
    #[test]
    fn line_progress_events_mode_emits_and_suppresses_text() {
        use crate::plan::{EventArc, RunEvent};
        use crate::restore::native::exec::StepEvents;
        let events: std::sync::Arc<std::sync::Mutex<Vec<RunEvent>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink: EventArc = {
            let ev = events.clone();
            std::sync::Arc::new(std::sync::Mutex::new(move |e: &RunEvent| {
                ev.lock().unwrap().push(e.clone())
            }))
        };
        let ctx = StepEvents { sink, idx: 2 };
        let mut lp =
            LineProgress::with_interval("rootfs (tar)".into(), Some(100), true, Duration::from_secs(0));
        lp = lp.with_events(&ctx);
        lp.tick(40);
        lp.tick_text("borg: working");
        lp.finish(Some(40));
        let ev = events.lock().unwrap();
        assert_eq!(ev.len(), 2, "{ev:?}");
        assert!(matches!(&ev[0], RunEvent::Progress { idx: 2, raw: 40, written: 40 }), "{:?}", ev[0]);
        assert!(matches!(&ev[1], RunEvent::Note(s) if s == "borg: working"), "{:?}", ev[1]);
    }

    // b1 (2026-12-19): piped-mode progress lines — format + throttle.
    #[test]
    fn fmt_tick_with_total() {
        let s = fmt_tick(
            4 * 1024 * 1024 * 1024,
            Some(16 * 1024 * 1024 * 1024),
            Duration::from_secs(72),
        );
        assert!(s.contains("4.0 GiB / 16.0 GiB (25%)"), "{s}");
        assert!(s.ends_with("· 1m 12s"), "{s}");
    }

    #[test]
    fn fmt_tick_count_up() {
        let s = fmt_tick(2048, None, Duration::from_secs(5));
        assert_eq!(s, "2.0 KiB · 5s");
    }

    #[test]
    fn fmt_tick_pct_no_overflow() {
        // raw far past the estimate must not overflow raw*100.
        let s = fmt_tick(u64::MAX, Some(1), Duration::from_secs(1));
        assert!(s.contains('('), "{s}");
    }

    #[test]
    fn line_progress_throttles() {
        let mut lp = LineProgress::with_interval(
            "x (tar)".into(),
            Some(100),
            true,
            Duration::from_secs(60),
        );
        assert!(lp.allow(), "first tick passes");
        assert!(!lp.allow(), "second tick within interval is throttled");
    }

    #[test]
    fn line_progress_tty_noop() {
        // TTY mode: tick/finish must not print (the bars draw) and not panic.
        let mut lp = LineProgress::with_interval(
            "x (tar)".into(),
            Some(100),
            false,
            Duration::from_millis(0),
        );
        lp.tick(50);
        lp.tick_text("whatever");
        lp.finish(Some(50));
    }

}
