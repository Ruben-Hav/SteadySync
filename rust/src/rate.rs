//! Live copy counters and bounded, time-weighted tray rates. No database polling.
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};

#[derive(Default)]
pub struct Traffic {
    bytes: AtomicU64,
    files: AtomicU64,
}
#[derive(Clone, Copy, Default, Debug)]
pub struct Totals {
    pub bytes: u64,
    pub files: u64,
}
impl Traffic {
    pub fn written(&self, bytes: usize) {
        self.bytes.fetch_add(bytes as u64, Ordering::Relaxed);
    }
    pub fn completed(&self) {
        self.files.fetch_add(1, Ordering::Relaxed);
    }
    pub fn totals(&self) -> Totals {
        Totals {
            bytes: self.bytes.load(Ordering::Relaxed),
            files: self.files.load(Ordering::Relaxed),
        }
    }
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Rate {
    pub bytes: f64,
    pub files: f64,
}
#[derive(Clone, Copy, Default, Debug)]
pub struct Rates {
    pub current: Rate,
    pub minute: Rate,
    pub hour: Rate,
    pub history_seconds: f64,
}
#[derive(Clone, Copy)]
struct Interval {
    end: f64,
    seconds: f64,
    bytes: f64,
    files: f64,
}
const INTERVALS: usize = 3602;

pub struct RateHistory {
    origin: Instant,
    previous: (Instant, Totals),
    intervals: Box<[Interval]>,
    next: usize,
    filled: usize,
    rates: Rates,
}
impl RateHistory {
    pub fn new(now: Instant, totals: Totals) -> Self {
        Self {
            origin: now,
            previous: (now, totals),
            // A minimum one-second sampling interval bounds the entire hour.
            intervals: vec![
                Interval {
                    end: 0.0,
                    seconds: 0.0,
                    bytes: 0.0,
                    files: 0.0
                };
                INTERVALS
            ]
            .into_boxed_slice(),
            next: 0,
            filled: 0,
            rates: Rates::default(),
        }
    }
    pub fn sample(&mut self, now: Instant, totals: Totals) -> Rates {
        let elapsed = now.saturating_duration_since(self.previous.0).as_secs_f64();
        if elapsed < 1.0 {
            return self.rates;
        }
        let end = now.saturating_duration_since(self.origin).as_secs_f64();
        let bytes = totals.bytes.saturating_sub(self.previous.1.bytes) as f64;
        let files = totals.files.saturating_sub(self.previous.1.files) as f64;
        self.intervals[self.next] = Interval {
            end,
            seconds: elapsed,
            bytes,
            files,
        };
        self.next = (self.next + 1) % INTERVALS;
        self.filled = (self.filled + 1).min(INTERVALS);
        self.previous = (now, totals);
        self.rates = Rates {
            current: Rate {
                bytes: bytes / elapsed,
                files: files / elapsed,
            },
            minute: self.average(end, 60.0),
            hour: self.average(end, 3600.0),
            history_seconds: end.min(3600.0),
        };
        self.rates
    }
    fn average(&self, now: f64, window: f64) -> Rate {
        let mut total = Rate::default();
        let mut seconds = 0.0;
        for interval in self.intervals.iter().take(self.filled) {
            let included = interval
                .seconds
                .min((window - (now - interval.end)).max(0.0));
            if included > 0.0 {
                total.bytes += interval.bytes * included / interval.seconds;
                total.files += interval.files * included / interval.seconds;
                seconds += included;
            }
        }
        if seconds > 0.0 {
            total.bytes /= seconds;
            total.files /= seconds;
        }
        total
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    fn near(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 0.00001,
            "{actual} != {expected}"
        );
    }
    #[test]
    fn available_history_idle_and_hour_boundary() {
        let now = Instant::now();
        let mut h = RateHistory::new(
            now,
            Totals {
                bytes: 999,
                files: 9,
            },
        );
        let r = h.sample(
            now + Duration::from_secs(10),
            Totals {
                bytes: 1099,
                files: 19,
            },
        );
        near(r.current.bytes, 10.0);
        near(r.minute.files * 60.0, 60.0);
        near(r.hour.files * 3600.0, 3600.0);
        let r = h.sample(
            now + Duration::from_secs(60),
            Totals {
                bytes: 1099,
                files: 19,
            },
        );
        near(r.current.bytes, 0.0);
        near(r.minute.bytes, 100.0 / 60.0);
        let r = h.sample(
            now + Duration::from_secs(3605),
            Totals {
                bytes: 1099,
                files: 19,
            },
        );
        near(r.minute.bytes, 0.0);
        near(r.hour.bytes, 50.0 / 3600.0);
        let r = h.sample(
            now + Duration::from_secs(3610),
            Totals {
                bytes: 1099,
                files: 19,
            },
        );
        near(r.hour.bytes, 0.0);
    }
    #[test]
    fn irregular_samples_are_time_weighted_and_ring_is_bounded() {
        let now = Instant::now();
        let mut h = RateHistory::new(now, Totals::default());
        let mut totals = Totals::default();
        for second in 1..=8000 {
            totals.bytes += 100;
            totals.files += 2;
            let r = h.sample(now + Duration::from_secs(second), totals);
            near(r.hour.bytes, 100.0);
            near(r.minute.files, 2.0);
        }
        assert_eq!(h.intervals.len(), INTERVALS);
        totals.bytes += 1000;
        totals.files += 20;
        let r = h.sample(now + Duration::from_secs(8010), totals);
        near(r.current.bytes, 100.0);
        near(r.hour.files, 2.0);
        let r2 = h.sample(now + Duration::from_millis(8010500), totals);
        near(r2.hour.bytes, r.hour.bytes);
    }
}
