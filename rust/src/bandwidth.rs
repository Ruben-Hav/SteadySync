//! Conservative application pacing inspired by delay-based background transport.
//! Windows owns the SMB sockets, so this is not the native TCP LEDBAT algorithm.
use crate::{
    config::Config,
    copy::SharedStore,
    log::Log,
    network::{Path, Probe},
    rate::Traffic,
};
use serde::{Deserialize, Serialize};
use std::{
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU8, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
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
    fixed_ceiling: Option<u64>,
    fallback: u64,
    rate: AtomicU64,
    checked: AtomicU64,
    state: AtomicU8,
    adaptive: bool,
}
impl Budget {
    pub fn new(config: &Config, adaptive: bool) -> Self {
        let fixed_ceiling =
            (!adaptive).then_some((config.settings.max_megabytes_per_second * MIB) as u64);
        let fallback = (config.settings.adaptive_start_megabytes_per_second * MIB) as u64;
        Self {
            origin: Instant::now(),
            fixed_ceiling,
            fallback,
            rate: AtomicU64::new(fixed_ceiling.unwrap_or(fallback)),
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
        let current = self.rate.load(Ordering::Relaxed);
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
        let rate = if rate.is_finite() && rate > 0.0 {
            rate as u64
        } else {
            self.fallback
        };
        self.rate.store(
            rate.max(1).min(self.fixed_ceiling.unwrap_or(u64::MAX)),
            Ordering::Relaxed,
        );
        self.state.store(state as u8, Ordering::Relaxed);
        self.checked
            .store(self.origin.elapsed().as_secs(), Ordering::Release);
    }
}

const HISTORY_SECONDS: u64 = 7 * 86400;
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NetworkHistory {
    pub observed_at: u64,
    pub baseline_ms: Vec<f64>,
    pub comfortable_bps: f64,
    pub healthy: bool,
}
impl NetworkHistory {
    pub fn valid(&self, now: u64) -> bool {
        self.observed_at <= now
            && now - self.observed_at <= HISTORY_SECONDS
            && !self.baseline_ms.is_empty()
            && self.baseline_ms.len() <= 4
            && self
                .baseline_ms
                .iter()
                .all(|v| v.is_finite() && (0.0..=60_000.0).contains(v))
            && self.comfortable_bps.is_finite()
            && self.comfortable_bps > 0.0
            && self.comfortable_bps <= u64::MAX as f64
    }
}
fn wall_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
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
    remembered: Option<NetworkHistory>,
    restore_goal: Option<f64>,
}
impl Controller {
    pub fn new(config: &Config, now: f64, bytes: u64) -> Self {
        let start = config.settings.adaptive_start_megabytes_per_second * MIB;
        Self {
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
            remembered: None,
            restore_goal: None,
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
            self.restore_goal = None;
            self.remembered = None;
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
        if self.warm_samples == 10 {
            if let Some(history) = self.remembered.take() {
                // A shifted base path or mismatched target set invalidates the
                // speed hint. Fresh low-rate observations remain authoritative.
                if history.baseline_ms.len() != self.baseline.len()
                    || history
                        .baseline_ms
                        .iter()
                        .zip(&self.baseline)
                        .any(|(old, new)| (old - new).abs() > self.target * 0.5)
                {
                    self.restore_goal = None;
                }
            }
        }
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
            self.restore_goal = None;
            return;
        }
        self.bad = if excess >= self.target {
            self.bad + 1
        } else {
            0
        };
        if excess > self.target * 0.5 {
            self.restore_goal = None;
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
                let restoring = self.restore_goal.is_some_and(|goal| self.rate < goal);
                // Grow more readily only while fresh delay and real demand
                // permit it. Keep startup validation and backoff holds intact.
                let step =
                    (self.rate * if restoring { 0.1 } else { 0.075 }).clamp(0.125 * MIB, 0.5 * MIB);
                let next = self.rate + step;
                self.rate = if restoring {
                    next.min(self.restore_goal.unwrap())
                } else {
                    next
                };
                self.next_growth = now + if restoring { 5.0 } else { 10.0 };
            } else {
                self.next_growth = now + 10.0;
            }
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
        self.remembered = None;
        self.restore_goal = None;
    }
    pub fn remember(&mut self, history: NetworkHistory, wall: u64) {
        if !history.valid(wall) {
            return;
        }
        let age = wall - history.observed_at;
        if history.healthy && age <= 3 * 86400 {
            let fraction = if age <= 86400 { 0.5 } else { 0.25 };
            self.restore_goal = (history.comfortable_bps * fraction > self.start)
                .then_some(history.comfortable_bps * fraction);
        }
        if self.warm_samples >= 10 {
            if history.baseline_ms.len() != self.baseline.len()
                || history
                    .baseline_ms
                    .iter()
                    .zip(&self.baseline)
                    .any(|(old, new)| (old - new).abs() > self.target * 0.5)
            {
                self.restore_goal = None;
            }
        } else {
            self.remembered = Some(history);
        }
    }
    pub fn history(&self, now: f64, wall: u64) -> Option<NetworkHistory> {
        if self.baseline.is_empty() || self.warm_samples < 10 {
            return None;
        }
        let healthy = self.state == State::Healthy
            && now - self.healthy_since >= 30.0
            && now - self.idle_since < 5.0
            && self.demand_rate >= self.rate * 0.7;
        // Do not replace useful history with a quiet/partially warmed sample.
        // Loss of confidence still invalidates the old speed hint promptly.
        if !healthy && matches!(self.state, State::Warming | State::Healthy) {
            return None;
        }
        if healthy && self.restore_goal.is_some_and(|goal| self.rate < goal) {
            return None;
        }
        Some(NetworkHistory {
            observed_at: wall,
            baseline_ms: self.baseline.clone(),
            comfortable_bps: if healthy {
                self.rate.min(self.demand_rate).max(self.minimum)
            } else {
                self.rate
            },
            healthy,
        })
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
        store: SharedStore,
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
                let mut save_at = Instant::now();
                let mut saved_healthy = false;
                let mut history_pending = None;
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
                            if let Some(key) = path.as_ref().and_then(|p| p.profile_key.as_deref()) {
                                if let Some(history) = controller.history(start.elapsed().as_secs_f64(), wall_seconds()) {
                                    if let Ok(mut db) = store.try_lock() { let _ = db.save_network_history(key, &history); }
                                }
                            }
                            controller.reset(start.elapsed().as_secs_f64(), traffic.totals().bytes);
                            history_pending = fresh.as_ref().and_then(|p| p.profile_key.clone());
                            budget.publish(controller.rate, controller.state);
                            path = fresh;
                            save_at = Instant::now();
                            saved_healthy = false;
                        }
                        refresh_at = Instant::now() + Duration::from_secs(15);
                    }
                    if let Some(key) = history_pending.as_deref() {
                        if let Ok(db) = store.try_lock() {
                            if let Ok(Some(history)) = db.load_network_history(key) {
                                if history.valid(wall_seconds()) {
                                        saved_healthy = history.healthy;
                                    log.write("INFO", "BANDWIDTH found saved network history; validating at low rate");
                                    controller.remember(history, wall_seconds());
                                }
                            }
                            history_pending = None;
                        }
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
                    // Even if probes fail before a fresh baseline exists,
                    // invalidate a previously trusted speed hint in storage.
                    if saved_healthy && controller.state == State::Fallback && controller.baseline.is_empty() {
                        if let Some(key) = path.as_ref().and_then(|p| p.profile_key.as_deref()) {
                            if let Ok(mut db) = store.try_lock() {
                                if let Ok(Some(mut history)) = db.load_network_history(key) {
                                    history.healthy = false;
                                    history.observed_at = wall_seconds();
                                    history.comfortable_bps = history.comfortable_bps.min(controller.rate);
                                    if db.save_network_history(key, &history).is_ok() {
                                        saved_healthy = false;
                                        save_at = Instant::now()+Duration::from_secs(60);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(key) = path.as_ref().and_then(|p| p.profile_key.as_deref()) {
                        if let Some(history) = controller.history(start.elapsed().as_secs_f64(), wall_seconds()) {
                            if Instant::now() >= save_at || (saved_healthy && !history.healthy) {
                                if let Ok(mut db) = store.try_lock() {
                                    match db.save_network_history(key, &history) {
                                        Ok(()) => { saved_healthy = history.healthy; save_at = Instant::now() + Duration::from_secs(60); }
                                        Err(e) => { log.write("WARN", &format!("Network history deferred: {e}")); save_at = Instant::now() + Duration::from_secs(60); }
                                    }
                                }
                            }
                        }
                    }
                    if Instant::now() >= summary_at {
                        log.write(
                            "INFO",
                            &format!(
                                "BANDWIDTH {} pacing={:.3} MiB/s uncapped probes={:?}",
                                controller.state.text(),
                                budget.rate() as f64 / MIB,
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
            // No database lock is held over network calls; the stop flag lives on.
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
    fn healthy_cold_start_reaches_useful_rates_with_bounded_steps() {
        let mut c = Controller::new(&config(), 0.0, 0);
        let mut bytes = 0;
        let targets = [2.0, 10.0, 20.0];
        let mut reached = [0; 3];
        for second in 1..=1200 {
            let previous = c.rate;
            feed(&mut c, second, second, &mut bytes, Some(10.0));
            assert!(c.rate >= previous && c.rate - previous <= 0.5 * MIB);
            for (index, target) in targets.iter().enumerate() {
                if reached[index] == 0 && c.rate >= target * MIB {
                    reached[index] = second;
                }
            }
        }
        println!("Healthy cold-start seconds to 2/10/20 MiB/s: {reached:?}");
        assert!(reached[0] > 30 && reached[0] < reached[1] && reached[1] < reached[2]);
        assert!(
            reached[0] <= 150,
            "Healthy ramp took too long to reach 2 MiB/s"
        );
        assert!(
            reached[1] <= 400,
            "Healthy ramp took too long to reach 10 MiB/s"
        );
        assert!(
            reached[2] <= 600,
            "Healthy ramp took too long to reach 20 MiB/s"
        );
    }
    #[test]
    fn healthy_load_is_uncapped_and_recovery_stays_cautious() {
        let mut c = Controller::new(&config(), 0.0, 0);
        let mut bytes = 0;
        feed(&mut c, 1, 29, &mut bytes, Some(10.0));
        assert_eq!(c.rate, 0.5 * MIB);
        feed(&mut c, 30, 30, &mut bytes, Some(10.0));
        assert_eq!(c.rate, 0.625 * MIB);
        feed(&mut c, 31, 39, &mut bytes, Some(10.0));
        assert_eq!(c.rate, 0.625 * MIB);
        feed(&mut c, 40, 40, &mut bytes, Some(10.0));
        assert_eq!(c.rate, 0.75 * MIB);
        feed(&mut c, 41, 1200, &mut bytes, Some(10.0));
        assert!(
            c.rate > 20.0 * MIB,
            "Adaptive mode still has a hidden fixed ceiling"
        );
        let budget = Budget::new(&config(), true);
        budget.publish(80.0 * MIB, State::Healthy);
        assert_eq!(budget.rate(), (80.0 * MIB) as u64);
        let fixed = Budget::new(&config(), false);
        fixed.publish(80.0 * MIB, State::Healthy);
        assert_eq!(fixed.rate(), (10.0 * MIB) as u64);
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
    #[test]
    fn cached_network_history_accelerates_only_after_fresh_validation() {
        let wall = 1_000_000;
        let history = NetworkHistory {
            observed_at: wall - 60,
            baseline_ms: vec![10.0],
            comfortable_bps: 20.0 * MIB,
            healthy: true,
        };
        let mut fresh = Controller::new(&config(), 0.0, 0);
        let mut restored = Controller::new(&config(), 0.0, 0);
        restored.remember(history.clone(), wall);
        let (mut a, mut b) = (0, 0);
        feed(&mut restored, 1, 29, &mut b, Some(10.0));
        assert_eq!(restored.rate, 0.5 * MIB, "Cache caused an immediate burst");
        feed(&mut restored, 30, 180, &mut b, Some(10.0));
        feed(&mut fresh, 1, 180, &mut a, Some(10.0));
        assert!(restored.rate > fresh.rate && restored.rate <= 10.0 * MIB);
        let mut changed = Controller::new(&config(), 0.0, 0);
        changed.remember(history.clone(), wall);
        let mut bytes = 0;
        feed(&mut changed, 1, 180, &mut bytes, Some(40.0));
        assert_eq!(
            changed.rate, fresh.rate,
            "Changed base latency reused an old speed hint"
        );
        let mut stale = Controller::new(&config(), 0.0, 0);
        stale.remember(history.clone(), wall + 8 * 86400);
        assert!(stale.restore_goal.is_none());
        let mut degraded = Controller::new(&config(), 0.0, 0);
        degraded.remember(
            NetworkHistory {
                healthy: false,
                ..history.clone()
            },
            wall,
        );
        assert!(degraded.restore_goal.is_none());
        let mut invalid = history;
        invalid.comfortable_bps = f64::NAN;
        assert!(!invalid.valid(wall));
        invalid.comfortable_bps = MIB;
        invalid.observed_at = wall + 60;
        assert!(!invalid.valid(wall));
    }
    #[test]
    fn uncapped_feedback_yields_to_a_slowdown_and_later_recovers() {
        let mut c = Controller::new(&config(), 0.0, 0);
        let mut bytes = 0u64;
        let mut queue = 0.0f64;
        let mut fastest = 0.0f64;
        for second in 1..=3000 {
            // A finite 24 MiB/s path acquires 18 MiB/s of foreground demand.
            // Feed observed completions, not the requested pacing allowance.
            let other = if (1700..2000).contains(&second) {
                18.0 * MIB
            } else {
                0.0
            };
            let available = 24.0 * MIB - other;
            let completed = c.rate.min(available);
            bytes += completed as u64;
            queue = (queue + (c.rate - available)).clamp(0.0, 24.0 * MIB);
            let rtt = 10.0 + 1000.0 * queue / (24.0 * MIB);
            c.sample(
                second as f64,
                bytes,
                &[if rtt <= 200.0 { Some(rtt) } else { None }],
            );
            if second < 1700 {
                fastest = fastest.max(c.rate);
            }
            if second == 1705 {
                assert!(c.rate < available, "Slowdown did not trigger rapid backoff");
            }
        }
        assert!(
            fastest > 20.0 * MIB,
            "Still stopped at the old 10 MiB/s ceiling"
        );
        assert!(
            c.rate > 10.0 * MIB,
            "Failed to recover after foreground traffic ended"
        );
    }
    #[test]
    fn network_history_survives_reopen_and_stays_bounded() {
        use crate::{selftest::Fixture, store::Store};
        let fixture = Fixture::new("network-history", |_| {}).unwrap();
        let value = NetworkHistory {
            observed_at: 1000,
            baseline_ms: vec![4.0],
            comfortable_bps: 20.0 * MIB,
            healthy: true,
        };
        {
            let mut store = fixture.store.lock().unwrap();
            for index in 0..40u32 {
                store
                    .save_network_history(
                        &format!("{index:064x}"),
                        &NetworkHistory {
                            observed_at: 1000 + index as u64,
                            ..value.clone()
                        },
                    )
                    .unwrap();
            }
            let count: i64 = store
                .conn
                .query_row("SELECT COUNT(*) FROM network_history", [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 32);
            assert!(
                store
                    .load_network_history(&format!("{:064x}", 0))
                    .unwrap()
                    .is_none()
            );
        }
        let reopened = Store::open(
            &fixture.config.settings.state_file,
            &fixture.config.settings,
        )
        .unwrap();
        let loaded = reopened
            .load_network_history(&format!("{:064x}", 39))
            .unwrap()
            .unwrap();
        assert_eq!(loaded.comfortable_bps, value.comfortable_bps);
        assert!(loaded.healthy);
        assert!(
            reopened
                .load_network_history(&format!("{:064x}", 99))
                .unwrap()
                .is_none()
        );
    }
}
