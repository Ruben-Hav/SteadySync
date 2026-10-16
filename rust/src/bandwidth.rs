//! Conservative application pacing inspired by delay-based background transport.
//! Windows owns the SMB sockets, so this is not the native TCP LEDBAT algorithm.
use crate::{
    config::Config,
    log::Log,
    network::{Path, Probe},
    rate::Traffic,
};
use std::{
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU8, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
pub const MIB: f64 = 1048576.0;
pub const WRITE_CHUNK: usize = 512 * 1024;
pub fn write_chunk(rate: u64) -> usize {
    // About 50 ms of budget. Retain large writes at healthy rates so SMB
    // round trips do not become a new throughput bottleneck.
    ((rate / 20) as usize).clamp(16 * 1024, WRITE_CHUNK)
}
const STALE_SECONDS: u64 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum State {
    Fixed,
    Warming,
    Healthy,
    BackingOff,
    Fallback,
}
impl State {
    pub fn text(self) -> &'static str {
        match self {
            Self::Fixed => "fixed limit",
            Self::Warming => "learning delay",
            Self::Healthy => "adaptive",
            Self::BackingOff => "yielding",
            Self::Fallback => "cautious fallback",
        }
    }
}
pub struct Budget {
    origin: Instant,
    ceiling: u64,
    fallback: u64,
    rate: AtomicU64,
    checked: AtomicU64,
    state: AtomicU8,
    adaptive: bool,
}
impl Budget {
    pub fn new(config: &Config, adaptive: bool) -> Self {
        let ceiling = (config.settings.max_megabytes_per_second * MIB) as u64;
        let fallback =
            ((config.settings.adaptive_start_megabytes_per_second * MIB) as u64).min(ceiling);
        Self {
            origin: Instant::now(),
            ceiling,
            fallback,
            rate: AtomicU64::new(if adaptive { fallback } else { ceiling }),
            checked: AtomicU64::new(0),
            state: AtomicU8::new(if adaptive {
                State::Warming
            } else {
                State::Fixed
            } as u8),
            adaptive,
        }
    }
    pub fn rate(&self) -> u64 {
        self.rate_at(self.origin.elapsed().as_secs())
    }
    fn rate_at(&self, seconds: u64) -> u64 {
        let checked = self.checked.load(Ordering::Acquire);
        let current = self.rate.load(Ordering::Relaxed).min(self.ceiling);
        if self.adaptive && seconds.saturating_sub(checked) >= STALE_SECONDS {
            current.min(self.fallback)
        } else {
            current
        }
    }
    pub fn state(&self) -> State {
        if self.adaptive
            && self
                .origin
                .elapsed()
                .as_secs()
                .saturating_sub(self.checked.load(Ordering::Acquire))
                >= STALE_SECONDS
        {
            return State::Fallback;
        }
        match self.state.load(Ordering::Relaxed) {
            0 => State::Fixed,
            1 => State::Warming,
            2 => State::Healthy,
            3 => State::BackingOff,
            _ => State::Fallback,
        }
    }
    fn publish(&self, rate: f64, state: State) {
        self.rate
            .store((rate as u64).max(1).min(self.ceiling), Ordering::Relaxed);
        self.state.store(state as u8, Ordering::Relaxed);
        self.checked
            .store(self.origin.elapsed().as_secs(), Ordering::Release);
    }
}

pub struct Pacer {
    at: Instant,
    credit: f64,
    previous_rate: u64,
}
impl Pacer {
    pub fn new(now: Instant) -> Self {
        Self {
            at: now,
            credit: 0.0,
            previous_rate: 0,
        }
    }
    pub fn delay(&mut self, now: Instant, rate: u64, bytes: usize) -> Option<Duration> {
        let elapsed = now.saturating_duration_since(self.at).as_secs_f64();
        self.at = now;
        // Discard accumulated credit on a decrease. At most one short quantum
        // can be admitted immediately, even after a long idle or resume.
        if rate < self.previous_rate {
            self.credit = 0.0;
        }
        self.previous_rate = rate;
        self.credit = (self.credit + elapsed * rate as f64).min(write_chunk(rate) as f64);
        if self.credit >= bytes as f64 {
            self.credit -= bytes as f64;
            None
        } else {
            Some(
                Duration::from_secs_f64((bytes as f64 - self.credit) / rate.max(1) as f64)
                    .min(Duration::from_millis(50)),
            )
        }
    }
}

