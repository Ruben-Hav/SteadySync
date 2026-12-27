use crate::{
    bandwidth::Budget,
    config::Config,
    copy::{BUFFER_SIZE, Cancellation, Copier, CopyVolume, SharedStore, Wake},
    log::Log,
    model::{Job, Status, Volume},
    native::NtfsVolume,
    rate::Traffic,
};
use anyhow::{Result, anyhow};
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::Ordering,
        mpsc::{self, Receiver, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

type Outcome = (i64, Result<()>, Duration);
pub struct Workers {
    sender: Option<SyncSender<Job>>,
    results: Receiver<Outcome>,
    threads: Vec<JoinHandle<()>>,
    reserved: VecDeque<Job>,
    reserved_at: Instant,
    active: HashMap<i64, Instant>,
    average_us: u64,
    store: SharedStore,
    cancel: Cancellation,
    pub wake: Arc<Wake>,
    config: Arc<Config>,
    volumes: Vec<i64>,
    copier: Arc<Copier>,
    pub completion_observer: Option<Box<dyn FnMut(i64, Instant)>>,
}
impl Workers {
    pub fn start(
        config: Arc<Config>,
        store: SharedStore,
        log: Arc<Log>,
        volumes: Vec<CopyVolume>,
        cancel: Cancellation,
    ) -> Result<Self> {
        let budget = Arc::new(Budget::new(&config, false));
        Self::observed(
            config,
            store,
            log,
            volumes,
            cancel,
            Arc::new(Traffic::default()),
            budget,
        )
    }
    pub fn observed(
        config: Arc<Config>,
        store: SharedStore,
        log: Arc<Log>,
        volumes: Vec<CopyVolume>,
        cancel: Cancellation,
        traffic: Arc<Traffic>,
        budget: Arc<Budget>,
    ) -> Result<Self> {
        let copier = Arc::new(Copier::observed(
            config.clone(),
            store.clone(),
            log,
            traffic,
            budget,
        ));
        let wake = Arc::new(Wake::new());
        let (sender, receiver) = mpsc::sync_channel::<Job>(config.settings.copy_workers);
        let receiver = Arc::new(Mutex::new(receiver));
        let (done, results) = mpsc::channel();
        let order = volumes.iter().map(|v| v.volume.id).collect();
        let volumes = Arc::new(
            volumes
                .into_iter()
                .map(|v| (v.volume.id, v))
                .collect::<HashMap<_, _>>(),
        );
        let mut threads = Vec::with_capacity(config.settings.copy_workers);
        for index in 0..config.settings.copy_workers {
            let (receiver, done, copier, volumes, cancel, wake) = (
                receiver.clone(),
                done.clone(),
                copier.clone(),
                volumes.clone(),
                cancel.clone(),
                wake.clone(),
            );
            threads.push(
                thread::Builder::new()
                    .name(format!("steadysync-copy-{index}"))
                    .stack_size(512 * 1024)
                    .spawn(move || {
                        let mut buffer = vec![0u8; BUFFER_SIZE];
                        loop {
                            let job = match receiver.lock().unwrap().recv() {
                                Ok(j) => j,
                                Err(_) => break,
                            };
                            let started = Instant::now();
                            let result =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    copier.process(
                                        volumes.get(&job.volume).expect("claimed volume exists"),
                                        &job,
                                        &mut buffer,
                                        &cancel,
                                    )
                                }))
                                .unwrap_or_else(|_| {
                                    Err(anyhow!(
                                        "Copy worker panicked; restart will recover its claim"
                                    ))
                                });
                            let failed = result.is_err();
                            let _ = done.send((job.id, result, started.elapsed()));
                            wake.signal();
                            if failed {
                                cancel.store(true, Ordering::Relaxed);
                                break;
                            }
                        }
                    })?,
            );
        }
        Ok(Self {
            sender: Some(sender),
            results,
            threads,
            reserved: VecDeque::new(),
            reserved_at: Instant::now(),
            active: HashMap::new(),
            average_us: 0,
            store,
            cancel,
            wake,
            config,
            volumes: order,
            copier,
            completion_observer: None,
        })
    }
    fn collect(&mut self) -> Result<()> {
        while let Ok((id, result, duration)) = self.results.try_recv() {
            self.active.remove(&id);
            result?;
            if let Some(observer) = &mut self.completion_observer {
                observer(id, Instant::now());
            }
            let micros = duration.as_micros().min(u64::MAX as u128) as u64;
            self.average_us = if self.average_us == 0 {
                micros
            } else {
                (self.average_us * 7 + micros) / 8
            };
        }
        Ok(())
    }
    pub fn schedule(&mut self) -> Result<()> {
        self.collect()?;
        if self.cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        let mut available = self.config.settings.copy_workers - self.active.len();
        if available == 0 {
            return Ok(());
        }
        if !self.reserved.is_empty() && self.reserved_at.elapsed() >= Duration::from_secs(2) {
            self.store
                .lock()
                .unwrap()
                .release(self.reserved.make_contiguous())?;
            self.reserved.clear();
            self.average_us = 100_000;
        }
        if self.reserved.is_empty() {
            let slow = self
                .active
                .values()
                .any(|t| t.elapsed() > Duration::from_millis(100));
            let batch = if slow || self.average_us == 0 || self.average_us > 50_000 {
                self.config.settings.copy_workers
            } else if self.average_us > 10_000 {
                8
            } else {
                16
            };
            let jobs = self.store.lock().unwrap().claim_lanes(
                &self.volumes,
                batch
                    .min(self.config.settings.claim_batch_size)
                    .max(available),
                self.copier.bulk_slots(),
            )?;
            if let Some(last) = jobs.last() {
                if let Some(index) = self.volumes.iter().position(|id| *id == last.volume) {
                    let n = self.volumes.len();
                    self.volumes.rotate_left((index + 1) % n);
                }
            }
            self.reserved.extend(jobs);
            self.reserved_at = Instant::now();
        }
        while available > 0 {
            let Some(job) = self.reserved.pop_front() else {
                break;
            };
            self.active.insert(job.id, Instant::now());
            self.sender
                .as_ref()
                .unwrap()
                .send(job)
                .map_err(|_| anyhow!("Copy workers disconnected"))?;
            available -= 1;
        }
        Ok(())
    }
    pub fn bulk_active(&self) -> usize {
        self.copier.bulk_active()
    }
    pub fn busy(&self) -> bool {
        !self.active.is_empty() || !self.reserved.is_empty()
    }
    pub fn shutdown(&mut self) -> Result<()> {
        self.cancel.store(true, Ordering::Relaxed);
        self.sender.take();
        self.wake.signal();
        // A disconnected SMB share must not trap shutdown in an outstanding synchronous file call.
        use std::os::windows::io::AsRawHandle;
        for thread in &self.threads {
            unsafe { windows_sys::Win32::System::IO::CancelSynchronousIo(thread.as_raw_handle()) };
        }
        let mut panicked = false;
        for thread in self.threads.drain(..) {
            panicked |= thread.join().is_err();
        }
        self.collect()?;
        if !self.reserved.is_empty() {
            self.store
                .lock()
                .unwrap()
                .release(self.reserved.make_contiguous())?;
            self.reserved.clear();
        }
        self.store.lock().unwrap().flush(true)?;
        if panicked {
            return Err(anyhow!(
                "Copy worker terminated unexpectedly; claims remain recoverable"
            ));
        }
        Ok(())
    }
}
impl Drop for Workers {
    fn drop(&mut self) {
        if !self.threads.is_empty() {
            let _ = self.shutdown();
        }
    }
}

