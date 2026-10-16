//! Explicit bounded copy tests. Production configuration/state are never loaded.
use crate::{
    benchmark::{cpu_ms, memory},
    config::root_string,
    engine::Workers,
    selftest::{Fixture, digest},
};
use anyhow::{Context, Result, ensure};
use std::{
    cell::RefCell,
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, atomic::AtomicBool},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub struct Options {
    pub files: usize,
    pub size: usize,
    pub workers: usize,
    pub rate: f64,
    pub file_limit: u32,
    pub mixed: bool,
    pub legacy: bool,
    pub legacy_metadata: bool,
    pub relaxed: bool,
    pub turn_mib: u32,
    pub large_workers: usize,
    pub destination: Option<PathBuf>,
}
struct RemoteFolder {
    root: PathBuf,
    parent: PathBuf,
    token: String,
}
impl RemoteFolder {
    fn create(parent: &Path) -> Result<Self> {
        let text = parent.to_string_lossy();
        ensure!(
            text.starts_with("\\\\")
                && !text.starts_with("\\\\?\\")
                && parent.components().count() >= 3,
            "Benchmark destination must be an explicit UNC subfolder"
        );
        fs::create_dir_all(parent).context("Create dedicated benchmark parent")?;
        let token = format!(
            "steadysync-bench-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        );
        let root = parent.join(&token);
        fs::create_dir(&root).context("Create new, exclusively owned benchmark directory")?;
        fs::write(root.join(".steadysync-benchmark-owner"), &token)?;
        Ok(Self {
            root,
            parent: parent.to_owned(),
            token,
        })
    }
    fn cleanup(&self) -> Result<()> {
        ensure!(
            self.root.parent() == Some(self.parent.as_path())
                && self
                    .root
                    .file_name()
                    .is_some_and(|n| n == self.token.as_str())
                && fs::read_to_string(self.root.join(".steadysync-benchmark-owner"))? == self.token,
            "Refusing to clean a directory without matching benchmark ownership"
        );
        fs::remove_dir_all(&self.root).context("Remove only owned benchmark directory")
    }
}
impl Drop for RemoteFolder {
    fn drop(&mut self) {
        if self.root.exists() {
            if let Err(error) = self.cleanup() {
                eprintln!(
                    "Owned benchmark directory needs cleanup: {}: {error:#}",
                    self.root.display()
                );
            }
        }
    }
}

pub fn run(o: Options) -> Result<()> {
    ensure!(
        (1..=8192).contains(&o.files)
            && (1..=1024 * 1024).contains(&o.size)
            && (1..=8).contains(&o.workers)
            && (1..=8).contains(&o.large_workers)
            && o.turn_mib <= 1024,
        "Speed benchmark parameters out of bounds"
    );
    ensure!(
        (o.files as u64) * (o.size as u64) + if o.mixed { 128 * 1024 * 1024 } else { 0 }
            <= 256 * 1024 * 1024,
        "Speed benchmark payload is capped at 256 MiB per run"
    );
    let remote = o
        .destination
        .as_deref()
        .map(RemoteFolder::create)
        .transpose()?;
    let mut f = Fixture::new("speed-benchmark", |s| {
        s.copy_workers = o.workers;
        s.max_megabytes_per_second = o.rate;
        s.max_files_per_second = o.file_limit;
        s.copy_checkpoint_megabytes = 32;
        s.copy_turn_megabytes = if o.legacy { 0 } else { o.turn_mib };
        s.max_large_copy_workers = if o.legacy { 8 } else { o.large_workers };
        s.file_metadata_fast_path = !(o.legacy || o.legacy_metadata);
        s.flush_small_files = !o.relaxed;
    })?;
    f.config.settings.validate()?;
    if let Some(remote) = &remote {
        let config = Arc::make_mut(&mut f.config);
        config.mappings[0].remote = root_string(&remote.root);
        f.volume
            .volume
            .remote
            .clone_from(&config.mappings[0].remote);
        f.store.lock().unwrap().conn.execute(
            "UPDATE volumes SET remote_root=?1 WHERE id=?2",
            rusqlite::params![f.volume.volume.remote, f.volume.volume.id],
        )?;
    }
    let destination = Path::new(&f.volume.volume.remote).to_owned();
    let payload = (0..o.size).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    let mut entries = Vec::new();
    if o.mixed {
        use std::io::Write;
        let large = vec![0x6d; 1024 * 1024];
        for i in 0..2 {
            let name = format!("large/bulk{i}");
            let source = f.root.join("source").join(&name);
            fs::create_dir_all(source.parent().context("Bulk parent")?)?;
            let mut file = fs::File::create(source)?;
            for _ in 0..64 {
                file.write_all(&large)?;
            }
            drop(file);
            entries.push(f.entry(&name, i, 10));
        }
    }
    for i in 0..o.files {
        let name = format!("small/d{}/f{i}", i % 32);
        f.file(&name, &payload)?;
        entries.push(f.entry(&name, i as i64 + 2, 10));
    }
    for batch in entries.chunks(256) {
        f.enqueue(batch)?;
    }
    drop(payload);
    drop(entries);
    let small_ids = {
        let store = f.store.lock().unwrap();
        let mut statement = store
            .conn
            .prepare("SELECT id FROM jobs WHERE relative_path LIKE 'small/%'")?;
        statement
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, ())))?
            .collect::<std::result::Result<HashMap<_, _>, _>>()?
    };
    let completions = Rc::new(RefCell::new(Vec::with_capacity(o.files)));
    let observed = completions.clone();
    let started = Instant::now();
    let cpu_started = cpu_ms()?;
    let mut workers = Workers::start(
        f.config.clone(),
        f.store.clone(),
        f.log.clone(),
        vec![f.volume.clone()],
        Arc::new(AtomicBool::new(false)),
    )?;
    workers.completion_observer = Some(Box::new(move |id, at| {
        if small_ids.contains_key(&id) {
            observed
                .borrow_mut()
                .push(at.duration_since(started).as_secs_f64());
        }
    }));
    let mut peak = 0f64;
    let mut peak_bulk_workers = 0;
    let mut sample_at = Instant::now();
    loop {
        workers.schedule()?;
        peak_bulk_workers = peak_bulk_workers.max(workers.bulk_active());
        f.store.lock().unwrap().flush(false)?;
        if Instant::now() >= sample_at {
            peak = peak.max(memory()?.private_working_set_mib);
            sample_at = Instant::now() + Duration::from_millis(100);
        }
        if !workers.busy() {
            f.store.lock().unwrap().flush(true)?;
            if f.store.lock().unwrap().active_count(f.volume.volume.id)? == 0 {
                break;
            }
        }
        ensure!(
            started.elapsed() < Duration::from_secs(240),
            "Speed benchmark timed out"
        );
        workers.wake.wait(Duration::from_millis(10));
    }
    let elapsed = started.elapsed().as_secs_f64();
    let cpu = cpu_ms()? - cpu_started;
    let active_memory = memory()?;
    workers.shutdown()?;
    let status = f.store.lock().unwrap().status()?;
    ensure!(
        status[0].copied_files == (o.files + if o.mixed { 2 } else { 0 }) as i64,
        "Copy total mismatch"
    );
    for i in 0..o.files {
        let name = format!("small/d{}/f{i}", i % 32);
        let original = crate::native::source_path(&f.root.join("source").join(&name))?;
        let copied = crate::native::source_path(&destination.join(&name))?;
        ensure!(
            original.size == copied.size && original.modified == copied.modified,
            "NAS size/timestamp verification failed"
        );
        let attributes = windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_ARCHIVE;
        ensure!(
            original.attributes & attributes == copied.attributes & attributes,
            "NAS DOS-attribute verification failed"
        );
        ensure!(
            digest(&f.root.join("source").join(&name))? == digest(&destination.join(&name))?,
            "Small-file SHA-256 mismatch"
        );
    }
    if o.mixed {
        for i in 0..2 {
            let name = format!("large/bulk{i}");
            ensure!(
                digest(&f.root.join("source").join(&name))? == digest(&destination.join(&name))?,
                "Resumed large-file SHA-256 mismatch"
            );
        }
    }
    ensure!(
        !fs::read_to_string(&f.config.settings.log_file)?.contains("[WARN]"),
        "Benchmark had copy warnings; timing is invalid"
    );
    let times = completions.borrow();
    ensure!(
        times.len() == o.files,
        "Small-file completion observation mismatch"
    );
    let percentile = |fraction: f64| times[((times.len() - 1) as f64 * fraction).round() as usize];
    let report = serde_json::json!({
        "files":o.files,"bytes_per_file":o.size,"workers":o.workers,"mixed":o.mixed,
        "legacy":o.legacy,"legacy_metadata":o.legacy_metadata,"relaxed":o.relaxed,
        "turn_mib":o.turn_mib,"large_workers":o.large_workers,"rate_mib":o.rate,"file_limit":o.file_limit,
        "elapsed_seconds":elapsed,"files_per_second":(o.files+if o.mixed {2}else{0}) as f64/elapsed,
        "first_small_seconds":times[0],"median_small_seconds":percentile(0.5),"p95_small_seconds":percentile(0.95),
        "last_small_seconds":times[times.len()-1],"cpu_ms":cpu,"cpu_ms_per_file":cpu/o.files as f64,
        "active_memory":active_memory,"peak_private_working_set_mib":peak,
        "peak_bulk_workers":peak_bulk_workers,"build_version":env!("CARGO_PKG_VERSION"),
        "sha256_verified":true,"metadata_verified":true,"local_only":remote.is_none(),"destination":destination,
    });
    // All workers and file handles are closed before removing the uniquely owned fixture.
    drop(workers);
    drop(f);
    if let Some(remote) = remote {
        remote.cleanup()?;
    }
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}
