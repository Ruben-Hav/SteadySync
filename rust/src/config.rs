use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Deserialize)]
pub struct Mapping {
    pub local: String,
    pub remote: String,
    /// Smallest NTFS change journal for this drive; 0 leaves the existing one alone.
    #[serde(default)]
    pub journal_megabytes: Option<u32>,
}
/// Windows defaults to 32 MiB, which a busy system drive can overwrite before it is read.
const SYSTEM_DRIVE_JOURNAL_MEGABYTES: u32 = 512;
impl Mapping {
    pub fn journal_minimum(&self) -> u64 {
        let megabytes = self.journal_megabytes.unwrap_or_else(|| {
            let system = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
            match self.local.get(..2) {
                Some(drive) if drive.eq_ignore_ascii_case(&system) => {
                    SYSTEM_DRIVE_JOURNAL_MEGABYTES
                }
                _ => 0,
            }
        });
        u64::from(megabytes) * 1024 * 1024
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub max_megabytes_per_second: f64,
    pub max_files_per_second: u32,
    pub log_file: PathBuf,
    pub state_file: PathBuf,
    pub max_pending_baseline_jobs: i64,
    pub copy_checkpoint_megabytes: u32,
    pub idle_poll_seconds: u64,
    pub copy_workers: usize,
    pub journal_poll_milliseconds: u64,
    pub state_batch_size: usize,
    pub state_flush_milliseconds: u64,
    pub directory_cache_entries: usize,
    pub change_debounce_seconds: i64,
    pub max_change_debounce_seconds: i64,
    pub sqlite_cache_megabytes: u32,
    pub claim_batch_size: usize,
    pub changed_copy_cooldown_seconds: i64,
    pub max_changed_copy_cooldown_seconds: i64,
    pub small_file_megabytes: u32,
    pub max_large_copy_workers: usize,
    pub copy_turn_megabytes: u32,
    pub file_metadata_fast_path: bool,
    pub flush_small_files: bool,
    pub adaptive_bandwidth: bool,
    pub adaptive_start_megabytes_per_second: f64,
    pub adaptive_min_megabytes_per_second: f64,
    pub adaptive_latency_milliseconds: f64,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            max_megabytes_per_second: 10.0,
            max_files_per_second: 250,
            log_file: PathBuf::from(std::env::var_os("APPDATA").unwrap_or_else(|| ".".into()))
                .join("SteadySync/sync.log"),
            state_file: PathBuf::from(
                std::env::var_os("ProgramData").unwrap_or_else(|| "C:\\ProgramData".into()),
            )
            .join("SteadySync/state-final.db"),
            max_pending_baseline_jobs: 25_000,
            copy_checkpoint_megabytes: 32,
            idle_poll_seconds: 5,
            copy_workers: 8,
            journal_poll_milliseconds: 1_000,
            state_batch_size: 16,
            state_flush_milliseconds: 250,
            directory_cache_entries: 1024,
            change_debounce_seconds: 5,
            max_change_debounce_seconds: 30,
            sqlite_cache_megabytes: 2,
            claim_batch_size: 16,
            changed_copy_cooldown_seconds: 30,
            max_changed_copy_cooldown_seconds: 300,
            small_file_megabytes: 1,
            max_large_copy_workers: 2,
            copy_turn_megabytes: 32,
            file_metadata_fast_path: true,
            flush_small_files: true,
            adaptive_bandwidth: true,
            adaptive_start_megabytes_per_second: 0.5,
            adaptive_min_megabytes_per_second: 0.125,
            adaptive_latency_milliseconds: 10.0,
        }
    }
}
#[derive(Default, Deserialize)]
struct Ignore {
    #[serde(default)]
    directories: Vec<String>,
}
#[derive(Deserialize)]
struct Document {
    #[serde(default)]
    settings: Settings,
    mappings: Vec<Mapping>,
    #[serde(default)]
    ignore: Ignore,
}

