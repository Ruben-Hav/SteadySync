//! Local-only scenarios. No production config, state database, volume scan or NAS path is loaded.
use crate::{
    config::{Config, Mapping, Settings, root_string},
    copy::{BUFFER_SIZE, Copier, CopyVolume, SharedStore},
    engine::Workers,
    log::Log,
    model::{Entry, FOLDER, Job, Journal, MOVED_FOLDER, Status},
    native,
    store::{Resolved, Store},
};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

static UNIQUE: AtomicU64 = AtomicU64::new(0);
pub struct Fixture {
    pub root: PathBuf,
    pub config: Arc<Config>,
    pub store: SharedStore,
    pub volume: CopyVolume,
    pub log: Arc<Log>,
    _cleanup: Cleanup,
}
// Declared last in Fixture so file/database handles close before cleanup.
struct Cleanup {
    root: PathBuf,
    base: PathBuf,
}
impl Drop for Cleanup {
    fn drop(&mut self) {
        if std::thread::panicking() || std::env::var_os("STEADYSYNC_KEEP_TEST_DATA").is_some() {
            return;
        }
        if self.root.is_absolute() && self.root.starts_with(&self.base) && self.root != self.base {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}
impl Fixture {
    pub fn new(label: &str, modify: impl FnOnce(&mut Settings)) -> Result<Self> {
        let base = std::env::var_os("STEADYSYNC_TEST_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("SteadySync/CrossDevice"));
        let base = native::full_path(&base)?;
        ensure!(
            base.to_string_lossy().as_bytes().get(1) == Some(&b':')
                && base.components().any(|c| c
                    .as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case("CrossDevice")),
            "Test data must be on a local drive under a CrossDevice directory"
        );
        let root = base.join(format!(
            "{label}-{}-{}",
            std::process::id(),
            UNIQUE.fetch_add(1, Ordering::Relaxed)
        ));
        let root = native::full_path(&root)?;
        ensure!(!root.exists(), "Test directory already exists");
        fs::create_dir_all(root.join("source"))?;
        fs::create_dir_all(root.join("destination"))?;
        let mut settings = Settings {
            state_file: root.join("state.db"),
            log_file: root.join("sync.log"),
            max_megabytes_per_second: 256.0,
            max_files_per_second: 100_000,
            copy_checkpoint_megabytes: 1,
            change_debounce_seconds: 0,
            ..Settings::default()
        };
        modify(&mut settings);
        let mapping = Mapping {
            local: root_string(&root.join("source")),
            remote: root_string(&root.join("destination")),
            journal_megabytes: None,
        };
        let config = Arc::new(Config {
            settings,
            mappings: vec![mapping.clone()],
            ignored: crate::config::ignored_folders(vec!["CrossDevice".into()]),
        });
        let mut store = Store::open(&config.settings.state_file, &config.settings)?;
        let volume = store.ensure_volume(
            &mapping,
            "TEST-RUST",
            "NTFS",
            Journal {
                id: 7,
                first: 0,
                next: 100,
            },
        )?;
        let log = Arc::new(Log::open(&config.settings.log_file)?);
        Ok(Self {
            root: root.clone(),
            config,
            store: Arc::new(Mutex::new(store)),
            volume: CopyVolume { volume, root: None },
            log,
            _cleanup: Cleanup {
                root: root.clone(),
                base,
            },
        })
    }
    pub fn entry(&self, path: &str, usn: i64, priority: i64) -> Entry {
        Entry {
            key: format!("P:{path}"),
            reference: None,
            usn,
            kind: 1,
            relative: Some(path.into()),
            priority,
            reason: 1,
        }
    }
    pub fn enqueue(&self, entries: &[Entry]) -> Result<()> {
        self.store
            .lock()
            .unwrap()
            .persist_mft(self.volume.volume.id, 1, entries, false, false)
    }
    pub fn claim(&self) -> Result<Job> {
        self.store
            .lock()
            .unwrap()
            .claim(&[self.volume.volume.id], 1)?
            .pop()
            .context("Expected a ready job")
    }
    pub fn copier(&self) -> Copier {
        Copier::new(self.config.clone(), self.store.clone(), self.log.clone())
    }
    pub fn file(&self, path: &str, bytes: &[u8]) -> Result<()> {
        let path = self.root.join("source").join(path);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, bytes)?;
        Ok(())
    }
}
type Scenario = (&'static str, fn() -> Result<()>);
pub fn run() -> Result<()> {
    let scenarios: [Scenario; 22] = [
        ("configuration / path boundaries", configuration),
        ("2.0 migration / durable claims / counters", migration),
        ("journal handoff / rollback / fairness", queue),
        ("changed destination starts a full scan", moved_destination),
        ("coalescing / filtering / cooldown persistence", journal),
        ("USN v2/v3 parsing / malformed records", records),
        ("bounded workers / content and timestamps", workers),
        ("checkpoint restart / damaged temporary tail", resume),
        ("changing source preserves previous backup", changing),
        ("cancelled copy resumes durable prefix", cancellation),
        ("locked / missing files and destination failures", failures),
        ("refused files are tried again", refused),
        ("source exclusions / Unicode / long paths", paths),
        ("names that are not valid Unicode", broken_names),
        ("native file-ID copy / reparse exclusion", identities),
        ("contents of moved folders", moved_folder),
        ("copy turns / restart / replacement cleanup", copy_turns),
        (
            "growing source cannot extend captured copy extent",
            growing_extent,
        ),
        (
            "mixed workers / small-file latency / bulk limit",
            parallel_mix,
        ),
        (
            "indexed copy lanes / bulk and baseline fairness",
            copy_lanes,
        ),
        (
            "metadata fast path / read-only / strict and relaxed",
            copy_metadata,
        ),
        ("native tray initialization and shutdown", tray),
    ];
    let started = Instant::now();
    for (name, scenario) in scenarios {
        scenario().with_context(|| name)?;
        println!("PASS {name}");
    }
    println!(
        "SteadySync self-test passed ({} scenarios, {:.2}s).",
        scenarios.len(),
        started.elapsed().as_secs_f64()
    );
    Ok(())
}
fn configuration() -> Result<()> {
    let f = Fixture::new("config", |_| {})?;
    let text = format!(
        "[settings]\nstate_file = 'state.db'\nlog_file = '%TEMP%\\steadysync-test.log'\n[[mappings]]\nlocal = '{}'\nremote = '{}'\n[ignore]\ndirectories = ['CrossDevice']\n",
        f.volume.volume.local, f.volume.volume.remote
    );
    let path = f.root.join("config.toml");
    fs::write(&path, &text)?;
    let loaded = Config::load(&path)?;
    ensure!(
        loaded.settings.state_file == f.root.join("state.db"),
        "Relative config state resolution"
    );
    ensure!(
        loaded.ignored.contains("crossdevice"),
        "Case-insensitive ignore configuration"
    );
    ensure!(
        loaded.ignored.contains("neardiskcache") && loaded.ignored.contains("$recycle.bin"),
        "NearDisk's cache and the Recycle Bin are skipped without being in the configuration"
    );
    fs::write(
        &path,
        text.replace("[settings]", "[settings]\ncopy_workers = 9"),
    )?;
    ensure!(
        Config::load(&path).is_err(),
        "Invalid worker count accepted"
    );
    let system = std::env::var("SystemDrive")?;
    let minimum = |local: &str, journal_megabytes| {
        Mapping {
            local: local.into(),
            remote: String::new(),
            journal_megabytes,
        }
        .journal_minimum()
            >> 20
    };
    ensure!(
        minimum(&format!("{}\\", system.to_lowercase()), None) == 512
            && minimum("?:\\", None) == 0
            && minimum(&format!("{system}\\"), Some(0)) == 0
            && minimum("?:\\", Some(128)) == 128,
        "Change journal minimum per drive"
    );
    for (megabytes, valid) in [
        (0, true),
        (32, true),
        (4096, true),
        (31, false),
        (4097, false),
    ] {
        let line = format!("\njournal_megabytes = {megabytes}\n[ignore]");
        fs::write(&path, text.replace("\n[ignore]", &line))?;
        let loaded = Config::load(&path);
        ensure!(
            loaded.is_ok() == valid
                && loaded.is_ok_and(|c| c.mappings[0].journal_megabytes == Some(megabytes))
                    == valid,
            "journal_megabytes = {megabytes}"
        );
    }
    ensure!(
        crate::copy::relative_path(Path::new("C:\\a"), Path::new("C:\\ab\\b"))?.is_none(),
        "Sibling path escaped source root"
    );
    ensure!(
        crate::copy::relative_path(Path::new("C:\\a"), Path::new("C:\\a\\..\\b"))?.is_none(),
        "Parent traversal escaped source root"
    );
    Ok(())
}
fn migration() -> Result<()> {
    let f = Fixture::new("migration", |_| {})?;
    let path = f.root.join("old.db");
    {
        let c = rusqlite::Connection::open(&path)?;
        c.execute_batch(include_str!("sql/schema.sql"))?;
        c.execute("INSERT INTO volumes(id,local_root,remote_root,volume_serial,filesystem,journal_id,next_usn,updated_utc) VALUES(1,'C:\\','\\\\test\\backup','TEST','NTFS','18446744073709551615',77,'2026-01-01T00:00:00.0000000Z')",[])?;
        c.execute("INSERT INTO jobs(volume_id,source_key,file_reference,source_usn,kind,state,priority,expected_size,expected_modified_ticks,partial_bytes,temporary_name,created_utc,updated_utc) VALUES(1,'old','0000000000000001',5,1,'in_progress',10,10000,12345,4096,'test.steadysync-partial-old','2026-01-01','2026-01-01')",[])?;
    }
    let mut s = Store::open(&path, &f.config.settings)?;
    let job = s.claim(&[1], 1)?.pop().unwrap();
    ensure!(
        job.partial == 4096 && job.expected_size == Some(10000),
        "Migration discarded a valid durable prefix"
    );
    ensure!(s.active_count(1)? == 1, "Migrated counters");
    s.retry(job.id, "temporary failure", 3600)?;
    ensure!(s.claim(&[1], 1)?.is_empty(), "Future retry claimed early");
    let before = fs::read(&path)?;
    let ro = Store::read_only(&path)?;
    ensure!(ro.status()?[0].retrying == 1, "Read-only status");
    drop(ro);
    ensure!(
        fs::read(&path)? == before,
        "Read-only status changed database"
    );
    // Every drive is scanned once more after updating from a version that missed moved folders.
    for (state, scan_from) in [("complete", 500), ("running", 500), ("repair", 0)] {
        for (version, again) in [(0, true), (1, false)] {
            s.conn.execute(
                "UPDATE volumes SET baseline_state=?,mft_cursor='500',journal_gap=0",
                [state],
            )?;
            s.conn
                .execute_batch(&format!("PRAGMA user_version={version};"))?;
            s = Store::open(&path, &f.config.settings)?;
            let status = s.status()?.remove(0);
            let cursor = if again { scan_from } else { 500 };
            ensure!(
                status.journal_gap == again
                    && status.baseline_state == state
                    && status.mft_cursor == cursor.to_string(),
                "Scan once more after updating: {state}, version {version}"
            );
        }
    }
    Ok(())
}
fn moved_destination() -> Result<()> {
    let f = Fixture::new("moved", |_| {})?;
    let volume = f.volume.volume.id;
    f.enqueue(&[f.entry("big", 1, 10)])?;
    let mut s = f.store.lock().unwrap();
    s.persist_mft(volume, 500, &[], true, false)?;
    let job = s.claim(&[volume], 1)?.remove(0);
    s.partial(job.id, 4096)?;
    s.release(&[job])?;
    ensure!(
        s.status()?[0].partial_bytes == 4096,
        "Partial copy recorded"
    );
    let journal = Journal {
        id: 7,
        first: 0,
        next: 100,
    };
    let mut mapping = f.config.mappings[0].clone();
    let same = s.ensure_volume(&mapping, "TEST-RUST", "NTFS", journal)?;
    ensure!(
        same.baseline == "complete" && same.cursor == 500 && s.status()?[0].partial_bytes == 4096,
        "An unchanged destination keeps its progress"
    );
    mapping.remote = root_string(&f.root.join("elsewhere"));
    let moved = s.ensure_volume(&mapping, "TEST-RUST", "NTFS", journal)?;
    let status = s.status()?.remove(0);
    ensure!(
        moved.id == volume && moved.remote == mapping.remote && moved.cursor == 0,
        "Same drive, new destination, scan from the start"
    );
    ensure!(
        moved.baseline == "repair" && status.baseline_state == "repair",
        "New destination needs a full scan"
    );
    ensure!(
        status.partial_bytes == 0 && status.pending == 1,
        "Partial copy at the old destination is not reused"
    );
    Ok(())
}
fn queue() -> Result<()> {
    let f = Fixture::new("queue", |_| {})?;
    f.enqueue(&[f.entry("one", 1, 10)])?;
    let first = f.claim()?;
    f.store
        .lock()
        .unwrap()
        .persist_journal(first.volume, 7, 200, vec![f.entry("one", 2, 100)])?;
    {
        let mut s = f.store.lock().unwrap();
        s.complete(&first, 10, true, false)?;
        s.flush(true)?;
    }
    let newer = f.claim()?;
    ensure!(
        newer.usn == 2 && newer.partial == 0,
        "Lost in-progress journal successor"
    );
    f.store.lock().unwrap().complete(&newer, 0, false, false)?;
    f.store.lock().unwrap().flush(true)?;
    let mut entries = (0..1000)
        .map(|i| f.entry(&format!("journal{i}"), i + 1, 100))
        .collect::<Vec<_>>();
    entries.extend((0..256).map(|i| f.entry(&format!("baseline{i}"), i + 1, 10)));
    f.enqueue(&entries)?;
    let mut s = f.store.lock().unwrap();
    s.conn
        .execute_batch("BEGIN;UPDATE jobs SET state='retry',partial_bytes=42;ROLLBACK;")?;
    ensure!(
        s.status()?[0].partial_bytes == 0,
        "Counter update escaped rollback"
    );
    let jobs = s.claim(&[f.volume.volume.id], 1024)?;
    ensure!(
        jobs.iter().filter(|j| j.priority == 10).count() == 128,
        "Baseline fair share must be one of eight dispatches"
    );
    s.release(&jobs)?;
    ensure!(
        s.active_count(f.volume.volume.id)? == 1256,
        "Released claims changed counters"
    );
    Ok(())
}
fn journal() -> Result<()> {
    let f = Fixture::new("journal", |s| s.change_debounce_seconds = 5)?;
    let mut entries = Vec::new();
    for usn in 1..=10 {
        for id in 0..100 {
            entries.push(f.entry(&format!("file{id}"), usn, 100));
        }
    }
    f.store
        .lock()
        .unwrap()
        .persist_journal(f.volume.volume.id, 7, 200, entries)?;
    ensure!(
        f.store.lock().unwrap().active_count(f.volume.volume.id)? == 100,
        "Duplicate journal identities not combined"
    );
    let mut irrelevant = f.entry("stream-only", 1, 100);
    irrelevant.reason = 0x80000010;
    let mut security = f.entry("permissions", 1, 100);
    security.reason = 0x800;
    f.store.lock().unwrap().persist_journal(
        f.volume.volume.id,
        7,
        201,
        vec![irrelevant, security],
    )?;
    ensure!(
        f.store.lock().unwrap().active_count(f.volume.volume.id)? == 101,
        "Conservative journal filtering"
    );
    let job = f.claim()?;
    for expected in [5, 30, 60, 120, 240, 300] {
        let mut s = f.store.lock().unwrap();
        s.changed(job.id, job.usn + 1, "source changed")?;
        let next: String = s.conn.query_row(
            "SELECT next_attempt_utc FROM jobs WHERE id=?",
            [job.id],
            |r| r.get(0),
        )?;
        let delay = (chrono::DateTime::parse_from_rfc3339(&next)?.with_timezone(&chrono::Utc)
            - chrono::Utc::now())
        .num_milliseconds();
        ensure!(
            delay >= expected * 1000 - 1500 && delay <= expected * 1000 + 1000,
            "Incorrect copy cooldown: {delay}ms vs {expected}s"
        );
    }
    let before: String = f.store.lock().unwrap().conn.query_row(
        "SELECT next_attempt_utc FROM jobs WHERE id=?",
        [job.id],
        |r| r.get(0),
    )?;
    let mut s = Store::open(&f.config.settings.state_file, &f.config.settings)?;
    s.persist_journal(
        job.volume,
        7,
        300,
        vec![f.entry(job.relative.as_deref().unwrap(), job.usn + 100, 100)],
    )?;
    let after: String = s.conn.query_row(
        "SELECT next_attempt_utc FROM jobs WHERE id=?",
        [job.id],
        |r| r.get(0),
    )?;
    ensure!(
        after >= before,
        "Restart or new journal version bypassed cooldown"
    );
    Ok(())
}
fn records() -> Result<()> {
    let mut v2 = vec![0u8; 64];
    v2[..4].copy_from_slice(&64u32.to_le_bytes());
    v2[4..6].copy_from_slice(&2u16.to_le_bytes());
    v2[8..16].copy_from_slice(&u64::MAX.to_le_bytes());
    v2[24..32].copy_from_slice(&99i64.to_le_bytes());
    v2[40..44].copy_from_slice(&1u32.to_le_bytes());
    let records = native::parse_records(&v2, 10)?;
    ensure!(
        records.len() == 1
            && records[0].reference.as_deref() == Some("FFFFFFFFFFFFFFFF")
            && records[0].usn == 99,
        "USN v2 parse"
    );
    for (reason, kind) in [
        (0u32, FOLDER),
        (0x8000_1000, FOLDER),
        (0x8000_2000, MOVED_FOLDER),
    ] {
        v2[40..44].copy_from_slice(&reason.to_le_bytes());
        v2[52..56].copy_from_slice(&0x10u32.to_le_bytes());
        ensure!(
            native::parse_records(&v2, 100)?[0].kind == kind,
            "Kind of folder change {reason:X}"
        );
    }
    let mut v3 = vec![0u8; 80];
    v3[..4].copy_from_slice(&80u32.to_le_bytes());
    v3[4..6].copy_from_slice(&3u16.to_le_bytes());
    v3[8..24].fill(0xab);
    v3[40..48].copy_from_slice(&100i64.to_le_bytes());
    ensure!(
        native::parse_records(&v3, 100)?[0].reference.as_deref()
            == Some("XABABABABABABABABABABABABABABABAB"),
        "USN v3 identity"
    );
    ensure!(
        native::parse_records(&v2[..40], 10).is_err(),
        "Malformed record advanced cursor"
    );
    v2[4..6].copy_from_slice(&4u16.to_le_bytes());
    ensure!(
        native::parse_records(&v2, 10).is_err(),
        "Unknown record version silently lost"
    );
    Ok(())
}
fn workers() -> Result<()> {
    for count in [1, 2, 4, 8] {
        let f = Fixture::new("workers", |s| s.copy_workers = count)?;
        let mut entries = Vec::new();
        for i in 0..96 {
            let name = format!("folder/file{i}.bin");
            f.file(&name, &vec![i as u8; 16 * 1024])?;
            entries.push(f.entry(&name, 1, 10));
        }
        f.enqueue(&entries)?;
        let cancel = Arc::new(AtomicBool::new(false));
        let mut workers = Workers::start(
            f.config.clone(),
            f.store.clone(),
            f.log.clone(),
            vec![f.volume.clone()],
            cancel,
        )?;
        drain(&mut workers, &f.store, f.volume.volume.id)?;
        let status = f.store.lock().unwrap().status()?;
        ensure!(status[0].copied_files == 96, "Worker lost copies");
        for i in 0..96 {
            let name = format!("folder/file{i}.bin");
            ensure!(
                fs::read(f.root.join("destination").join(name))? == vec![i as u8; 16 * 1024],
                "Worker content mismatch"
            );
        }
        workers.shutdown()?;
    }
    Ok(())
}
pub fn drain(workers: &mut Workers, store: &SharedStore, volume: i64) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        workers.schedule()?;
        store.lock().unwrap().flush(false)?;
        if !workers.busy() {
            store.lock().unwrap().flush(true)?;
            if store.lock().unwrap().active_count(volume)? == 0 {
                break;
            }
        }
        ensure!(Instant::now() < deadline, "Local workload timed out");
        workers.wake.wait(Duration::from_millis(20));
    }
    Ok(())
}
fn resume() -> Result<()> {
    let f = Fixture::new("resume", |_| {})?;
    let payload = (0..2 * 1024 * 1024)
        .map(|i| (i % 251) as u8)
        .collect::<Vec<_>>();
    f.file("payload", &payload)?;
    f.enqueue(&[f.entry("payload", 1, 10)])?;
    let job = f.claim()?;
    let source = native::source_path(&f.root.join("source/payload"))?;
    let temp = crate::copy::temporary_name(&f.root.join("destination/payload"), &job);
    {
        let mut output = File::create(&temp)?;
        output.write_all(&payload[..8192])?;
        output.write_all(&[0xee; 8192])?;
        output.sync_all()?;
    }
    {
        let mut store = f.store.lock().unwrap();
        store.resolved(
            job.id,
            Resolved {
                relative: "payload".into(),
                size: source.size,
                modified: source.modified,
                temporary: temp.to_string_lossy().into_owned(),
                partial: 8192,
            },
        );
        store.partial(job.id, 8192)?;
    }
    let restarted = Store::open(&f.config.settings.state_file, &f.config.settings)?;
    let shared = Arc::new(Mutex::new(restarted));
    let job = shared
        .lock()
        .unwrap()
        .claim(&[job.volume], 1)?
        .pop()
        .unwrap();
    ensure!(job.partial == 8192, "Restart discarded partial prefix");
    let copier = Copier::new(f.config.clone(), shared.clone(), f.log.clone());
    copier.process(
        &f.volume,
        &job,
        &mut vec![0; BUFFER_SIZE],
        &AtomicBool::new(false),
    )?;
    shared.lock().unwrap().flush(true)?;
    ensure!(
        fs::read(f.root.join("destination/payload"))? == payload,
        "Damaged uncheckpointed tail was reused"
    );
    ensure!(!temp.exists(), "Successful replacement retained temp file");
    Ok(())
}
fn changing() -> Result<()> {
    let f = Fixture::new("changing", |s| {
        s.max_megabytes_per_second = 1.0;
        s.copy_turn_megabytes = 2;
    })?;
    f.file("busy", &vec![0x55; 4 * 1024 * 1024])?;
    fs::write(f.root.join("destination/busy"), b"previous good backup")?;
    f.enqueue(&[f.entry("busy", 1, 10)])?;
    let job = f.claim()?;
    let temp = crate::copy::temporary_name(&f.root.join("destination/busy"), &job);
    let source = f.root.join("source/busy");
    let writer = std::thread::spawn(move || -> Result<()> {
        let until = Instant::now() + Duration::from_secs(4);
        while fs::metadata(&temp).map(|m| m.len()).unwrap_or(0) == 0 {
            ensure!(Instant::now() < until, "Copy never wrote temporary data");
            std::thread::sleep(Duration::from_millis(2));
        }
        let mut file = OpenOptions::new().write(true).open(source)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(b"changed")?;
        file.sync_all()?;
        Ok(())
    });
    f.copier().process(
        &f.volume,
        &job,
        &mut vec![0; BUFFER_SIZE],
        &AtomicBool::new(false),
    )?;
    writer.join().unwrap()?;
    f.store.lock().unwrap().flush(true)?;
    ensure!(
        fs::read(f.root.join("destination/busy"))? == b"previous good backup",
        "Changing file overwrote previous successful backup"
    );
    let failures: i64 = f.store.lock().unwrap().conn.query_row(
        "SELECT change_failures FROM jobs WHERE id=?",
        [job.id],
        |r| r.get(0),
    )?;
    ensure!(
        failures == 1,
        "A source change during a yielded turn bypassed changed-copy cooldown accounting"
    );
    let state: String = f.store.lock().unwrap().conn.query_row(
        "SELECT state FROM jobs WHERE id=?",
        [job.id],
        |r| r.get(0),
    )?;
    ensure!(
        state == "pending" || state == "retry",
        "Changing source was lost"
    );
    Ok(())
}
fn cancellation() -> Result<()> {
    let f = Fixture::new("cancel", |s| s.max_megabytes_per_second = 1.0)?;
    let payload = vec![0x37; 3 * 1024 * 1024];
    f.file("payload", &payload)?;
    f.enqueue(&[f.entry("payload", 1, 10)])?;
    let job = f.claim()?;
    let cancel = Arc::new(AtomicBool::new(false));
    let (store, cancelled) = (f.store.clone(), cancel.clone());
    let id = job.id;
    let observer = std::thread::spawn(move || -> Result<()> {
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            let partial: i64 = store.lock().unwrap().conn.query_row(
                "SELECT partial_bytes FROM jobs WHERE id=?",
                [id],
                |r| r.get(0),
            )?;
            if partial >= 1024 * 1024 {
                cancelled.store(true, Ordering::Relaxed);
                return Ok(());
            }
            ensure!(Instant::now() < until, "No durable prefix recorded");
            std::thread::sleep(Duration::from_millis(2));
        }
    });
    f.copier()
        .process(&f.volume, &job, &mut vec![0; BUFFER_SIZE], &cancel)?;
    observer.join().unwrap()?;
    let mut reopened = Store::open(&f.config.settings.state_file, &f.config.settings)?;
    let job = reopened.claim(&[job.volume], 1)?.pop().unwrap();
    ensure!(job.partial >= 1024 * 1024, "Cancellation lost checkpoint");
    let shared = Arc::new(Mutex::new(reopened));
    let copier = Copier::new(f.config.clone(), shared.clone(), f.log.clone());
    copier.process(
        &f.volume,
        &job,
        &mut vec![0; BUFFER_SIZE],
        &AtomicBool::new(false),
    )?;
    shared.lock().unwrap().flush(true)?;
    ensure!(
        fs::read(f.root.join("destination/payload"))? == payload,
        "Cancelled copy failed to resume"
    );
    Ok(())
}
fn failures() -> Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    let f = Fixture::new("failures", |_| {})?;
    f.file("locked", b"content")?;
    f.enqueue(&[f.entry("locked", 1, 10)])?;
    let lock = OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(f.root.join("source/locked"))?;
    let job = f.claim()?;
    f.copier().process(
        &f.volume,
        &job,
        &mut vec![0; BUFFER_SIZE],
        &AtomicBool::new(false),
    )?;
    f.store.lock().unwrap().flush(true)?;
    drop(lock);
    ensure!(
        f.store.lock().unwrap().status()?[0].skipped_locked == 1,
        "Locked source handling"
    );
    f.enqueue(&[f.entry("missing", 1, 10)])?;
    let job = f.claim()?;
    f.copier().process(
        &f.volume,
        &job,
        &mut vec![0; BUFFER_SIZE],
        &AtomicBool::new(false),
    )?;
    f.store.lock().unwrap().flush(true)?;
    f.file("parent/file", b"retry me")?;
    fs::write(f.root.join("destination/parent"), b"directory conflict")?;
    f.enqueue(&[f.entry("parent/file", 1, 10)])?;
    let job = f.claim()?;
    f.copier().process(
        &f.volume,
        &job,
        &mut vec![0; BUFFER_SIZE],
        &AtomicBool::new(false),
    )?;
    ensure!(
        f.store.lock().unwrap().status()?[0].retrying == 1,
        "Destination failure discarded source job"
    );
    Ok(())
}
/// Windows refuses to open a file while it is being deleted or replaced.
fn refused() -> Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::*;
    let f = Fixture::new("refused", |_| {})?;
    let id = f.volume.volume.id;
    f.file("file", b"new")?;
    fs::write(f.root.join("destination/file"), b"older")?;
    let file = native::open(&f.root.join("source/file"), DELETE, 0)?;
    let delete = |yes: bool| -> Result<()> {
        let info = FILE_DISPOSITION_INFO { DeleteFile: yes };
        let done = unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle(),
                FileDispositionInfo,
                (&raw const info).cast(),
                std::mem::size_of_val(&info) as u32,
            )
        };
        ensure!(done != 0, "Mark a file as deleted");
        Ok(())
    };
    let attempt = || -> Result<Status> {
        rusqlite::Connection::open(&f.config.settings.state_file)?.execute(
            "UPDATE jobs SET next_attempt_utc='' WHERE state='retry'",
            [],
        )?;
        let job = f.claim()?;
        f.copier().process(
            &f.volume,
            &job,
            &mut vec![0; BUFFER_SIZE],
            &AtomicBool::new(false),
        )?;
        let mut store = f.store.lock().unwrap();
        store.flush(true)?;
        Ok(store.status()?.remove(0))
    };

    // Refused for a moment.
    delete(true)?;
    f.enqueue(&[f.entry("file", 1, 100)])?;
    let status = attempt()?;
    ensure!(
        (status.retrying, status.failed) == (1, 0),
        "Gave up on a file that was refused once"
    );
    delete(false)?;
    let status = attempt()?;
    ensure!(
        (status.retrying, status.failed, status.copied_files) == (0, 0, 1)
            && fs::read(f.root.join("destination/file"))? == b"new",
        "A file that was refused for a moment is not in the backup"
    );

    // Refused for longer, until it is gone.
    delete(true)?;
    f.enqueue(&[f.entry("file", 2, 100)])?;
    let mut attempts = 1;
    while attempt()?.failed == 0 {
        attempts += 1;
        ensure!(attempts < 20, "A refused file never counts as failed");
    }
    ensure!(attempts == 6, "Failed after {attempts} attempts");
    // The full scan finds the same file again, and later it changes.
    f.enqueue(&[f.entry("file", 2, 10)])?;
    ensure!(
        f.store.lock().unwrap().status()?[0].failed == 1,
        "The full scan changed a failed file"
    );
    f.enqueue(&[f.entry("file", 3, 100)])?;
    let status = attempt()?;
    ensure!(
        (status.retrying, status.failed) == (1, 0),
        "A change must give a failed file all its attempts again"
    );
    while attempt()?.failed == 0 {}
    let waiting = |seconds| -> Result<(usize, i64)> {
        let mut store = f.store.lock().unwrap();
        Ok((store.retry_failed(seconds)?, store.active_count(id)?))
    };
    ensure!(waiting(60)? == (0, 0), "Failed files are tried too soon");
    ensure!(waiting(0)? == (1, 1), "Failed files are not tried again");
    ensure!(
        attempt()?.failed == 1,
        "A file that is still refused must count as failed at once"
    );
    // Starting again does the same.
    let started = Store::open(&f.config.settings.state_file, &f.config.settings)?.status()?;
    ensure!(
        (started[0].pending, started[0].failed) == (1, 0),
        "Failed files are not tried again at the start"
    );
    drop(file);
    let status = attempt()?;
    ensure!(
        (status.pending, status.retrying, status.failed) == (0, 0, 0),
        "A deleted file still counts as failed"
    );
    Ok(())
}
/// Windows allows half of a character that needs two. A NAS doesn't, so the backup has a \u{fffd}.
fn broken_names() -> Result<()> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::{Foundation::GENERIC_READ, Storage::FileSystem::*};
    let f = Fixture::new("broken-names", |_| {})?;
    let id = f.volume.volume.id;
    let source = f.root.join("source");
    let name = |half: u16, end: &str| {
        let text = "name ".encode_utf16().chain([half]);
        PathBuf::from(std::ffi::OsString::from_wide(
            &text.chain(end.encode_utf16()).collect::<Vec<_>>(),
        ))
    };
    let folder = source.join(name(0xd83d, ""));
    fs::create_dir(&folder)?;
    fs::write(folder.join(name(0xdc00, ".txt")), b"content")?;
    let reference = reference(&folder)?;
    f.enqueue(&[Entry {
        key: format!("F:{reference}"),
        reference: Some(reference),
        kind: MOVED_FOLDER,
        relative: None,
        ..f.entry("", 1, 100)
    }])?;
    let root = native::open(&source, GENERIC_READ, FILE_FLAG_BACKUP_SEMANTICS)?;
    let mut workers = Workers::start(
        f.config.clone(),
        f.store.clone(),
        f.log.clone(),
        vec![CopyVolume {
            volume: f.volume.volume.clone(),
            root: Some(Arc::new(root)),
        }],
        Arc::new(AtomicBool::new(false)),
    )?;
    let done = drain(&mut workers, &f.store, id);
    workers.shutdown()?;
    done?;
    let copy = f.root.join("destination/name \u{fffd}/name \u{fffd}.txt");
    ensure!(
        fs::read(copy).is_ok_and(|text| text == b"content"),
        "A file with a broken name is not in the backup"
    );
    Ok(())
}
fn paths() -> Result<()> {
    let f = Fixture::new("paths", |_| {})?;
    let names = [
        "CrossDevice/ignored",
        "$Extend/$Deleted/0001",
        "AppData/NearDisk/NearDiskCache/index.db",
        "AppData/NearDisk/neardiskcache/files/1",
        "AppData/NearDisk/config.toml",
        "unicod\u{e9}-\u{6587}\u{66f8}.txt",
        "long/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/cccccccccccccccccccccccccccccccccccccccccccccccccc/dddddddddddddddddddddddddddddddddddddddddddddddddd/payload",
    ];
    for name in names {
        f.file(name, b"source")?;
        f.enqueue(&[f.entry(name, 1, 10)])?;
        let job = f.claim()?;
        f.copier().process(
            &f.volume,
            &job,
            &mut vec![0; BUFFER_SIZE],
            &AtomicBool::new(false),
        )?;
    }
    f.store.lock().unwrap().flush(true)?;
    ensure!(
        !f.root.join("destination/CrossDevice").exists(),
        "Excluded directory copied"
    );
    ensure!(
        !f.root
            .join("destination/AppData/NearDisk/NearDiskCache")
            .exists(),
        "NearDisk's cache copied"
    );
    ensure!(
        !f.root.join("destination/$Extend").exists(),
        "Windows' own data copied"
    );
    for name in &names[4..] {
        ensure!(
            fs::read(f.root.join("destination").join(name))? == b"source",
            "Unicode or long path failed"
        );
    }
    Ok(())
}
fn tray() -> Result<()> {
    let snapshot = Arc::new(Mutex::new(vec![
        Status {
            local_root: "C:\\".into(),
            remote_root: "\\\\example\\backup\\C".into(),
            baseline_state: "running".into(),
            pending: 96825,
            copied_files: 158313,
            copied_bytes: 159 * 1073741824,
            failed: 26,
            skipped_locked: 586,
            journal_gap: true,
            ..Status::default()
        },
        Status {
            local_root: "D:\\".into(),
            remote_root: "\\\\example\\backup\\D\\".into(),
            baseline_state: "repair".into(),
            pending: 56630,
            copied_files: 57710,
            copied_bytes: 3543348019,
            failed: 6,
            journal_gap: true,
            ..Status::default()
        },
    ]));
    let f = Fixture::new("tray", |_| {})?;
    let traffic = Arc::new(crate::rate::Traffic::default());
    let budget = Arc::new(crate::bandwidth::Budget::new(&f.config, true));
    let rates = crate::rate::Rates {
        current: crate::rate::Rate {
            bytes: 10.25 * 1048576.0,
            files: 125.0,
        },
        minute: crate::rate::Rate {
            bytes: 8.0 * 1048576.0,
            files: 100.0,
        },
        hour: crate::rate::Rate {
            bytes: 6.5 * 1048576.0,
            files: 80.0,
        },
        history_seconds: 153.0,
    };
    crate::tray::render_preview(
        &f.root.join("panel-preview.bmp"),
        snapshot.clone(),
        rates,
        budget.clone(),
    )?;
    crate::tray::render_preview_at(
        &f.root.join("panel-preview-150.bmp"),
        snapshot.clone(),
        rates,
        budget.clone(),
        144,
    )?;
    let tray = crate::tray::Tray::start(snapshot, traffic, budget, None)?;
    drop(tray);
    Ok(())
}
fn moved_folder() -> Result<()> {
    use windows_sys::Win32::{Foundation::GENERIC_READ, Storage::FileSystem::*};
    const MANY: usize = 1500;
    let f = Fixture::new("moved-folder", |s| s.copy_workers = 4)?;
    let source = f.root.join("source");
    let backup = f.root.join("destination");
    f.file("old/project/a.txt", b"a")?;
    f.file("old/project/sub/deeper/\u{6587}\u{66f8}.txt", b"deep")?;
    fs::create_dir(source.join("old/project/empty"))?;
    for i in 0..MANY {
        f.file(&format!("old/project/many/file {i}.txt"), b"many")?;
    }
    f.file("outside/secret.txt", b"not here")?;
    junction(&source.join("old/project/link"), &source.join("outside"))?;
    f.file("deleted/b.txt", b"b")?;
    f.file("$RECYCLE.BIN/S-1/desktop.ini", b"")?;
    // The backup from before the move.
    fs::create_dir_all(backup.join("old/project"))?;
    fs::copy(
        source.join("old/project/a.txt"),
        backup.join("old/project/a.txt"),
    )?;

    fs::create_dir(source.join("new"))?;
    fs::rename(source.join("old/project"), source.join("new/renamed"))?;
    fs::rename(
        source.join("deleted"),
        source.join("$RECYCLE.BIN/S-1/$RABC"),
    )?;
    // What the change journal has: one record for the folder, and none for what is in it.
    let change = |path: &str, kind: i64| -> Result<Entry> {
        let path = source.join(path);
        let file = native::open(&path, FILE_READ_ATTRIBUTES, FILE_FLAG_BACKUP_SEMANTICS)?;
        let reference = reference(&path)?;
        Ok(Entry {
            key: format!("F:{reference}"),
            reference: Some(reference),
            usn: native::file_usn(&file).unwrap_or(0),
            kind,
            relative: None,
            priority: 100,
            reason: 0x2000,
        })
    };
    let id = f.volume.volume.id;
    let journal = |entries| f.store.lock().unwrap().persist_journal(id, 7, 200, entries);
    // The scan has just found the folder when its move is read, followed by another change.
    let mut scanned = change("new/renamed", FOLDER)?;
    scanned.priority = 10;
    f.enqueue(&[scanned])?;
    let job = f.claim()?;
    ensure!(job.kind == FOLDER, "Scanned folder");
    journal(vec![
        change("new/renamed", MOVED_FOLDER)?,
        change("new/renamed", FOLDER)?,
        change("$RECYCLE.BIN/S-1/$RABC", MOVED_FOLDER)?,
    ])?;
    {
        let mut s = f.store.lock().unwrap();
        s.complete(&job, 0, false, false)?;
        s.flush(true)?;
        ensure!(s.active_count(id)? == 2, "The move was lost");
    }
    let root = native::open(&source, GENERIC_READ, FILE_FLAG_BACKUP_SEMANTICS)?;
    let volume = CopyVolume {
        volume: f.volume.volume.clone(),
        root: Some(Arc::new(root)),
    };
    let copy = || -> Result<Status> {
        let mut workers = Workers::start(
            f.config.clone(),
            f.store.clone(),
            f.log.clone(),
            vec![volume.clone()],
            Arc::new(AtomicBool::new(false)),
        )?;
        drain(&mut workers, &f.store, id)?;
        workers.shutdown()?;
        Ok(f.store.lock().unwrap().status()?.remove(0))
    };
    let status = copy()?;
    ensure!(
        status.copied_files == MANY as i64 + 2 && status.failed == 0,
        "Copied {} files, {} failed",
        status.copied_files,
        status.failed
    );
    let moved = backup.join("new/renamed");
    ensure!(
        fs::read(moved.join("a.txt"))? == b"a"
            && fs::read(moved.join("sub/deeper/\u{6587}\u{66f8}.txt"))? == b"deep"
            && moved.join("empty").is_dir()
            && fs::read_dir(moved.join("many"))?.count() == MANY,
        "Contents of a moved folder"
    );
    ensure!(
        fs::read(backup.join("old/project/a.txt"))? == b"a",
        "The backup at the old place must stay"
    );
    ensure!(!moved.join("link").exists(), "Junction followed");
    ensure!(
        !backup.join("$RECYCLE.BIN").exists(),
        "A deleted folder was copied again"
    );
    // Moving something back only copies what is not there yet.
    fs::rename(source.join("new/renamed"), source.join("old/project"))?;
    journal(vec![change("old/project", MOVED_FOLDER)?])?;
    ensure!(
        copy()?.copied_files == status.copied_files + MANY as i64 + 1,
        "Files that were already there were copied again"
    );
    Ok(())
}
/// Directory junctions can be created without developer mode or symlink privileges.
fn junction(link: &Path, target: &Path) -> Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::{
        Foundation::GENERIC_WRITE,
        Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT},
        System::{IO::DeviceIoControl, Ioctl::FSCTL_SET_REPARSE_POINT},
    };
    fs::create_dir(link)?;
    let print = target.to_string_lossy();
    let substitute = format!("\\??\\{print}");
    let mut paths = Vec::new();
    for ch in substitute
        .encode_utf16()
        .chain(Some(0))
        .chain(print.encode_utf16())
        .chain(Some(0))
    {
        paths.extend_from_slice(&ch.to_le_bytes());
    }
    let sublen = (substitute.encode_utf16().count() * 2) as u16;
    let printlen = (print.encode_utf16().count() * 2) as u16;
    let mut data = Vec::new();
    data.extend_from_slice(&0xA0000003u32.to_le_bytes());
    data.extend_from_slice(&((8 + paths.len()) as u16).to_le_bytes());
    data.extend_from_slice(&0u16.to_le_bytes());
    for value in [0, sublen, sublen + 2, printlen] {
        data.extend_from_slice(&value.to_le_bytes());
    }
    data.extend_from_slice(&paths);
    let handle = native::open(
        link,
        GENERIC_WRITE,
        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
    )?;
    let mut returned = 0;
    ensure!(
        unsafe {
            DeviceIoControl(
                handle.as_raw_handle(),
                FSCTL_SET_REPARSE_POINT,
                data.as_ptr().cast(),
                data.len() as u32,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        } != 0,
        "Create test junction: {}",
        std::io::Error::last_os_error()
    );
    Ok(())
}
/// The number Windows has for a file or folder, as in the change journal.
fn reference(path: &Path) -> Result<String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::*;
    let file = native::open(path, FILE_READ_ATTRIBUTES, FILE_FLAG_BACKUP_SEMANTICS)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    ensure!(
        unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } != 0,
        "Read file identity"
    );
    Ok(format!(
        "{:016X}",
        ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64
    ))
}
fn identities() -> Result<()> {
    use windows_sys::Win32::{Foundation::*, Storage::FileSystem::*};
    let f = Fixture::new("identities", |_| {})?;
    f.file("payload", b"native file-ID copy")?;
    let source_path = f.root.join("source/payload");
    let source = native::probe_identity(&source_path)?;
    let file = native::open(&source_path, GENERIC_READ, FILE_FLAG_BACKUP_SEMANTICS)?;
    let usn = native::file_usn(&file).context("Read file USN through a synchronous file handle")?;
    let id = reference(&source_path)?;
    let mut entry = f.entry("payload", usn, 10);
    entry.key = format!("F:{id}");
    entry.reference = Some(id);
    f.enqueue(&[entry])?;
    let job = f.claim()?;
    let root = native::open(
        &f.root.join("source"),
        GENERIC_READ,
        FILE_FLAG_BACKUP_SEMANTICS,
    )?;
    let volume = CopyVolume {
        volume: f.volume.volume.clone(),
        root: Some(Arc::new(root)),
    };
    f.copier().process(
        &volume,
        &job,
        &mut vec![0; BUFFER_SIZE],
        &AtomicBool::new(false),
    )?;
    f.store.lock().unwrap().flush(true)?;
    ensure!(
        fs::read(f.root.join("destination/payload"))? == b"native file-ID copy"
            && source.size == 19,
        "Native file-ID copy failed"
    );
    let target = f.root.join("source/target");
    fs::create_dir(&target)?;
    fs::write(target.join("protected"), b"unchanged")?;
    let link = f.root.join("source/junction");
    junction(&link, &target)?;
    ensure!(
        native::probe_identity(&link)?.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0,
        "File-ID resolution followed a junction"
    );
    f.enqueue(&[f.entry("junction", 1, 10)])?;
    let job = f.claim()?;
    f.copier().process(
        &f.volume,
        &job,
        &mut vec![0; BUFFER_SIZE],
        &AtomicBool::new(false),
    )?;
    f.store.lock().unwrap().flush(true)?;
    ensure!(
        !f.root.join("destination/junction").exists()
            && fs::read(target.join("protected"))? == b"unchanged",
        "Reparse directory was copied or target modified"
    );
    Ok(())
}
pub fn digest(path: &Path) -> Result<Vec<u8>> {
    let mut input = File::open(path)?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let n = input.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    Ok(hash.finalize().to_vec())
}

