use serde::Serialize;

/// The kinds of jobs. The state database keeps these numbers.
pub const FILE: i64 = 1;
pub const FOLDER: i64 = 2;
/// A folder that was moved or renamed, so what is in it has to be backed up at its new place too.
pub const MOVED_FOLDER: i64 = 3;

#[derive(Clone, Debug)]
pub struct Entry {
    pub key: String,
    pub reference: Option<String>,
    pub usn: i64,
    pub kind: i64,
    pub relative: Option<String>,
    pub priority: i64,
    pub reason: u32,
}

#[derive(Clone, Debug)]
pub struct Job {
    pub id: i64,
    pub volume: i64,
    pub key: String,
    pub reference: Option<String>,
    pub usn: i64,
    pub kind: i64,
    pub relative: Option<String>,
    pub expected_size: Option<i64>,
    pub expected_modified: Option<i64>,
    pub partial: i64,
    pub temporary: Option<String>,
    pub attempts: u32,
    pub priority: i64,
    pub copy_lane: i64,
}

#[derive(Clone, Debug)]
pub struct Volume {
    pub id: i64,
    pub local: String,
    pub remote: String,
    pub journal: u64,
    pub next_usn: i64,
    pub cursor: u64,
    pub baseline: String,
    pub gap: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Journal {
    pub id: u64,
    pub first: i64,
    pub next: i64,
}

#[derive(Clone, Debug)]
pub struct Source {
    pub path: std::path::PathBuf,
    pub directory: bool,
    pub size: i64,
    pub modified: i64,
    pub attributes: u32,
}

#[derive(Clone, Debug, Serialize, Default)]
pub struct Status {
    pub local_root: String,
    pub remote_root: String,
    pub baseline_state: String,
    pub mft_cursor: String,
    pub next_usn: i64,
    pub journal_gap: bool,
    pub copied_files: i64,
    pub copied_bytes: i64,
    pub skipped_locked: i64,
    pub failed_files: i64,
    pub last_error: Option<String>,
    pub pending: i64,
    pub retrying: i64,
    pub failed: i64,
    pub partial_bytes: i64,
}