#[derive(Clone)]
pub struct Config {
    pub settings: Settings,
    pub mappings: Vec<Mapping>,
    pub ignored: HashSet<String>,
}
/// Folders that are never backed up, wherever they are. NearDisk keeps its index and copies of
/// files in the first one, and those files are on the NAS already. What is in the Recycle Bin is
/// still in the backup at its old place, so deleting a folder must not copy it all again. Windows
/// keeps its own data in the last one, and deleted files that a program still has open.
const ALWAYS_IGNORED: [&str; 3] = ["NearDiskCache", "$RECYCLE.BIN", "$Extend"];
/// Every folder name to skip: these ones and the ones that are always skipped.
pub fn ignored_folders(names: Vec<String>) -> HashSet<String> {
    names
        .into_iter()
        .chain(ALWAYS_IGNORED.map(String::from))
        .map(|name| name.to_lowercase())
        .collect()
}
impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).context("Read configuration")?;
        let mut doc: Document = toml_edit::de::from_str(text.trim_start_matches('\u{feff}'))
            .context("Parse configuration TOML")?;
        ensure!(
            !doc.mappings.is_empty(),
            "At least one [[mappings]] entry is required"
        );
        doc.settings.validate()?;
        let base = crate::native::full_path(path)?
            .parent()
            .context("Configuration parent directory")?
            .to_owned();
        doc.settings.log_file = expand_path(&doc.settings.log_file, &base)?;
        doc.settings.state_file = expand_path(&doc.settings.state_file, &base)?;
        let state = doc.settings.state_file.to_string_lossy().to_lowercase();
        let log = doc.settings.log_file.to_string_lossy().to_lowercase();
        ensure!(
            log != state && !log.starts_with(&(state + "-")),
            "Log path must differ from the state database and its SQLite sidecars"
        );
        for m in &mut doc.mappings {
            ensure!(
                !m.local.is_empty() && !m.remote.is_empty(),
                "Mappings require local and remote paths"
            );
            m.local = root_string(&expand_path(Path::new(&m.local), &base)?);
            m.remote = root_string(&expand_path(Path::new(&m.remote), &base)?);
            ensure!(
                m.local.as_bytes().get(1) == Some(&b':'),
                "Source must be on a local NTFS drive"
            );
            ensure!(
                !m.local.eq_ignore_ascii_case(&m.remote),
                "Source and destination must differ"
            );
            ensure!(
                matches!(m.journal_megabytes, None | Some(0 | 32..=4096)),
                "journal_megabytes must be 0 or between 32 and 4096"
            );
        }
        for source in &doc.mappings {
            for destination in &doc.mappings {
                let local = source.local.to_lowercase();
                let remote = destination.remote.to_lowercase();
                ensure!(
                    !remote.starts_with(&local) && !local.starts_with(&remote),
                    "Source and destination trees must not overlap"
                );
            }
        }
        Ok(Self {
            settings: doc.settings,
            mappings: doc.mappings,
            ignored: ignored_folders(doc.ignore.directories),
        })
    }
}
impl Settings {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.max_megabytes_per_second.is_finite()
                && self.max_megabytes_per_second >= 1.0 / 1_048_576.0
                && self.max_megabytes_per_second <= 1_048_576.0,
            "Invalid max_megabytes_per_second"
        );
        ensure!(
            self.max_files_per_second > 0
                && (100..=i32::MAX as i64).contains(&self.max_pending_baseline_jobs)
                && self.copy_checkpoint_megabytes >= 1
                && self.idle_poll_seconds >= 1,
            "Invalid rate, baseline allowance, checkpoint or polling interval"
        );
        ensure!(
            self.adaptive_start_megabytes_per_second.is_finite()
                && self.adaptive_min_megabytes_per_second.is_finite()
                && self.adaptive_latency_milliseconds.is_finite()
                && (0.001..=1024.0).contains(&self.adaptive_min_megabytes_per_second)
                && (self.adaptive_min_megabytes_per_second..=1024.0)
                    .contains(&self.adaptive_start_megabytes_per_second)
                && (1.0..=100.0).contains(&self.adaptive_latency_milliseconds),
            "Invalid adaptive bandwidth limits"
        );
        ensure!(
            (1..=8).contains(&self.copy_workers)
                && (1..=8).contains(&self.max_large_copy_workers)
                && (1..=16).contains(&self.small_file_megabytes)
                && self.copy_turn_megabytes <= 1024
                && (100..=60_000).contains(&self.journal_poll_milliseconds)
                && (1..=256).contains(&self.state_batch_size)
                && (10..=5000).contains(&self.state_flush_milliseconds)
                && self.directory_cache_entries <= 16_384
                && (0..=300).contains(&self.change_debounce_seconds)
                && (self.change_debounce_seconds..=3600)
                    .contains(&self.max_change_debounce_seconds)
                && (1..=64).contains(&self.sqlite_cache_megabytes)
                && (self.copy_workers..=16).contains(&self.claim_batch_size)
                && (0..=300).contains(&self.changed_copy_cooldown_seconds)
                && (self.changed_copy_cooldown_seconds..=3600)
                    .contains(&self.max_changed_copy_cooldown_seconds),
            "Invalid resource, debounce or cooldown limits"
        );
        Ok(())
    }
}
pub fn root_string(path: &Path) -> String {
    format!("{}\\", path.to_string_lossy().trim_end_matches(['\\', '/']))
}
fn expand_path(path: &Path, base: &Path) -> Result<PathBuf> {
    let value = path.to_str().context("Configuration path is not Unicode")?;
    let mut expanded = String::new();
    let mut rest = value;
    while let Some(start) = rest.find('%') {
        expanded.push_str(&rest[..start]);
        rest = &rest[start + 1..];
        if let Some(end) = rest.find('%') {
            let name = &rest[..end];
            match std::env::var(name) {
                Ok(v) => expanded.push_str(&v),
                Err(_) => bail!("Environment variable %{name}% is undefined"),
            }
            rest = &rest[end + 1..];
        } else {
            expanded.push('%');
            break;
        }
    }
    expanded.push_str(rest);
    let p = PathBuf::from(expanded);
    crate::native::full_path(&if p.is_absolute() { p } else { base.join(p) })
}