/// Pure policy, separated from Windows I/O so congestion/recovery can be simulated.
pub struct Controller {
    ceiling: f64,
    start: f64,
    minimum: f64,
    target: f64,
    pub rate: f64,
    pub state: State,
    baseline: Vec<f64>,
    warm_samples: usize,
    bad: usize,
    healthy_since: f64,
    next_growth: f64,
    last_at: f64,
    last_bytes: u64,
    demand_at: f64,
    demand_bytes: u64,
    demand_rate: f64,
    idle_since: f64,
}
impl Controller {
    pub fn new(config: &Config, now: f64, bytes: u64) -> Self {
        let ceiling = config.settings.max_megabytes_per_second * MIB;
        let start = (config.settings.adaptive_start_megabytes_per_second * MIB).min(ceiling);
        Self {
            ceiling,
            start,
            minimum: (config.settings.adaptive_min_megabytes_per_second * MIB).min(start),
            target: config.settings.adaptive_latency_milliseconds,
            rate: start,
            state: State::Warming,
            baseline: Vec::new(),
            warm_samples: 0,
            bad: 0,
            healthy_since: now,
            next_growth: now + 30.0,
            last_at: now,
            last_bytes: bytes,
            demand_at: now,
            demand_bytes: bytes,
            demand_rate: 0.0,
            idle_since: now,
        }
    }
    pub fn sample(&mut self, now: f64, bytes: u64, samples: &[Option<f64>]) {
        if now - self.last_at > STALE_SECONDS as f64 {
            self.reset(now, bytes);
        }
        self.last_at = now;
        if bytes != self.last_bytes {
            self.idle_since = now;
        }
        self.last_bytes = bytes;
        if now - self.demand_at >= 10.0 {
            self.demand_rate =
                bytes.saturating_sub(self.demand_bytes) as f64 / (now - self.demand_at);
            self.demand_at = now;
            self.demand_bytes = bytes;
        }
        if samples.is_empty()
            || samples
                .iter()
                .any(|v| !v.is_some_and(|v| v.is_finite() && v >= 0.0))
        {
            self.rate = self.rate.min(self.start);
            self.state = State::Fallback;
            self.healthy_since = now;
            self.next_growth = now + 60.0;
            self.bad = 0;
            return;
        }
        if self.baseline.len() != samples.len() {
            self.baseline = samples.iter().map(|v| v.unwrap()).collect();
            self.warm_samples = 0;
        }
        let mut excess = 0.0f64;
        for (base, measured) in self.baseline.iter_mut().zip(samples) {
            *base = base.min(measured.unwrap());
            excess = excess.max(measured.unwrap() - *base);
        }
        self.warm_samples += 1;
        if excess >= self.target * 4.0 || (excess >= self.target && self.bad >= 1) {
            let factor = if excess >= self.target * 4.0 {
                0.5
            } else {
                0.75
            };
            self.rate = (self.rate * factor).max(self.minimum);
            self.state = State::BackingOff;
            self.bad = 0;
            self.healthy_since = now;
            self.next_growth = now + 60.0;
            return;
        }
        self.bad = if excess >= self.target {
            self.bad + 1
        } else {
            0
        };
        if excess > self.target * 0.5 {
            self.healthy_since = now;
            self.next_growth = self.next_growth.max(now + 30.0);
            self.state = State::BackingOff;
            return;
        }
        if now - self.idle_since >= 30.0 {
            self.rate = self.rate.min(self.start);
            self.next_growth = now + 30.0;
        }
        self.state = if self.warm_samples < 10 {
            State::Warming
        } else {
            State::Healthy
        };
        if self.warm_samples >= 10 && now - self.healthy_since >= 30.0 && now >= self.next_growth {
            if self.demand_rate >= self.rate * 0.7 && now - self.idle_since < 5.0 {
                let step = (self.rate * 0.05).clamp(0.125 * MIB, 0.5 * MIB);
                self.rate = (self.rate + step).min(self.ceiling);
            }
            self.next_growth = now + 15.0;
        }
    }
    pub fn reset(&mut self, now: f64, bytes: u64) {
        self.rate = self.rate.min(self.start);
        self.state = State::Warming;
        self.baseline.clear();
        self.warm_samples = 0;
        self.bad = 0;
        self.healthy_since = now;
        self.next_growth = now + 30.0;
        self.last_at = now;
        self.demand_at = now;
        self.demand_bytes = bytes;
        self.demand_rate = 0.0;
        self.last_bytes = bytes;
        self.idle_since = now;
    }
}