struct Runtime {
    ntfs: NtfsVolume,
    volume: Volume,
    journal_minimum: u64,
    next_journal: Instant,
    next_baseline: Instant,
    paused: bool,
}
/// The database also remembers drives that were removed from the configuration.
fn configured(store: &SharedStore, config: &Config) -> Result<Vec<Status>> {
    let mut statuses = store.lock().unwrap().status()?;
    statuses.retain(|s| {
        config
            .mappings
            .iter()
            .any(|m| m.local.eq_ignore_ascii_case(&s.local_root))
    });
    Ok(statuses)
}
/// How often to look for failed files, and how long ago they must have failed to be tried again.
const FAILED_CHECK: Duration = Duration::from_secs(3600);
const FAILED_SECONDS: i64 = 86400;
pub fn run(
    config: Arc<Config>,
    store: SharedStore,
    log: Arc<Log>,
    cancel: Cancellation,
    once: bool,
    snapshot: Arc<Mutex<Vec<Status>>>,
    live: (Arc<Traffic>, Arc<Budget>),
) -> Result<()> {
    let (traffic, budget) = live;
    if let Err(e) = crate::native::backup_privilege() {
        log.write("WARN", &format!("Backup privilege unavailable: {e}"));
    }
    let mut volumes = Vec::new();
    for mapping in &config.mappings {
        let mut ntfs = NtfsVolume::open(&mapping.local)?;
        let journal_minimum = mapping.journal_minimum();
        let journal = ntfs.ensure_journal(journal_minimum)?;
        // A small journal can be overwritten before it is read, which forces a full repair scan.
        match ntfs.enlarge_journal(journal_minimum) {
            Ok(Some((before, after))) => log.write(
                "INFO",
                &format!(
                    "Change journal on {} enlarged from {} to {} MiB",
                    ntfs.root,
                    before >> 20,
                    after >> 20
                ),
            ),
            Ok(None) => {}
            Err(e) => log.write(
                "WARN",
                &format!("Change journal on {} not enlarged: {e:#}", ntfs.root),
            ),
        }
        let mut volume = store.lock().unwrap().ensure_volume(
            mapping,
            &ntfs.serial,
            &ntfs.filesystem,
            journal,
        )?;
        if volume.journal != journal.id
            || volume.next_usn < journal.first
            || volume.next_usn > journal.next
        {
            let repair = volume.baseline == "complete" || volume.baseline == "repair";
            store.lock().unwrap().journal_gap(
                volume.id,
                journal,
                "Journal continuity lost; persistent repair required",
                repair,
            )?;
            volume.journal = journal.id;
            volume.next_usn = journal.next;
            volume.gap = true;
            if repair {
                volume.baseline = "repair".into();
                volume.cursor = 0;
            }
        } else if volume.gap && volume.baseline == "complete" {
            store.lock().unwrap().repair(volume.id)?;
            volume.baseline = "repair".into();
            volume.cursor = 0;
        }
        let state = &config.settings.state_file;
        ntfs.exclude_self(&[
            state.clone(),
            std::path::PathBuf::from(format!("{}-wal", state.display())),
            std::path::PathBuf::from(format!("{}-shm", state.display())),
            std::path::PathBuf::from(format!("{}-journal", state.display())),
            config.settings.log_file.clone(),
        ]);
        log.write(
            "INFO",
            &format!(
                "Ready: {} -> {}; baseline={}",
                volume.local, volume.remote, volume.baseline
            ),
        );
        volumes.push(Runtime {
            ntfs,
            volume,
            journal_minimum,
            next_journal: Instant::now(),
            next_baseline: Instant::now(),
            paused: false,
        });
    }
    *snapshot.lock().unwrap() = configured(&store, &config)?;
    if once {
        let copier = Copier::new(config.clone(), store.clone(), log.clone());
        let mut buffer = vec![0u8; BUFFER_SIZE];
        for volume in &mut volumes {
            discover(volume, &config, &store, &log)?;
            let jobs = store.lock().unwrap().claim(&[volume.volume.id], 1)?;
            for job in jobs {
                copier.process(
                    &CopyVolume {
                        volume: volume.volume.clone(),
                        root: Some(volume.ntfs.root_handle.clone()),
                    },
                    &job,
                    &mut buffer,
                    &cancel,
                )?;
            }
        }
        store.lock().unwrap().flush(true)?;
        return Ok(());
    }
    let copies = volumes
        .iter()
        .map(|v| CopyVolume {
            volume: v.volume.clone(),
            root: Some(v.ntfs.root_handle.clone()),
        })
        .collect();
    let mut workers = Workers::observed(
        config.clone(),
        store.clone(),
        log.clone(),
        copies,
        cancel.clone(),
        traffic,
        budget,
    )?;
    let mut status_at = Instant::now();
    let mut summary_at = Instant::now();
    let mut failed_at = Instant::now() + FAILED_CHECK;
    let result = (|| -> Result<()> {
        while !cancel.load(Ordering::Relaxed) {
            for volume in &mut volumes {
                discover(volume, &config, &store, &log)?;
            }
            store.lock().unwrap().flush(false)?;
            workers.schedule()?;
            if Instant::now() >= failed_at {
                store.lock().unwrap().retry_failed(FAILED_SECONDS)?;
                failed_at = Instant::now() + FAILED_CHECK;
            }
            if Instant::now() >= status_at {
                let statuses = configured(&store, &config)?;
                if Instant::now() >= summary_at {
                    for s in &statuses {
                        log.write("INFO",&format!("STATUS {} baseline={} pending={} retry={} copied={} journal_gap={}",s.local_root,s.baseline_state,s.pending,s.retrying,s.copied_files,s.journal_gap));
                    }
                    summary_at = Instant::now() + Duration::from_secs(300);
                }
                *snapshot.lock().unwrap() = statuses;
                status_at = Instant::now() + Duration::from_secs(5);
            }
            let now = Instant::now();
            let mut wait = Duration::from_secs(config.settings.idle_poll_seconds)
                .min(status_at.saturating_duration_since(now));
            for v in &volumes {
                wait = wait.min(v.next_journal.saturating_duration_since(now));
                if v.volume.baseline != "complete" {
                    wait = wait.min(v.next_baseline.saturating_duration_since(now));
                }
            }
            // Idle engines follow discovery/status timers; only buffered completions need the shorter flush timer.
            if store.lock().unwrap().has_completions() {
                wait = wait.min(Duration::from_millis(
                    config.settings.state_flush_milliseconds,
                ));
            }
            workers.wake.wait(wait.max(Duration::from_millis(1)));
        }
        Ok(())
    })();
    let shutdown = workers.shutdown();
    *snapshot.lock().unwrap() = configured(&store, &config)?;
    result.and(shutdown)
}
fn discover(runtime: &mut Runtime, config: &Config, store: &SharedStore, log: &Log) -> Result<()> {
    if Instant::now() >= runtime.next_journal {
        runtime.next_journal =
            Instant::now() + Duration::from_millis(config.settings.journal_poll_milliseconds);
        let attempt = (|| -> Result<()> {
            let current = runtime.ntfs.ensure_journal(runtime.journal_minimum)?;
            if runtime.volume.journal != current.id
                || runtime.volume.next_usn < current.first
                || runtime.volume.next_usn > current.next
            {
                let repair =
                    runtime.volume.baseline == "complete" || runtime.volume.baseline == "repair";
                store.lock().unwrap().journal_gap(
                    runtime.volume.id,
                    current,
                    "USN gap requires a repair pass",
                    repair,
                )?;
                runtime.ntfs.clear_exclusions();
                runtime.volume.journal = current.id;
                runtime.volume.next_usn = current.next;
                runtime.volume.gap = true;
                if repair {
                    runtime.volume.baseline = "repair".into();
                    runtime.volume.cursor = 0;
                }
            } else if runtime.volume.next_usn != current.next {
                let (next, entries) = runtime
                    .ntfs
                    .journal(runtime.volume.next_usn, runtime.volume.journal)?;
                store.lock().unwrap().persist_journal(
                    runtime.volume.id,
                    runtime.volume.journal,
                    next,
                    entries,
                )?;
                runtime.volume.next_usn = next;
                if next < current.next {
                    runtime.next_journal = Instant::now();
                }
            }
            Ok(())
        })();
        if let Err(e) = attempt {
            let message = format!("Journal deferred: {e:#}");
            store.lock().unwrap().error(runtime.volume.id, &message)?;
            log.write("WARN", &message);
        }
    }
    if runtime.volume.baseline != "complete" && Instant::now() >= runtime.next_baseline {
        runtime.next_baseline = Instant::now() + Duration::from_millis(250);
        let queued = store.lock().unwrap().baseline_count(runtime.volume.id)?;
        let limit = config.settings.max_pending_baseline_jobs;
        if runtime.paused {
            if queued >= limit * 3 / 4 {
                return Ok(());
            }
            runtime.paused = false;
        }
        if queued >= limit {
            runtime.paused = true;
            return Ok(());
        }
        let attempt = (|| -> Result<()> {
            let (cursor, entries, completed) = runtime.ntfs.mft(runtime.volume.cursor)?;
            let repair = runtime.volume.baseline == "repair";
            store.lock().unwrap().persist_mft(
                runtime.volume.id,
                cursor,
                &entries,
                completed,
                repair,
            )?;
            runtime.volume.cursor = cursor;
            if completed {
                if !repair && runtime.volume.gap {
                    store.lock().unwrap().repair(runtime.volume.id)?;
                    runtime.volume.cursor = 0;
                    runtime.volume.baseline = "repair".into();
                } else {
                    runtime.volume.baseline = "complete".into();
                    runtime.volume.gap = false;
                    log.write(
                        "INFO",
                        &format!("Baseline complete: {}", runtime.volume.local),
                    );
                }
            }
            Ok(())
        })();
        if let Err(e) = attempt {
            let message = format!("MFT deferred: {e:#}");
            store.lock().unwrap().error(runtime.volume.id, &message)?;
            log.write("WARN", &message);
        }
    }
    Ok(())
}
