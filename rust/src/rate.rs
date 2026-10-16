//! Bounded, time-weighted speed history for the tray's two-second timer.
use std::time::Instant;

const WINDOW_SECONDS: f64 = 60.0;
const INTERVALS: usize = 64;

#[derive(Clone, Copy)]
struct Interval {
    end: Instant,
    seconds: f64,
    bytes: f64,
}

pub struct RateAverage {
    previous: Option<(Instant, i64)>,
    intervals: [Interval; INTERVALS],
    next: usize,
    rate: f64,
}

impl RateAverage {
    pub fn new(now: Instant) -> Self {
        Self {
            previous: None,
            intervals: [Interval {
                end: now,
                seconds: 0.0,
                bytes: 0.0,
            }; INTERVALS],
            next: 0,
            rate: 0.0,
        }
    }

    pub fn sample(&mut self, now: Instant, bytes: i64) -> f64 {
        let Some((previous_at, previous_bytes)) = self.previous else {
            self.previous = Some((now, bytes));
            return 0.0;
        };
        let elapsed = now.saturating_duration_since(previous_at).as_secs_f64();
        // At least one second per interval keeps the entire minute within the
        // fixed ring, even if the tray is refreshed more often than its timer.
        if elapsed < 1.0 {
            return self.rate;
        }
        self.intervals[self.next] = Interval {
            end: now,
            seconds: elapsed,
            // Retired partial files can lower the durable-progress counter.
            // As before, that is not negative copy throughput.
            bytes: bytes.saturating_sub(previous_bytes).max(0) as f64,
        };
        self.next = (self.next + 1) % INTERVALS;
        self.previous = Some((now, bytes));

        let mut total_bytes = 0.0;
        let mut total_seconds = 0.0;
        for interval in &self.intervals {
            let age = now.saturating_duration_since(interval.end).as_secs_f64();
            let included = interval.seconds.min((WINDOW_SECONDS - age).max(0.0));
            if included > 0.0 {
                // Prorate the interval crossing the minute boundary; weight
                // by elapsed time, rather than averaging refresh readings.
                total_bytes += interval.bytes * included / interval.seconds;
                total_seconds += included;
            }
        }
        // During startup, average over the history actually available.
        self.rate = if total_seconds > 0.0 {
            total_bytes / total_seconds
        } else {
            0.0
        };
        self.rate
    }
}
