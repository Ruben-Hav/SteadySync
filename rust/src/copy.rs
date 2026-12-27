use crate::{
    bandwidth::{Budget, Pacer, write_chunk},
    config::Config,
    log::Log,
    model::{Entry, FILE, FOLDER, Job, MOVED_FOLDER, Source, Volume},
    native,
    rate::Traffic,
    store::{Resolved, Store},
};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::os::windows::fs::OpenOptionsExt;
use std::{
    collections::{HashSet, VecDeque},
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::GENERIC_READ,
    Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_SEQUENTIAL_SCAN, FILE_LIST_DIRECTORY,
    },
};

pub type SharedStore = Arc<Mutex<Store>>;
pub type Cancellation = Arc<AtomicBool>;
pub const BUFFER_SIZE: usize = 512 * 1024;
/// What is in a moved folder goes after new changes (100) and before the full scan (10).
/// Files go before folders, so that the queue doesn't have to hold a whole tree at once.
/// How often a refused file is tried again within a few minutes. After that it counts as failed,
/// and is only tried once a day and at every start.
const REFUSALS: u32 = 5;
const MOVED_FILE_PRIORITY: i64 = 50;
const MOVED_FOLDER_PRIORITY: i64 = 49;

pub struct Wake {
    pending: Mutex<bool>,
    ready: Condvar,
}
impl Wake {
    pub fn new() -> Self {
        Self {
            pending: Mutex::new(false),
            ready: Condvar::new(),
        }
    }
    pub fn signal(&self) {
        *self.pending.lock().unwrap() = true;
        self.ready.notify_all()
    }
    pub fn wait(&self, duration: Duration) {
        let pending = self.pending.lock().unwrap();
        let (mut pending, _) = self
            .ready
            .wait_timeout_while(pending, duration, |pending| !*pending)
            .unwrap();
        *pending = false;
    }
}
struct Window {
    start: Instant,
    used: u64,
}
pub struct Limiter {
    bytes: Mutex<Pacer>,
    files: Mutex<Window>,
    budget: Arc<Budget>,
    file_limit: u64,
}
impl Limiter {
    pub fn new(config: &Config, budget: Arc<Budget>) -> Self {
        Self {
            bytes: Mutex::new(Pacer::new(Instant::now())),
            files: Mutex::new(Window {
                start: Instant::now(),
                used: 0,
            }),
            budget,
            file_limit: config.settings.max_files_per_second as u64,
        }
    }
    fn wait(
        window: &Mutex<Window>,
        limit: u64,
        mut amount: u64,
        cancel: &AtomicBool,
    ) -> Result<()> {
        while amount > 0 {
            ensure!(!cancel.load(Ordering::Relaxed), "Copy cancelled");
            let mut w = window.lock().unwrap();
            if w.start.elapsed() >= Duration::from_secs(1) {
                w.start = Instant::now();
                w.used = 0;
            }
            let admitted = amount.min(limit.saturating_sub(w.used));
            w.used += admitted;
            amount -= admitted;
            if amount == 0 {
                return Ok(());
            }
            let delay = Duration::from_secs(1)
                .saturating_sub(w.start.elapsed())
                .min(Duration::from_millis(50));
            drop(w);
            std::thread::sleep(delay);
        }
        Ok(())
    }
    fn file(&self, cancel: &AtomicBool) -> Result<()> {
        Self::wait(&self.files, self.file_limit, 1, cancel)
    }
    fn bytes(&self, maximum: usize, cancel: &AtomicBool) -> Result<usize> {
        loop {
            ensure!(!cancel.load(Ordering::Relaxed), "Copy cancelled");
            let rate = self.budget.rate();
            let amount = maximum.min(write_chunk(rate));
            let delay = self
                .bytes
                .lock()
                .unwrap()
                .delay(Instant::now(), rate, amount);
            match delay {
                None => return Ok(amount),
                Some(delay) => std::thread::sleep(delay),
            }
        }
    }
}

