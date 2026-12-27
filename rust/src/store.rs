use crate::{
    bandwidth::NetworkHistory,
    config::{Mapping, Settings},
    model::*,
};
use anyhow::{Result, ensure};
use chrono::{Duration as ChronoDuration, Utc};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, named_params, params};
use std::{
    collections::HashMap,
    path::Path,
    time::{Duration, Instant},
};

pub fn timestamp_after(seconds: i64) -> String {
    let now = Utc::now() + ChronoDuration::seconds(seconds);
    format!(
        "{}.{:07}Z",
        now.format("%Y-%m-%dT%H:%M:%S"),
        now.timestamp_subsec_nanos() / 100
    )
}
pub fn timestamp() -> String {
    timestamp_after(0)
}

#[derive(Clone)]
pub struct Resolved {
    pub relative: String,
    pub size: i64,
    pub modified: i64,
    pub temporary: String,
    pub partial: i64,
}
#[derive(Clone)]
struct Completion {
    id: i64,
    volume: i64,
    bytes: i64,
    copied: bool,
    locked: bool,
}
pub struct Store {
    pub(crate) conn: Connection,
    settings: Settings,
    resolved: HashMap<i64, Resolved>,
    completions: Vec<Completion>,
    flushed: Instant,
    quotas: HashMap<i64, u8>,
    bulk_quotas: HashMap<i64, u8>,
    window: HashMap<String, Entry>,
    pub claim_transactions: u64,
}
impl Store {
    pub fn open(path: &Path, settings: &Settings) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch(&format!("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA cache_size=-{}; PRAGMA mmap_size=0; PRAGMA temp_store=FILE; PRAGMA foreign_keys=ON;",settings.sqlite_cache_megabytes*1024))?;
        let mut store = Self {
            conn,
            settings: settings.clone(),
            resolved: HashMap::new(),
            completions: Vec::with_capacity(settings.state_batch_size),
            flushed: Instant::now(),
            quotas: HashMap::new(),
            bulk_quotas: HashMap::new(),
            window: HashMap::new(),
            claim_transactions: 0,
        };
        store.initialize()?;
        Ok(store)
    }
    pub fn read_only(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.execute_batch("PRAGMA query_only=ON; PRAGMA cache_size=-256; PRAGMA mmap_size=0; PRAGMA busy_timeout=5000;")?;
        Ok(Self {
            conn,
            settings: Settings::default(),
            resolved: HashMap::new(),
            completions: vec![],
            flushed: Instant::now(),
            quotas: HashMap::new(),
            bulk_quotas: HashMap::new(),
            window: HashMap::new(),
            claim_transactions: 0,
        })
    }
    fn transaction<T>(&mut self, action: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.conn.execute_batch("BEGIN IMMEDIATE;")?;
        match action(self) {
            Ok(value) => match self.conn.execute_batch("COMMIT;") {
                Ok(()) => Ok(value),
                Err(e) => {
                    let _ = self.conn.execute_batch("ROLLBACK;");
                    Err(e.into())
                }
            },
            Err(e) => {
                let _ = self.conn.execute_batch("ROLLBACK;");
                Err(e)
            }
        }
    }
    fn initialize(&mut self) -> Result<()> {
        self.transaction(|s| {
            s.conn.execute_batch(include_str!("sql/schema.sql"))?;
            s.conn.execute_batch("CREATE TABLE IF NOT EXISTS network_history (profile_key TEXT PRIMARY KEY, observation TEXT NOT NULL, observed_at INTEGER NOT NULL);")?;
            for (name,kind) in [("next_source_usn","INTEGER"),("debounce_started_utc","TEXT"),("change_failures","INTEGER NOT NULL DEFAULT 0"),("change_not_before_utc","TEXT"),("copy_lane","INTEGER NOT NULL DEFAULT 0")] {
                let found=s.conn.prepare("PRAGMA table_info(jobs)")?.query_map([],|row|row.get::<_,String>(1))?.collect::<rusqlite::Result<Vec<_>>>()?.iter().any(|n|n==name);
                if !found{s.conn.execute_batch(&format!("ALTER TABLE jobs ADD COLUMN {name} {kind};"))?;}
            }
            s.conn.execute_batch("DROP TRIGGER IF EXISTS jobs_count_insert; DROP TRIGGER IF EXISTS jobs_count_update; DROP TRIGGER IF EXISTS jobs_count_delete; DROP TRIGGER IF EXISTS volumes_count_insert;")?;
            s.conn.execute(include_str!("sql/recover.sql"),named_params!{"$now":timestamp()})?;
            s.conn.execute_batch("CREATE INDEX IF NOT EXISTS ix_jobs_pending_lane ON jobs(volume_id,copy_lane,priority DESC,source_usn,id) WHERE state='pending'; CREATE INDEX IF NOT EXISTS ix_jobs_due ON jobs(next_attempt_utc,id) WHERE state='retry'; DROP INDEX IF EXISTS ix_jobs_ready; DROP INDEX IF EXISTS ix_jobs_pending_order;")?;
            s.conn.execute_batch(include_str!("sql/counters.sql"))?;
            // Before 2.5.2 the contents of moved folders were missed, so scan every drive once more.
            // The gap makes that happen after a first scan or a finished one.
            let version:i64=s.conn.query_row("PRAGMA user_version",[],|r|r.get(0))?;
            if version<1 {
                s.conn.execute("UPDATE volumes SET journal_gap=1,mft_cursor=CASE WHEN baseline_state='repair' THEN '0' ELSE mft_cursor END",[])?;
                s.conn.execute_batch("PRAGMA user_version=1;")?;
            }
            Ok(())
        })
    }
    pub fn ensure_volume(
        &mut self,
        mapping: &Mapping,
        serial: &str,
        filesystem: &str,
        journal: Journal,
    ) -> Result<Volume> {
        if let Some(existing)=self.conn.query_row("SELECT id,local_root,remote_root,journal_id,next_usn,mft_cursor,baseline_state,journal_gap,volume_serial FROM volumes WHERE local_root=? COLLATE NOCASE",[&mapping.local],|r|Ok((read_volume(r)?,r.get::<_,String>(8)?))).optional()? {
            ensure!(existing.1.eq_ignore_ascii_case(serial),"Volume identity changed for {}; refusing to reuse its state",mapping.local);
            let mut v=existing.0;
            if !v.remote.eq_ignore_ascii_case(&mapping.remote) {
                // Partial copies stay behind at the old destination, and the new one may be empty.
                // The full scan skips files that are already there.
                self.transaction(|s| {
                    s.conn.execute("UPDATE jobs SET partial_bytes=0,temporary_name=NULL WHERE volume_id=?",[v.id])?;
                    s.repair(v.id)
                })?;
                v.cursor=0;
                v.baseline="repair".into();
            }
            self.conn.execute("UPDATE volumes SET remote_root=?1,filesystem=?2,updated_utc=?3 WHERE id=?4",params![mapping.remote,filesystem,timestamp(),v.id])?;
            v.remote=mapping.remote.clone();return Ok(v)
        }
        self.conn.execute("INSERT INTO volumes(local_root,remote_root,volume_serial,filesystem,journal_id,next_usn,updated_utc) VALUES (?1,?2,?3,?4,?5,?6,?7)",params![mapping.local,mapping.remote,serial,filesystem,journal.id.to_string(),journal.next,timestamp()])?;
        Ok(Volume {
            id: self.conn.last_insert_rowid(),
            local: mapping.local.clone(),
            remote: mapping.remote.clone(),
            journal: journal.id,
            next_usn: journal.next,
            cursor: 0,
            baseline: "pending".into(),
            gap: false,
        })
    }
    pub fn active_count(&self, volume: i64) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT pending+retrying FROM queue_counts WHERE volume_id=?",
            [volume],
            |r| r.get(0),
        )?)
    }
    pub fn baseline_count(&self, volume: i64) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT baseline_active FROM queue_counts WHERE volume_id=?",
            [volume],
            |r| r.get(0),
        )?)
    }
    fn upsert(&mut self, volume: i64, entries: &[Entry]) -> Result<()> {
        let now = timestamp();
        let until = timestamp_after(self.settings.change_debounce_seconds);
        let mut stmt = self.conn.prepare_cached(include_str!("sql/upsert.sql"))?;
        for e in entries {
            stmt.execute(named_params!{"$volume":volume,"$key":e.key,"$reference":e.reference,"$usn":e.usn,"$kind":e.kind,"$path":e.relative,"$priority":e.priority,"$now":now,"$until":until,"$quiet":self.settings.change_debounce_seconds,"$maximum":self.settings.max_change_debounce_seconds})?;
        }
        Ok(())
    }
    pub fn queue(&mut self, volume: i64, entries: &[Entry]) -> Result<()> {
        self.transaction(|s| s.upsert(volume, entries))
    }
    pub fn persist_mft(
        &mut self,
        volume: i64,
        cursor: u64,
        entries: &[Entry],
        complete: bool,
        repair: bool,
    ) -> Result<()> {
        self.transaction(|s|{
            s.upsert(volume,entries)?;
            s.conn.execute("UPDATE volumes SET mft_cursor=?1,baseline_state=?2,journal_gap=CASE WHEN ?3 THEN 0 ELSE journal_gap END,last_error=NULL,updated_utc=?4 WHERE id=?5",
                params![cursor.to_string(),if complete{"complete"}else if repair{"repair"}else{"running"},complete&&repair,timestamp(),volume])?;
            Ok(())
        })
    }
    pub fn persist_journal(
        &mut self,
        volume: i64,
        journal: u64,
        next: i64,
        entries: Vec<Entry>,
    ) -> Result<()> {
        self.transaction(|s|{
            // Only one fixed-size discovery batch exists; combine identities in bounded windows.
            let entries=coalesce(entries,&mut s.window);
            s.upsert(volume,&entries)?;
            s.conn.execute("UPDATE volumes SET journal_id=?1,next_usn=?2,last_error=NULL,updated_utc=?3 WHERE id=?4",params![journal.to_string(),next,timestamp(),volume])?;
            Ok(())
        })
    }
    pub fn journal_gap(
        &mut self,
        volume: i64,
        journal: Journal,
        message: &str,
        repair: bool,
    ) -> Result<()> {
        self.transaction(|s|{
            s.conn.execute("UPDATE volumes SET journal_gap=1,journal_id=?1,next_usn=?2,last_error=?3,baseline_state=CASE WHEN ?4 THEN 'repair' ELSE baseline_state END,mft_cursor=CASE WHEN ?4 THEN '0' ELSE mft_cursor END,updated_utc=?5 WHERE id=?6",params![journal.id.to_string(),journal.next,message,repair,timestamp(),volume])?;Ok(())
        })
    }
    pub fn repair(&self, volume: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE volumes SET mft_cursor='0',baseline_state='repair',updated_utc=?1 WHERE id=?2",
            params![timestamp(), volume],
        )?;
        Ok(())
    }
    pub fn error(&self, volume: i64, message: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE volumes SET last_error=?1,updated_utc=?2 WHERE id=?3",
            params![truncate(message), timestamp(), volume],
        )?;
        Ok(())
    }
    pub fn claim(&mut self, volumes: &[i64], maximum: usize) -> Result<Vec<Job>> {
        self.claim_lanes(volumes, maximum, usize::MAX)
    }
    pub fn claim_lanes(
        &mut self,
        volumes: &[i64],
        maximum: usize,
        mut bulk_slots: usize,
    ) -> Result<Vec<Job>> {
        if maximum == 0 || volumes.is_empty() {
            return Ok(vec![]);
        }
        let quotas = self.quotas.clone();
        let bulk_quotas = self.bulk_quotas.clone();
        let result=self.transaction(|s| {
            s.conn.execute("UPDATE jobs SET state='pending',next_attempt_utc=NULL WHERE id IN (SELECT id FROM jobs WHERE state='retry' AND next_attempt_utc<=?1 ORDER BY next_attempt_utc,id LIMIT 256)",[timestamp()])?;
            let mut jobs=Vec::with_capacity(maximum);
            while jobs.len()<maximum {
                let mut found=false;
                for &v in volumes {
                    let quota=*s.quotas.get(&v).unwrap_or(&0);
                    let bulk_quota=*s.bulk_quotas.get(&v).unwrap_or(&0);
                    let job=if quota>=7 {s.select_fair_job(v,true,bulk_quota>=3,bulk_slots>0)?.or(s.select_fair_job(v,false,bulk_quota>=3,bulk_slots>0)?)}else{s.select_fair_job(v,false,bulk_quota>=3,bulk_slots>0)?};
                    if let Some(job)=job {
                        s.conn.execute("UPDATE jobs SET state='in_progress',debounce_started_utc=NULL,updated_utc=?1 WHERE id=?2",params![timestamp(),job.id])?;
                        s.quotas.insert(v,if job.priority==10{0}else{quota.saturating_add(1).min(7)});
                        if job.copy_lane==1 {bulk_slots=bulk_slots.saturating_sub(1);s.bulk_quotas.insert(v,0);}else{s.bulk_quotas.insert(v,bulk_quota.saturating_add(1).min(3));}
                        jobs.push(job);found=true;if jobs.len()==maximum{break}
                    }
                }
                if !found{break}
            } Ok(jobs)
        });
        match result {
            Ok(jobs) => {
                if !jobs.is_empty() {
                    self.claim_transactions += 1
                }
                Ok(jobs)
            }
            Err(e) => {
                self.quotas = quotas;
                self.bulk_quotas = bulk_quotas;
                Err(e)
            }
        }
    }
    fn select_fair_job(
        &self,
        volume: i64,
        baseline: bool,
        bulk_first: bool,
        allow_bulk: bool,
    ) -> Result<Option<Job>> {
        for lane in if bulk_first { [1, 0] } else { [0, 1] } {
            if lane == 1 && !allow_bulk {
                continue;
            }
            if let Some(job) = self.select_job(volume, baseline, lane)? {
                return Ok(Some(job));
            }
        }
        Ok(None)
    }
    fn select_job(&self, volume: i64, baseline: bool, lane: i64) -> Result<Option<Job>> {
        Ok(self
            .conn
            .prepare_cached(if baseline {
                include_str!("sql/baseline.sql")
            } else {
                include_str!("sql/ready.sql")
            })?
            .query_row(named_params! {"$volume":volume,"$lane":lane}, read_job)
            .optional()?)
    }
    pub fn resolved(&mut self, id: i64, value: Resolved) {
        self.resolved.insert(id, value);
    }
    pub fn classify(&mut self, job: &Job, large: bool) -> Result<()> {
        let lane = i64::from(large);
        if job.copy_lane != lane {
            self.conn.execute(
                "UPDATE jobs SET copy_lane=?1 WHERE id=?2",
                params![lane, job.id],
            )?;
        }
        Ok(())
    }
    /// Retain a durable prefix and return a classified large job to its indexed lane.
    /// A successor always wins; yielding is scheduling, not a failure or retry.
    pub fn yield_copy(&mut self, job: &Job, partial: Option<i64>) -> Result<()> {
        self.transaction(|s| {
            if let Some(bytes)=partial {
                s.persist_resolved(job.id,Some(bytes))?;
                s.conn.execute("UPDATE jobs SET partial_bytes=?1 WHERE id=?2",params![bytes,job.id])?;
            }
            if !s.successor(job.id,false)? {
                s.conn.execute("UPDATE jobs SET state='pending',next_attempt_utc=NULL,updated_utc=?1 WHERE id=?2",params![timestamp(),job.id])?;
            }
            Ok(())
        })?;
        self.resolved.remove(&job.id);
        Ok(())
    }
    fn persist_resolved(&self, id: i64, partial: Option<i64>) -> Result<()> {
        if let Some(m) = self.resolved.get(&id) {
            self.conn.prepare_cached("UPDATE jobs SET relative_path=?1,expected_size=?2,expected_modified_ticks=?3,temporary_name=?4,partial_bytes=?5,updated_utc=?6 WHERE id=?7")?.execute(params![m.relative,m.size,m.modified,m.temporary,partial.unwrap_or(m.partial),timestamp(),id])?;
        }
        Ok(())
    }
    pub fn partial(&mut self, id: i64, partial: i64) -> Result<()> {
        self.transaction(|s| {
            s.persist_resolved(id, Some(partial))?;
            s.conn
                .prepare_cached("UPDATE jobs SET partial_bytes=?1,updated_utc=?2 WHERE id=?3")?
                .execute(params![partial, timestamp(), id])?;
            Ok(())
        })?;
        self.resolved.remove(&id);
        Ok(())
    }
    fn successor(&self, id: i64, successful: bool) -> Result<bool> {
        Ok(self.conn.prepare_cached(include_str!("sql/successor.sql"))?.execute(named_params!{"$id":id,"$quiet":self.settings.change_debounce_seconds,"$until":timestamp_after(self.settings.change_debounce_seconds),"$maximum":self.settings.max_change_debounce_seconds,"$now":timestamp(),"$success":successful})?!=0)
    }
    pub fn release(&mut self, jobs: &[Job]) -> Result<()> {
        self.transaction(|s|{
            for j in jobs {if !s.successor(j.id,false)? {s.conn.prepare_cached("UPDATE jobs SET state='pending',updated_utc=?1 WHERE id=?2 AND state='in_progress'")?.execute(params![timestamp(),j.id])?;}}
            Ok(())
        })?;
        for j in jobs {
            self.resolved.remove(&j.id);
            if j.priority == 10 {
                self.quotas.insert(j.volume, 7);
            }
        }
        Ok(())
    }
    pub fn complete(&mut self, job: &Job, bytes: i64, copied: bool, locked: bool) -> Result<()> {
        self.resolved.remove(&job.id);
        self.completions.push(Completion {
            id: job.id,
            volume: job.volume,
            bytes,
            copied,
            locked,
        });
        self.flush(false)
    }
    pub fn flush(&mut self, force: bool) -> Result<()> {
        if self.completions.is_empty()
            || (!force
                && self.completions.len() < self.settings.state_batch_size
                && self.flushed.elapsed()
                    < Duration::from_millis(self.settings.state_flush_milliseconds))
        {
            return Ok(());
        }
        self.transaction(|s|{
            let mut totals=HashMap::<i64,(i64,i64,i64)>::new();
            for c in &s.completions {
                if !s.successor(c.id,c.copied)? {s.conn.prepare_cached("DELETE FROM jobs WHERE id=?")?.execute([c.id])?;}
                if c.copied||c.locked {let t=totals.entry(c.volume).or_default();t.0+=i64::from(c.copied);t.1+=c.bytes;t.2+=i64::from(c.locked);}
            }
            for (v,(files,bytes,locked)) in totals {
                s.conn.prepare_cached("UPDATE volumes SET copied_files=copied_files+?1,copied_bytes=copied_bytes+?2,skipped_locked=skipped_locked+?3,updated_utc=?4 WHERE id=?5")?.execute(params![files,bytes,locked,timestamp(),v])?;
            } Ok(())
        })?;
        self.completions.clear();
        self.flushed = Instant::now();
        Ok(())
    }
    pub fn has_completions(&self) -> bool {
        !self.completions.is_empty()
    }
    pub fn retry(&mut self, id: i64, error: &str, delay: i64) -> Result<()> {
        self.transaction(|s|{
            s.persist_resolved(id,None)?;
            if !s.successor(id,false)? {
                s.conn.execute("UPDATE jobs SET state='retry',attempts=attempts+1,next_attempt_utc=?1,last_error=?2,updated_utc=?3 WHERE id=?4",params![timestamp_after(delay),truncate(error),timestamp(),id])?;
            } Ok(())
        })?;
        self.resolved.remove(&id);
        Ok(())
    }
    pub fn fail(&mut self, job: &Job, error: &str) -> Result<()> {
        self.transaction(|s|{
            if !s.successor(job.id,false)? {
                s.conn.execute("UPDATE jobs SET state='failed',attempts=attempts+1,last_error=?1,updated_utc=?2 WHERE id=?3",params![truncate(error),timestamp(),job.id])?;
                s.conn.execute("UPDATE volumes SET failed_files=failed_files+1,updated_utc=?1 WHERE id=?2",params![timestamp(),job.volume])?;
            }Ok(())
        })?;
        self.resolved.remove(&job.id);
        Ok(())
    }
    /// Tries files again that failed longer ago than this. Most of them are gone by then.
    pub fn retry_failed(&mut self, seconds: i64) -> Result<usize> {
        self.transaction(|s| {
            Ok(s.conn.execute(
                "UPDATE jobs SET state='pending',next_attempt_utc=NULL WHERE state='failed' AND updated_utc<=?1",
                [timestamp_after(-seconds)],
            )?)
        })
    }
    pub fn changed(&mut self, id: i64, usn: i64, error: &str) -> Result<()> {
        let failures =
            self.conn
                .query_row("SELECT change_failures FROM jobs WHERE id=?", [id], |r| {
                    r.get::<_, u32>(0)
                })?
                + 1;
        let cooldown = if failures > 1 {
            (self.settings.changed_copy_cooldown_seconds << (failures - 2).min(16))
                .min(self.settings.max_changed_copy_cooldown_seconds)
        } else {
            0
        };
        let not_before = if cooldown > 0 {
            timestamp_after(cooldown)
        } else {
            String::new()
        };
        self.conn.prepare_cached(include_str!("sql/changed.sql"))?.execute(named_params!{
            "$id":id,"$usn":usn,"$quiet":self.settings.change_debounce_seconds,"$until":timestamp_after(self.settings.change_debounce_seconds),
            "$maximum":self.settings.max_change_debounce_seconds,"$error":truncate(error),"$now":timestamp(),"$failures":failures,"$cooldown":cooldown,"$not_before":not_before})?;
        self.resolved.remove(&id);
        Ok(())
    }
    pub fn status(&self) -> Result<Vec<Status>> {
        let counters: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='queue_counts')",
            [],
            |r| r.get(0),
        )?;
        let fallback = "SELECT v.local_root,v.remote_root,v.baseline_state,v.mft_cursor,v.next_usn,v.journal_gap,v.copied_files,v.copied_bytes,v.skipped_locked,v.failed_files,v.last_error,v.updated_utc,SUM(CASE WHEN j.state IN ('pending','in_progress') THEN 1 ELSE 0 END),SUM(CASE WHEN j.state='retry' THEN 1 ELSE 0 END),SUM(CASE WHEN j.state='failed' THEN 1 ELSE 0 END),SUM(CASE WHEN j.state IN ('pending','in_progress','retry') THEN j.partial_bytes ELSE 0 END) FROM volumes v LEFT JOIN jobs j ON j.volume_id=v.id GROUP BY v.id ORDER BY v.id";
        Ok(self
            .conn
            .prepare_cached(if counters {
                include_str!("sql/status.sql")
            } else {
                fallback
            })?
            .query_map([], |r| {
                Ok(Status {
                    local_root: r.get(0)?,
                    remote_root: r.get(1)?,
                    baseline_state: r.get(2)?,
                    mft_cursor: r.get(3)?,
                    next_usn: r.get(4)?,
                    journal_gap: r.get(5)?,
                    copied_files: r.get(6)?,
                    copied_bytes: r.get(7)?,
                    skipped_locked: r.get(8)?,
                    failed_files: r.get(9)?,
                    last_error: r.get(10)?,
                    pending: r.get(12)?,
                    retrying: r.get(13)?,
                    failed: r.get(14)?,
                    partial_bytes: r.get(15)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }
    pub fn load_network_history(&self, key: &str) -> Result<Option<NetworkHistory>> {
        let text: Option<String> = self
            .conn
            .query_row(
                "SELECT observation FROM network_history WHERE profile_key=?",
                [key],
                |r| r.get(0),
            )
            .optional()?;
        Ok(text.and_then(|text| serde_json::from_str(&text).ok()))
    }
    pub fn save_network_history(&mut self, key: &str, value: &NetworkHistory) -> Result<()> {
        ensure!(
            key.len() == 64 && key.bytes().all(|c| c.is_ascii_hexdigit()),
            "Invalid network profile key"
        );
        ensure!(value.valid(value.observed_at), "Invalid network history");
        let observation = serde_json::to_string(value)?;
        self.transaction(|s| {
            s.conn.execute("INSERT INTO network_history(profile_key,observation,observed_at) VALUES(?1,?2,?3) ON CONFLICT(profile_key) DO UPDATE SET observation=excluded.observation,observed_at=excluded.observed_at", params![key, observation, value.observed_at])?;
            s.conn.execute("DELETE FROM network_history WHERE profile_key IN (SELECT profile_key FROM network_history ORDER BY observed_at DESC,profile_key DESC LIMIT -1 OFFSET 32)", [])?;
            Ok(())
        })
    }
    pub fn find_job(&self, key: &str) -> Result<serde_json::Value> {
        let mut stmt=self.conn.prepare("SELECT id,volume_id,source_key,source_usn,state,priority,attempts,relative_path,next_attempt_utc,last_error FROM jobs WHERE source_key LIKE ? ORDER BY id DESC LIMIT 1")?;
        Ok(stmt.query_row([key],|r|Ok(serde_json::json!({"id":r.get::<_,i64>(0)?,"volume":r.get::<_,i64>(1)?,"key":r.get::<_,String>(2)?,"usn":r.get::<_,i64>(3)?,"state":r.get::<_,String>(4)?,"priority":r.get::<_,i64>(5)?,"attempts":r.get::<_,i64>(6)?,"path":r.get::<_,Option<String>>(7)?,"next":r.get::<_,Option<String>>(8)?,"error":r.get::<_,Option<String>>(9)?}))).optional()?.unwrap_or(serde_json::Value::Null))
    }
}
fn truncate(s: &str) -> String {
    s.chars().take(2000).collect()
}
fn read_job(r: &Row<'_>) -> rusqlite::Result<Job> {
    Ok(Job {
        id: r.get(0)?,
        volume: r.get(1)?,
        key: r.get(2)?,
        reference: r.get(3)?,
        usn: r.get(4)?,
        kind: r.get(5)?,
        relative: r.get(6)?,
        expected_size: r.get(7)?,
        expected_modified: r.get(8)?,
        partial: r.get(9)?,
        temporary: r.get(10)?,
        attempts: r.get(11)?,
        priority: r.get(12)?,
        copy_lane: r.get(13)?,
    })
}
fn read_volume(r: &Row<'_>) -> rusqlite::Result<Volume> {
    let parse = |i| -> rusqlite::Result<u64> {
        let value: String = r.get(i)?;
        value.parse().map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(i, rusqlite::types::Type::Text, Box::new(e))
        })
    };
    Ok(Volume {
        id: r.get(0)?,
        local: r.get(1)?,
        remote: r.get(2)?,
        journal: parse(3)?,
        next_usn: r.get(4)?,
        cursor: parse(5)?,
        baseline: r.get(6)?,
        gap: r.get(7)?,
    })
}
pub fn relevant(reason: u32) -> bool {
    reason & !(0x80000000 | 0x70 | 0x00200000 | 0x1000 | 0x200) != 0
}
fn coalesce(entries: Vec<Entry>, window: &mut HashMap<String, Entry>) -> Vec<Entry> {
    window.clear();
    let mut out = Vec::new();
    for entry in entries {
        if let Some(previous) = window.get_mut(&entry.key) {
            let reasons = previous.reason | entry.reason;
            let priority = previous.priority.max(entry.priority);
            // A folder that was moved and then changed is still a moved one.
            let kind = previous.kind.max(entry.kind);
            if entry.usn >= previous.usn {
                *previous = entry
            }
            previous.reason = reasons;
            previous.priority = priority;
            previous.kind = kind;
        } else {
            if window.len() == 4096 {
                out.extend(
                    window
                        .drain()
                        .map(|(_, e)| e)
                        .filter(|e| relevant(e.reason)),
                );
            }
            window.insert(entry.key.clone(), entry);
        }
    }
    out.extend(
        window
            .drain()
            .map(|(_, e)| e)
            .filter(|e| relevant(e.reason)),
    );
    out
}