pub struct Monitor {
    stop: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}
impl Monitor {
    pub fn start(
        config: Arc<Config>,
        traffic: Arc<Traffic>,
        budget: Arc<Budget>,
        log: Arc<Log>,
    ) -> std::io::Result<Self> {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let stopped = stop.clone();
        let thread = thread::Builder::new()
            .name("steadysync-bandwidth".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                let start = Instant::now();
                let mut controller = Controller::new(&config, 0.0, traffic.totals().bytes);
                let mut probe = Probe::new().ok();
                let mut path: Option<Path> = None;
                let mut refresh_at = Instant::now();
                let mut summary_at = Instant::now();
                while !*stopped.0.lock().unwrap() {
                    let cycle = Instant::now();
                    if cycle >= refresh_at {
                        if probe.is_none() {
                            probe = Probe::new().ok();
                        }
                        // A DNS lookup can block. The independent Budget watchdog
                        // automatically clamps writes if this thread stops sampling.
                        let fresh = probe.as_mut().map(|p| p.path(&config));
                        if fresh != path {
                            controller.reset(start.elapsed().as_secs_f64(), traffic.totals().bytes);
                            budget.publish(controller.rate, controller.state);
                            path = fresh;
                        }
                        refresh_at = Instant::now() + Duration::from_secs(15);
                    }
                    let samples = match (probe.as_mut(), path.as_ref()) {
                        (Some(probe), Some(path)) if path.complete => path
                            .targets
                            .iter()
                            .map(|ip| probe.echo(*ip))
                            .collect::<Vec<_>>(),
                        _ => Vec::new(),
                    };
                    controller.sample(
                        start.elapsed().as_secs_f64(),
                        traffic.totals().bytes,
                        &samples,
                    );
                    budget.publish(controller.rate, controller.state);
                    if Instant::now() >= summary_at {
                        log.write(
                            "INFO",
                            &format!(
                                "BANDWIDTH {} cap={:.3} MiB/s ceiling={:.1} MiB/s probes={:?}",
                                controller.state.text(),
                                budget.rate() as f64 / MIB,
                                config.settings.max_megabytes_per_second,
                                samples
                            ),
                        );
                        summary_at = Instant::now() + Duration::from_secs(60);
                    }
                    let wait = Duration::from_secs(1).saturating_sub(cycle.elapsed());
                    let guard = stopped.0.lock().unwrap();
                    let _ = stopped.1.wait_timeout_while(guard, wait, |stop| !*stop);
                }
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}
impl Drop for Monitor {
    fn drop(&mut self) {
        *self.stop.0.lock().unwrap() = true;
        self.stop.1.notify_all();
        if let Some(thread) = self.thread.take() {
            // A blocked OS DNS resolver must not delay durable worker shutdown.
            // It owns no file/database handles; its stop flag remains alive.
            if thread.is_finished() {
                let _ = thread.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Settings;
    use std::collections::HashSet;
    fn config() -> Config {
        Config {
            settings: Settings::default(),
            mappings: vec![],
            ignored: HashSet::new(),
        }
    }
    fn feed(c: &mut Controller, from: u32, until: u32, bytes: &mut u64, latency: Option<f64>) {
        for second in from..=until {
            *bytes += c.rate as u64;
            c.sample(second as f64, *bytes, &[latency]);
        }
    }
    #[test]
    fn healthy_load_grows_slowly_and_never_exceeds_ceiling() {
        let mut c = Controller::new(&config(), 0.0, 0);
        let mut bytes = 0;
        feed(&mut c, 1, 29, &mut bytes, Some(10.0));
        assert_eq!(c.rate, 0.5 * MIB);
        feed(&mut c, 30, 30, &mut bytes, Some(10.0));
        assert_eq!(c.rate, 0.625 * MIB);
        feed(&mut c, 31, 44, &mut bytes, Some(10.0));
        assert_eq!(c.rate, 0.625 * MIB);
        feed(&mut c, 45, 1200, &mut bytes, Some(10.0));
        assert_eq!(c.rate, 10.0 * MIB);
        let before = c.rate;
        feed(&mut c, 1201, 1201, &mut bytes, Some(60.0));
        assert_eq!(c.rate, before / 2.0);
        feed(&mut c, 1202, 1260, &mut bytes, Some(10.0));
        assert_eq!(c.rate, before / 2.0);
        feed(&mut c, 1261, 1261, &mut bytes, Some(10.0));
        assert!(c.rate > before / 2.0 && c.rate < before);
    }
    #[test]
    fn congestion_missing_probes_and_stale_watchdog_fail_cautiously() {
        let config = config();
        let mut c = Controller::new(&config, 0.0, 0);
        let mut bytes = 0;
        feed(&mut c, 1, 900, &mut bytes, Some(10.0));
        feed(&mut c, 901, 901, &mut bytes, Some(25.0));
        let before = c.rate;
        feed(&mut c, 902, 902, &mut bytes, Some(25.0));
        assert_eq!(c.rate, before * 0.75);
        feed(&mut c, 903, 1000, &mut bytes, Some(100.0));
        assert_eq!(c.rate, 0.125 * MIB);
        c.sample(1001.0, bytes, &[None]);
        assert_eq!(c.rate, 0.125 * MIB);
        assert_eq!(c.state, State::Fallback);
        let b = Budget::new(&config, true);
        b.publish(8.0 * MIB, State::Healthy);
        assert_eq!(b.rate_at(0), (8.0 * MIB) as u64);
        assert_eq!(b.rate_at(5), (0.5 * MIB) as u64);
        // Missing data must not increase an already reduced limit.
        b.publish(0.125 * MIB, State::BackingOff);
        assert_eq!(b.rate_at(50), (0.125 * MIB) as u64);
    }
    #[test]
    fn idle_disk_limited_work_network_changes_and_sleep_do_not_raise_rate() {
        let mut c = Controller::new(&config(), 0.0, 0);
        for second in 1..=600 {
            c.sample(second as f64, second * 1024, &[Some(10.0)]);
        }
        assert_eq!(c.rate, 0.5 * MIB);
        let mut bytes = 600 * 1024;
        feed(&mut c, 601, 1000, &mut bytes, Some(10.0));
        assert!(c.rate > 2.0 * MIB);
        c.reset(1001.0, bytes);
        assert_eq!(c.rate, 0.5 * MIB);
        assert_eq!(c.state, State::Warming);
        feed(&mut c, 1002, 1500, &mut bytes, Some(50.0));
        assert!(c.rate > 2.0 * MIB);
        c.sample(2000.0, bytes, &[Some(50.0)]);
        assert_eq!(c.rate, 0.5 * MIB);
        for second in 2001..=2200 {
            c.sample(second as f64, bytes, &[Some(50.0)]);
        }
        assert_eq!(c.rate, 0.5 * MIB);
        c.sample(2201.0, bytes, &[Some(f64::NAN)]);
        assert_eq!(c.state, State::Fallback);
    }
    #[test]
    fn shared_pacing_bounds_bursts_and_discards_credit_on_backoff() {
        let now = Instant::now();
        let mut p = Pacer::new(now);
        let mut admitted = 0;
        let rate = MIB as u64;
        let chunk = write_chunk(rate);
        // Eight contending workers cannot each acquire a private allowance.
        for millisecond in 0..=10000 {
            let at = now + Duration::from_millis(millisecond);
            for _ in 0..8 {
                if p.delay(at, rate, chunk).is_none() {
                    admitted += chunk;
                }
            }
            assert!(admitted as f64 <= rate as f64 * millisecond as f64 / 1000.0 + 1.0);
        }
        assert!(admitted >= 9 * 1024 * 1024);
        let later = now + Duration::from_secs(60);
        assert!(p.delay(later, rate, chunk).is_none());
        assert!(p.delay(later, rate, chunk).is_some());
        let smaller = write_chunk(rate / 8);
        assert!(p.delay(later, rate / 8, smaller).is_some());
        assert!(
            p.delay(later + Duration::from_millis(500), rate / 8, smaller)
                .is_none()
        );
    }
}