#[derive(Clone)]
pub struct CopyVolume {
    pub volume: Volume,
    pub root: Option<Arc<File>>,
}
impl CopyVolume {
    pub fn resolve(&self, job: &Job) -> Result<Option<Source>> {
        match (&self.root, &job.reference) {
            (Some(root), Some(reference)) => native::resolve(root, reference),
            _ => {
                let relative = job
                    .relative
                    .as_deref()
                    .context("Job has neither file identity nor a relative path")?;
                ensure!(
                    safe_relative(Path::new(relative)),
                    "Invalid relative source path"
                );
                match native::source_path(&Path::new(&self.volume.local).join(relative)) {
                    Ok(s) => Ok(Some(s)),
                    Err(e) if matches!(native::os_error(&e), Some(2 | 3)) => Ok(None),
                    Err(e) => Err(e),
                }
            }
        }
    }
}
struct DirectoryCache {
    known: HashSet<PathBuf>,
    order: VecDeque<PathBuf>,
    limit: usize,
}
impl DirectoryCache {
    fn ensure(&mut self, path: &Path) -> Result<()> {
        if self.known.contains(path) {
            return Ok(());
        }
        fs::create_dir_all(path)?;
        if self.limit > 0 {
            if self.order.len() >= self.limit {
                if let Some(old) = self.order.pop_front() {
                    self.known.remove(&old);
                }
            }
            self.order.push_back(path.to_owned());
            self.known.insert(path.to_owned());
        }
        Ok(())
    }
    fn invalidate(&mut self) {
        self.known.clear();
        self.order.clear();
    }
}
pub struct Copier {
    config: Arc<Config>,
    store: SharedStore,
    log: Arc<Log>,
    limiter: Limiter,
    traffic: Arc<Traffic>,
    directories: Mutex<DirectoryCache>,
    destinations: Mutex<HashSet<String>>,
    destination_wake: Condvar,
    large_active: AtomicUsize,
}
struct BulkLease<'a>(&'a AtomicUsize);
impl Drop for BulkLease<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}
impl Copier {
    pub fn new(config: Arc<Config>, store: SharedStore, log: Arc<Log>) -> Self {
        let budget = Arc::new(Budget::new(&config, false));
        Self::observed(config, store, log, Arc::new(Traffic::default()), budget)
    }
    pub fn observed(
        config: Arc<Config>,
        store: SharedStore,
        log: Arc<Log>,
        traffic: Arc<Traffic>,
        budget: Arc<Budget>,
    ) -> Self {
        let limit = config.settings.directory_cache_entries;
        Self {
            limiter: Limiter::new(&config, budget),
            traffic,
            config,
            store,
            log,
            directories: Mutex::new(DirectoryCache {
                known: HashSet::new(),
                order: VecDeque::new(),
                limit,
            }),
            destinations: Mutex::new(HashSet::new()),
            destination_wake: Condvar::new(),
            large_active: AtomicUsize::new(0),
        }
    }
    pub fn bulk_slots(&self) -> usize {
        self.config
            .settings
            .max_large_copy_workers
            .min(self.config.settings.copy_workers)
            .saturating_sub(self.large_active.load(Ordering::Acquire))
    }
    pub fn bulk_active(&self) -> usize {
        self.large_active.load(Ordering::Acquire)
    }
    pub fn process(
        &self,
        volume: &CopyVolume,
        job: &Job,
        buffer: &mut [u8],
        cancel: &AtomicBool,
    ) -> Result<()> {
        match self.process_inner(volume, job, buffer, cancel) {
            Ok(()) => Ok(()),
            Err(_) if cancel.load(Ordering::Relaxed) => {
                self.store
                    .lock()
                    .unwrap()
                    .release(std::slice::from_ref(job))?;
                Ok(())
            }
            Err(e) if e.downcast_ref::<rusqlite::Error>().is_some() => Err(e),
            Err(e) => {
                let message = format!("{e:#}");
                let code = native::os_error(&e);
                self.log.write(
                    "WARN",
                    &format!("{}: {message}", job.relative.as_deref().unwrap_or(&job.key)),
                );
                self.directories.lock().unwrap().invalidate();
                // Recheck the source; missing destinations or a disconnected NAS must retain work.
                let disappeared = matches!(volume.resolve(job), Ok(None));
                let mut store = self.store.lock().unwrap();
                // Skipping a folder would skip everything in it, so that is tried again.
                if matches!(code, Some(32 | 33)) && job.kind != MOVED_FOLDER {
                    store.complete(job, 0, false, true)?
                } else if disappeared {
                    store.complete(job, 0, false, false)?
                } else if code == Some(5) && job.attempts >= REFUSALS {
                    store.fail(job, &message)?
                } else {
                    store.retry(job.id, &message, (5i64 << job.attempts.min(8)).min(3600))?;
                    store.error(job.volume, &message)?;
                }
                Ok(())
            }
        }
    }
    fn process_inner(
        &self,
        volume: &CopyVolume,
        job: &Job,
        buffer: &mut [u8],
        cancel: &AtomicBool,
    ) -> Result<()> {
        ensure!(
            matches!(job.kind, FILE | FOLDER | MOVED_FOLDER),
            "Unknown job kind {}",
            job.kind
        );
        self.limiter.file(cancel)?;
        let Some(source) = volume.resolve(job)? else {
            return self.store.lock().unwrap().complete(job, 0, false, false);
        };
        let Some(relative) = relative_path(Path::new(&volume.volume.local), &source.path)? else {
            return self.store.lock().unwrap().complete(job, 0, false, false);
        };
        if self.ignored(&source.path, &relative)
            || source.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        {
            return self.store.lock().unwrap().complete(job, 0, false, false);
        }
        let large = !source.directory
            && source.size > self.config.settings.small_file_megabytes as i64 * 1024 * 1024;
        self.store.lock().unwrap().classify(job, large)?;
        let _bulk = if large {
            let limit = self
                .config
                .settings
                .max_large_copy_workers
                .min(self.config.settings.copy_workers);
            if self
                .large_active
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                    (n < limit).then_some(n + 1)
                })
                .is_err()
            {
                return self.store.lock().unwrap().yield_copy(job, None);
            }
            Some(BulkLease(&self.large_active))
        } else {
            None
        };
        let destination = Path::new(&volume.volume.remote).join(&relative);
        let key = plain(&destination).to_lowercase();
        let _lease = self.destination_lease(key, cancel)?;
        if source.directory {
            self.directories.lock().unwrap().ensure(&destination)?;
            if job.kind == MOVED_FOLDER {
                self.queue_contents(job, &source.path, cancel)?;
            }
            return self.store.lock().unwrap().complete(job, 0, false, false);
        }
        if destination_matches(&destination, &source) {
            return self.store.lock().unwrap().complete(job, 0, false, false);
        }
        self.directories
            .lock()
            .unwrap()
            .ensure(destination.parent().context("Destination parent")?)?;
        let generated = temporary_name(&destination, job);
        let temporary = job
            .temporary
            .as_deref()
            .map(PathBuf::from)
            .filter(|p| {
                p.file_name() == generated.file_name()
                    && relative_path(Path::new(&volume.volume.remote), p)
                        .ok()
                        .flatten()
                        .is_some()
            })
            .unwrap_or(generated);
        if let Some(previous) = job.temporary.as_deref().map(Path::new) {
            if !plain(previous).eq_ignore_ascii_case(&plain(&temporary)) {
                retire_previous_temp(Path::new(&volume.volume.remote), previous, &temporary)?;
            }
        }
        let metadata_matches = job.expected_size == Some(source.size)
            && job.expected_modified == Some(source.modified);
        let mut partial = if metadata_matches {
            fs::metadata(&temporary)
                .map(|m| (m.len() as i64).min(job.partial))
                .unwrap_or(0)
        } else {
            0
        };
        if partial < 0 || partial > source.size {
            partial = 0
        }
        self.store.lock().unwrap().resolved(
            job.id,
            Resolved {
                relative: relative.to_string_lossy().into_owned(),
                size: source.size,
                modified: source.modified,
                temporary: temporary.to_string_lossy().into_owned(),
                partial,
            },
        );
        let mut input = native::open(
            &source.path,
            GENERIC_READ,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_SEQUENTIAL_SCAN | FILE_FLAG_OPEN_REPARSE_POINT,
        )?;
        let opening = if volume.root.is_some() {
            native::file_usn(&input)
        } else {
            None
        };
        let current = native::source_from_file(&input, source.path.clone())?;
        if current.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || current.size != source.size
            || current.modified != source.modified
            || opening.is_some_and(|usn| usn > job.usn)
        {
            safe_delete_temp(&temporary);
            return self.store.lock().unwrap().changed(
                job.id,
                opening.unwrap_or(job.usn.saturating_add(1)),
                "Source changed before copying",
            );
        }
        let fast = self.config.settings.file_metadata_fast_path;
        let (mut output, fresh) = open_temporary(&temporary, fast && partial == 0)?;
        ensure!(
            native::source_from_file(&output, temporary.clone())?.attributes
                & FILE_ATTRIBUTE_REPARSE_POINT
                == 0,
            "Temporary file must not be a reparse point"
        );
        if !fresh {
            output.set_len(partial as u64)?;
        }
        if partial > 0 || !fast {
            input.seek(SeekFrom::Start(partial as u64))?;
            output.seek(SeekFrom::Start(partial as u64))?;
        }
        let mut completed = partial;
        let mut checkpoint = partial;
        let checkpoint_bytes = self.config.settings.copy_checkpoint_megabytes as i64 * 1024 * 1024;
        let turn_start = partial;
        let turn_bytes = self.config.settings.copy_turn_megabytes as i64 * 1024 * 1024;
        loop {
            ensure!(!cancel.load(Ordering::Relaxed), "Copy cancelled");
            let n = read_snapshot_prefix(&mut input, buffer, source.size - completed)?;
            if n == 0 {
                break;
            }
            let mut offset = 0;
            while offset < n {
                let amount = self.limiter.bytes(n - offset, cancel)?;
                output.write_all(&buffer[offset..offset + amount])?;
                self.traffic.written(amount);
                offset += amount;
            }
            completed += n as i64;
            let yield_turn = large
                && turn_bytes > 0
                && completed < source.size
                && completed - turn_start >= turn_bytes;
            if completed - checkpoint >= checkpoint_bytes || yield_turn {
                output.sync_all()?;
                if yield_turn {
                    if let Some(usn) = changed_source(volume, &input, &source, job, opening)? {
                        drop(output);
                        safe_delete_temp(&temporary);
                        return self.store.lock().unwrap().changed(
                            job.id,
                            usn,
                            "Source changed while copying before yield",
                        );
                    }
                    drop(output);
                    return self.store.lock().unwrap().yield_copy(job, Some(completed));
                }
                self.store.lock().unwrap().partial(job.id, completed)?;
                checkpoint = completed;
            }
        }
        let attributes_applied = if fast {
            native::set_copy_metadata(&output, source.modified, source.attributes)?
        } else {
            native::set_modified(&output, source.modified)?;
            false
        };
        if large || self.config.settings.flush_small_files {
            output.sync_all()?;
        }
        if let Some(usn) = changed_source(volume, &input, &source, job, opening)?
            .or_else(|| (completed != source.size).then_some(job.usn.saturating_add(1)))
        {
            drop(output);
            safe_delete_temp(&temporary);
            return self
                .store
                .lock()
                .unwrap()
                .changed(job.id, usn, "Source changed while copying");
        }
        // Timestamp and data were flushed together before the version check and replacement.
        drop(output);
        native::replace(&temporary, &destination)?;
        if !attributes_applied
            || source.attributes & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_READONLY
                != 0
        {
            native::attributes(&destination, source.attributes);
        }
        self.store
            .lock()
            .unwrap()
            .complete(job, source.size, true, false)?;
        self.traffic.completed();
        Ok(())
    }
    /// Windows only reports that the folder itself has moved, not what is in it.
    fn queue_contents(&self, job: &Job, folder: &Path, cancel: &AtomicBool) -> Result<()> {
        let folder = native::open(
            folder,
            FILE_LIST_DIRECTORY,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
        )?;
        native::folder_contents(&folder, |children| {
            ensure!(!cancel.load(Ordering::Relaxed), "Copy cancelled");
            let entries: Vec<_> = children
                .into_iter()
                .filter(|child| child.attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0)
                .map(|child| {
                    let folder = child.attributes & FILE_ATTRIBUTE_DIRECTORY != 0;
                    let (kind, priority) = if folder {
                        (MOVED_FOLDER, MOVED_FOLDER_PRIORITY)
                    } else {
                        (FILE, MOVED_FILE_PRIORITY)
                    };
                    Entry {
                        key: format!("F:{}", child.reference),
                        reference: Some(child.reference),
                        usn: job.usn,
                        kind,
                        relative: None,
                        priority,
                        reason: 0,
                    }
                })
                .collect();
            self.store.lock().unwrap().queue(job.volume, &entries)
        })
    }
    fn ignored(&self, path: &Path, relative: &Path) -> bool {
        let source = plain(path).to_lowercase();
        for p in [
            &self.config.settings.state_file,
            &self.config.settings.log_file,
        ] {
            let own = plain(p).to_lowercase();
            if source == own
                || source.starts_with(&(own.clone() + "-"))
                || source.starts_with(&(own + "\\"))
            {
                return true;
            }
        }
        relative.components().any(|c| {
            self.config
                .ignored
                .contains(&c.as_os_str().to_string_lossy().to_lowercase())
        })
    }
    fn destination_lease(&self, key: String, cancel: &AtomicBool) -> Result<DestinationLease<'_>> {
        let mut active = self.destinations.lock().unwrap();
        while active.contains(&key) {
            ensure!(!cancel.load(Ordering::Relaxed), "Copy cancelled");
            active = self
                .destination_wake
                .wait_timeout(active, Duration::from_millis(50))
                .unwrap()
                .0;
        }
        active.insert(key.clone());
        Ok(DestinationLease { owner: self, key })
    }
}
fn changed_source(
    volume: &CopyVolume,
    input: &File,
    source: &Source,
    job: &Job,
    opening: Option<i64>,
) -> Result<Option<i64>> {
    let closing = if volume.root.is_some() {
        native::file_usn(input)
    } else {
        None
    };
    let current = native::source_from_file(input, source.path.clone())?;
    let present = volume.resolve(job)?.is_some_and(|s| {
        s.size == source.size
            && s.modified == source.modified
            && plain(&s.path).eq_ignore_ascii_case(&plain(&source.path))
    });
    Ok((current.size != source.size
        || current.modified != source.modified
        || !present
        || (opening.is_some() && closing.is_some() && opening != closing))
        .then_some(closing.unwrap_or(job.usn.saturating_add(1))))
}
/// An append-only producer must not extend this copy indefinitely or bypass bulk limits.
pub(crate) fn read_snapshot_prefix(
    input: &mut impl Read,
    buffer: &mut [u8],
    remaining: i64,
) -> std::io::Result<usize> {
    if remaining <= 0 {
        return Ok(0);
    }
    let length = usize::try_from(remaining)
        .unwrap_or(usize::MAX)
        .min(buffer.len());
    input.read(&mut buffer[..length])
}
fn open_temporary(path: &Path, create_new: bool) -> Result<(File, bool)> {
    if create_new {
        match OpenOptions::new()
            .create_new(true)
            .write(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
        {
            Ok(file) => return Ok((file, true)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok((
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?,
        false,
    ))
}
struct DestinationLease<'a> {
    owner: &'a Copier,
    key: String,
}
impl Drop for DestinationLease<'_> {
    fn drop(&mut self) {
        self.owner.destinations.lock().unwrap().remove(&self.key);
        self.owner.destination_wake.notify_one();
    }
}
pub fn plain(path: &Path) -> String {
    let text = path.to_string_lossy();
    if let Some(t) = text.strip_prefix("\\\\?\\UNC\\") {
        format!("\\\\{t}")
    } else {
        text.strip_prefix("\\\\?\\").unwrap_or(&text).to_owned()
    }
}
pub fn relative_path(root: &Path, path: &Path) -> Result<Option<PathBuf>> {
    let root = plain(&native::full_path(root)?);
    let path = plain(&native::full_path(path)?);
    let root = root.trim_end_matches(['\\', '/']);
    if root.eq_ignore_ascii_case(path.trim_end_matches(['\\', '/'])) {
        return Ok(Some(PathBuf::new()));
    }
    if path.len() <= root.len()
        || !path.is_char_boundary(root.len())
        || !path[..root.len()].eq_ignore_ascii_case(root)
        || !matches!(path.as_bytes()[root.len()], b'\\' | b'/')
    {
        return Ok(None);
    }
    let relative = PathBuf::from(&path[root.len() + 1..]);
    Ok(safe_relative(&relative).then_some(relative))
}
fn safe_relative(path: &Path) -> bool {
    path.components().all(|c| {
        matches!(
            c,
            std::path::Component::Normal(_) | std::path::Component::CurDir
        )
    })
}
fn destination_matches(path: &Path, source: &Source) -> bool {
    native::source_path(path).is_ok_and(|s| {
        !s.directory
            && s.attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0
            && s.size == source.size
            && (s.modified - source.modified).abs() <= 20_000_000
    })
}
pub fn temporary_name(destination: &Path, job: &Job) -> PathBuf {
    let raw = job
        .reference
        .as_deref()
        .unwrap_or(&job.key)
        .replace(':', "");
    let identity = if raw.chars().all(|c| c.is_ascii_alphanumeric()) {
        raw
    } else {
        Sha256::digest(raw.as_bytes())
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect()
    };
    let identity = identity
        .chars()
        .rev()
        .take(20)
        .collect::<String>()
        .chars()
        .rev()
        .collect::<String>();
    let mut name = destination.as_os_str().to_owned();
    name.push(format!(".steadysync-partial-{identity}-{:X}", job.usn));
    PathBuf::from(name)
}
fn safe_delete_temp(path: &Path) {
    if path
        .file_name()
        .is_some_and(|p| p.to_string_lossy().contains(".steadysync-partial-"))
    {
        let _ = fs::remove_file(path);
    }
}
fn retire_previous_temp(root: &Path, previous: &Path, current: &Path) -> Result<()> {
    let marker = ".steadysync-partial-";
    let current_name = current
        .file_name()
        .context("Temporary filename")?
        .to_string_lossy();
    let identity = current_name
        .rsplit_once(marker)
        .and_then(|(_, tail)| tail.rsplit_once('-'))
        .map(|(identity, _)| identity);
    let previous_name = previous
        .file_name()
        .context("Previous temporary filename")?
        .to_string_lossy();
    let valid = previous_name
        .rsplit_once(marker)
        .and_then(|(_, tail)| tail.rsplit_once('-'))
        .is_some_and(|(old_identity, usn)| {
            Some(old_identity) == identity
                && !usn.is_empty()
                && usn.chars().all(|c| c.is_ascii_hexdigit())
        });
    ensure!(
        valid && relative_path(root, previous)?.is_some(),
        "Refusing to remove an unrecognized previous temporary file"
    );
    match fs::remove_file(previous) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}