fn copy_turns() -> Result<()> {
    let f = Fixture::new("turns", |s| {
        s.copy_turn_megabytes = 1;
        s.copy_checkpoint_megabytes = 1;
    })?;
    let payload = vec![0x31; 3 * 1024 * 1024];
    f.file("large", &payload)?;
    f.file("tiny", b"small first")?;
    fs::write(
        f.root.join("destination/large"),
        b"previous complete backup",
    )?;
    f.enqueue(&[f.entry("large", 1, 10), f.entry("tiny", 2, 10)])?;
    let job = f.claim()?;
    let copier = f.copier();
    copier.process(
        &f.volume,
        &job,
        &mut vec![0; BUFFER_SIZE],
        &AtomicBool::new(false),
    )?;
    let (state, partial, lane, attempts, temporary): (String, i64, i64, i64, String) =
        f.store.lock().unwrap().conn.query_row(
            "SELECT state,partial_bytes,copy_lane,attempts,temporary_name FROM jobs WHERE id=?",
            [job.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )?;
    ensure!(
        state == "pending" && partial == 1024 * 1024 && lane == 1 && attempts == 0,
        "Yield did not retain a durable, non-failing bulk prefix"
    );
    ensure!(
        fs::read(f.root.join("destination/large"))? == b"previous complete backup",
        "Yield replaced the complete backup"
    );
    let restarted = Arc::new(Mutex::new(Store::open(
        &f.config.settings.state_file,
        &f.config.settings,
    )?));
    let next = restarted
        .lock()
        .unwrap()
        .claim(&[f.volume.volume.id], 1)?
        .pop()
        .context("Small job")?;
    ensure!(
        next.key.contains("tiny"),
        "Small job did not pass a yielded large copy"
    );
    let resumed_copier = Copier::new(f.config.clone(), restarted.clone(), f.log.clone());
    resumed_copier.process(
        &f.volume,
        &next,
        &mut vec![0; BUFFER_SIZE],
        &AtomicBool::new(false),
    )?;
    restarted.lock().unwrap().flush(true)?;
    // A newer source version must retire the old, explicitly owned temporary file.
    f.file("large", &vec![0x52; 3 * 1024 * 1024])?;
    restarted.lock().unwrap().persist_mft(
        f.volume.volume.id,
        2,
        &[f.entry("large", 2, 10)],
        false,
        false,
    )?;
    let mut workers = Workers::start(
        f.config.clone(),
        restarted.clone(),
        f.log.clone(),
        vec![f.volume.clone()],
        Arc::new(AtomicBool::new(false)),
    )?;
    drain(&mut workers, &restarted, f.volume.volume.id)?;
    workers.shutdown()?;
    ensure!(
        !Path::new(&temporary).exists(),
        "Superseded yielded temporary file leaked"
    );
    ensure!(
        digest(&f.root.join("source/large"))? == digest(&f.root.join("destination/large"))?,
        "Yield/restart/source-change corrupted content"
    );
    ensure!(
        restarted.lock().unwrap().status()?[0].partial_bytes == 0,
        "Yield/resume counters leaked a partial prefix"
    );
    Ok(())
}
fn copy_lanes() -> Result<()> {
    let f = Fixture::new("lanes", |_| {})?;
    let mut entries = (0..40)
        .map(|i| f.entry(&format!("small{i}"), i + 1, 100))
        .collect::<Vec<_>>();
    entries.push(f.entry("baseline", 0, 10));
    entries.push(f.entry("bulk", 0, 100));
    f.enqueue(&entries)?;
    let mut store = f.store.lock().unwrap();
    store
        .conn
        .execute("UPDATE jobs SET copy_lane=1 WHERE source_key='P:bulk'", [])?;
    let claims = store.claim_lanes(&[f.volume.volume.id], 16, 2)?;
    ensure!(
        claims.iter().any(|j| j.key == "P:bulk") && claims.iter().any(|j| j.priority == 10),
        "Bulk or baseline was starved by ordinary jobs"
    );
    ensure!(
        claims.iter().filter(|j| j.copy_lane == 1).count() <= 2,
        "Exceeded bulk dispatch capacity"
    );
    store.release(&claims)?;
    store.conn.execute("UPDATE jobs SET copy_lane=1", [])?;
    ensure!(
        store.claim_lanes(&[f.volume.volume.id], 16, 0)?.is_empty(),
        "Dispatched known large copies without capacity"
    );
    for sql in [
        include_str!("sql/ready.sql"),
        include_str!("sql/baseline.sql"),
    ] {
        let query = format!("EXPLAIN QUERY PLAN {sql}");
        for lane in [0, 1] {
            let mut stmt = store.conn.prepare(&query)?;
            let plan = stmt
                .query_map(
                    rusqlite::named_params! {"$volume":f.volume.volume.id,"$lane":lane},
                    |r| r.get::<_, String>(3),
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?
                .join(" ");
            ensure!(
                plan.contains("ix_jobs_pending_lane") && !plan.contains("TEMP B-TREE"),
                "Lane selection scans or sorts the backlog: {plan}"
            );
        }
    }
    Ok(())
}
fn copy_metadata() -> Result<()> {
    use windows_sys::Win32::Storage::FileSystem::*;
    for fast in [false, true] {
        for strict in [false, true] {
            let f = Fixture::new("metadata", |s| {
                s.file_metadata_fast_path = fast;
                s.flush_small_files = strict;
            })?;
            for (index, (name, attributes)) in [
                ("normal", FILE_ATTRIBUTE_ARCHIVE),
                ("epoch", FILE_ATTRIBUTE_ARCHIVE),
                ("empty", FILE_ATTRIBUTE_ARCHIVE),
                ("hidden", FILE_ATTRIBUTE_ARCHIVE | FILE_ATTRIBUTE_HIDDEN),
                ("readonly", FILE_ATTRIBUTE_READONLY | FILE_ATTRIBUTE_ARCHIVE),
            ]
            .into_iter()
            .enumerate()
            {
                f.file(
                    name,
                    if name == "empty" {
                        b""
                    } else {
                        b"metadata and content"
                    },
                )?;
                let source = f.root.join("source").join(name);
                if name == "epoch" {
                    let handle = OpenOptions::new().write(true).open(&source)?;
                    native::set_modified(&handle, 504_911_232_000_000_000)?;
                }
                native::attributes(&source, attributes);
                f.enqueue(&[f.entry(name, index as i64, 10)])?;
                let job = f.claim()?;
                f.copier().process(
                    &f.volume,
                    &job,
                    &mut vec![0; BUFFER_SIZE],
                    &AtomicBool::new(false),
                )?;
                f.store.lock().unwrap().flush(true)?;
                let destination = f.root.join("destination").join(name);
                let original = native::source_path(&source)?;
                let copied = native::source_path(&destination)?;
                ensure!(
                    original.modified == copied.modified
                        && copied.attributes & attributes == attributes,
                    "Metadata mismatch, fast={fast}, strict={strict}"
                );
                ensure!(
                    digest(&source)? == digest(&destination)?,
                    "Metadata path damaged contents"
                );
                native::attributes(&source, FILE_ATTRIBUTE_NORMAL);
                native::attributes(&destination, FILE_ATTRIBUTE_NORMAL);
            }
        }
    }
    Ok(())
}

fn growing_extent() -> Result<()> {
    let mut producer = std::io::repeat(0x51); // Never reaches EOF, like a continuously appended file.
    let mut buffer = [0u8; 8];
    let mut copied = 0;
    for _ in 0..4 {
        let n = crate::copy::read_snapshot_prefix(&mut producer, &mut buffer, 17 - copied)?;
        copied += n as i64;
    }
    ensure!(
        copied == 17,
        "A growing source extended the captured file size"
    );
    ensure!(
        crate::copy::read_snapshot_prefix(&mut producer, &mut buffer, 0)? == 0,
        "Read beyond the captured extent"
    );
    Ok(())
}
fn parallel_mix() -> Result<()> {
    for count in [2, 4, 8] {
        let f = Fixture::new("parallel-mix", |s| {
            s.copy_workers = count;
            s.max_large_copy_workers = 2;
            s.copy_turn_megabytes = 1;
            s.max_megabytes_per_second = 16.0;
        })?;
        let payload = vec![0x42; 8 * 1024 * 1024];
        for name in ["bulk0", "bulk1"] {
            f.file(name, &payload)?;
        }
        let mut entries = vec![f.entry("bulk0", 0, 10), f.entry("bulk1", 1, 10)];
        for i in 0..16 {
            let name = format!("small{i}");
            f.file(&name, b"tiny")?;
            entries.push(f.entry(&name, i + 2, 10));
        }
        f.enqueue(&entries)?;
        let observed = Arc::new(AtomicBool::new(false));
        let first = observed.clone();
        let root = f.root.clone();
        let mut workers = Workers::start(
            f.config.clone(),
            f.store.clone(),
            f.log.clone(),
            vec![f.volume.clone()],
            Arc::new(AtomicBool::new(false)),
        )?;
        workers.completion_observer = Some(Box::new(move |id, _| {
            if id >= 3
                && !root.join("destination/bulk0").exists()
                && !root.join("destination/bulk1").exists()
            {
                first.store(true, Ordering::Relaxed);
            }
        }));
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            workers.schedule()?;
            ensure!(
                workers.bulk_active() <= 2,
                "Exceeded the bulk-copy concurrency bound"
            );
            f.store.lock().unwrap().flush(false)?;
            if !workers.busy() {
                f.store.lock().unwrap().flush(true)?;
                if f.store.lock().unwrap().active_count(f.volume.volume.id)? == 0 {
                    break;
                }
            }
            ensure!(Instant::now() < deadline, "Mixed scheduling stalled");
            workers.wake.wait(Duration::from_millis(10));
        }
        workers.shutdown()?;
        ensure!(
            observed.load(Ordering::Relaxed),
            "Small files waited for whole bulk copies with {count} workers"
        );
        for name in ["bulk0", "bulk1"] {
            ensure!(
                digest(&f.root.join("source").join(name))?
                    == digest(&f.root.join("destination").join(name))?,
                "Mixed-workload resume damaged content"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn configuration_and_paths() {
        configuration().unwrap()
    }
    #[test]
    fn database_migration() {
        migration().unwrap()
    }
    #[test]
    fn queue_recovery_and_fairness() {
        queue().unwrap()
    }
    #[test]
    fn changed_destination() {
        moved_destination().unwrap()
    }
    #[test]
    fn journal_cooldown() {
        journal().unwrap()
    }
    #[test]
    fn journal_records() {
        records().unwrap()
    }
    #[test]
    fn copy_workers() {
        workers().unwrap()
    }
    #[test]
    fn checkpoint_copy_turns() {
        copy_turns().unwrap()
    }
    #[test]
    fn indexed_copy_lanes() {
        copy_lanes().unwrap()
    }
    #[test]
    fn growing_source_extent() {
        growing_extent().unwrap()
    }
    #[test]
    fn parallel_small_and_bulk() {
        parallel_mix().unwrap()
    }
    #[test]
    fn copy_metadata_modes() {
        copy_metadata().unwrap()
    }
    #[test]
    fn checkpoint_restart() {
        resume().unwrap()
    }
    #[test]
    fn changing_source() {
        changing().unwrap()
    }
    #[test]
    fn cancellation_resume() {
        cancellation().unwrap()
    }
    #[test]
    fn file_failures() {
        failures().unwrap()
    }
    #[test]
    fn refused_files() {
        refused().unwrap()
    }
    #[test]
    fn names_that_are_not_unicode() {
        broken_names().unwrap()
    }
    #[test]
    fn unicode_and_exclusions() {
        paths().unwrap()
    }
    #[test]
    fn contents_of_moved_folders() {
        moved_folder().unwrap()
    }
    #[test]
    fn native_file_id_and_reparse() {
        identities().unwrap()
    }
    #[test]
    #[ignore = "Requires an interactive Windows Explorer session"]
    fn native_tray() {
        tray().unwrap()
    }
}
