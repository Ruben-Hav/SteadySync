//! The part of config.toml that the settings window edits. Comments and other keys survive.
use crate::config::{Config, Settings};
use anyhow::{Context, Result, bail, ensure};
use std::path::{Path, PathBuf};
use toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table, TableLike, Value, table};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Drive {
    pub local: String,
    pub remote: String,
    /// Position in the file, so extra keys of an existing entry are kept.
    entry: Option<usize>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct Form {
    pub copy_workers: String,
    pub adaptive: bool,
    pub max_megabytes: String,
    pub max_files: String,
    pub log_file: String,
    pub state_file: String,
    pub drives: Vec<Drive>,
    pub ignored: Vec<String>,
}

fn read(path: &Path) -> Result<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text.trim_start_matches('\u{feff}').to_owned()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e).with_context(|| format!("Read {}", path.display())),
    }
}
fn backup(path: &Path) -> PathBuf {
    path.with_extension("toml.bak")
}
/// Puts back the file that the last save replaced.
pub fn restore(path: &Path) -> Result<()> {
    std::fs::copy(backup(path), path).context("Restore the previous settings")?;
    Ok(())
}
fn number(value: &Value) -> Option<f64> {
    value
        .as_float()
        .or_else(|| value.as_integer().map(|n| n as f64))
}
fn set(table: &mut dyn TableLike, key: &str, new: Value) {
    let Some(old) = table.get_mut(key).and_then(Item::as_value_mut) else {
        table.insert(key, Item::Value(new));
        return;
    };
    let same = match (number(old), number(&new)) {
        (Some(a), Some(b)) => a == b,
        _ => old.type_name() == new.type_name() && text(old) == text(&new),
    };
    if !same {
        let decor = old.decor().clone();
        *old = new;
        *old.decor_mut() = decor;
    }
}
fn text(value: &Value) -> String {
    match value {
        Value::String(s) => s.value().clone(),
        Value::Boolean(b) => b.value().to_string(),
        other => other.to_string(),
    }
}
fn names(document: &DocumentMut) -> Vec<String> {
    document
        .get("ignore")
        .and_then(|i| i.get("directories"))
        .and_then(Item::as_array)
        .map(|a| a.iter().map(text).collect())
        .unwrap_or_default()
}
fn entries(document: &DocumentMut) -> Result<ArrayOfTables> {
    match document.get("mappings") {
        None => Ok(ArrayOfTables::new()),
        Some(item) => item
            .clone()
            .into_array_of_tables()
            .map_err(|_| anyhow::anyhow!("mappings is not a list of drives")),
    }
}
/// `c`, `c:` and `c:\` all mean the drive; a bare `c:` would otherwise be its current folder.
fn drive_root(path: &str) -> String {
    let bytes = path.as_bytes();
    if matches!(bytes, [c] | [c, b':'] | [c, b':', b'\\' | b'/'] if c.is_ascii_alphabetic()) {
        format!("{}:\\", path[..1].to_ascii_uppercase())
    } else {
        path.to_owned()
    }
}

impl Form {
    pub fn load(path: &Path) -> Result<Self> {
        Self::parse(&read(path)?).with_context(|| format!("Read {}", path.display()))
    }
    fn parse(source: &str) -> Result<Self> {
        let document: DocumentMut = source.parse()?;
        let settings = document.get("settings");
        let value = |key: &str| settings.and_then(|s| s.get(key)).and_then(Item::as_value);
        let numeric = |key: &str, default: f64| value(key).and_then(number).unwrap_or(default);
        let string = |key: &str, default: &Path| {
            value(key).map_or_else(|| default.display().to_string().replace('/', "\\"), text)
        };
        let defaults = Settings::default();
        let field = |table: &Table, key: &str| {
            table
                .get(key)
                .and_then(Item::as_value)
                .map(text)
                .unwrap_or_default()
        };
        Ok(Self {
            copy_workers: numeric("copy_workers", defaults.copy_workers as f64).to_string(),
            adaptive: value("adaptive_bandwidth")
                .and_then(Value::as_bool)
                .unwrap_or(defaults.adaptive_bandwidth),
            max_megabytes: numeric(
                "max_megabytes_per_second",
                defaults.max_megabytes_per_second,
            )
            .to_string(),
            max_files: numeric("max_files_per_second", defaults.max_files_per_second.into())
                .to_string(),
            log_file: string("log_file", &defaults.log_file),
            state_file: string("state_file", &defaults.state_file),
            drives: entries(&document)?
                .iter()
                .enumerate()
                .map(|(i, t)| Drive {
                    local: field(t, "local"),
                    remote: field(t, "remote"),
                    entry: Some(i),
                })
                .collect(),
            ignored: names(&document),
        })
    }
    /// Tidies what was typed and explains the first problem in plain words.
    pub fn checked(mut self) -> Result<Self> {
        for value in [
            &mut self.copy_workers,
            &mut self.max_megabytes,
            &mut self.max_files,
            &mut self.log_file,
            &mut self.state_file,
        ] {
            *value = value.trim().to_owned();
        }
        self.max_megabytes = self.max_megabytes.replace(',', ".");
        ensure!(
            matches!(self.copy_workers.parse::<u32>(), Ok(1..=8)),
            "Copy workers must be a whole number from 1 to 8."
        );
        ensure!(
            matches!(self.max_files.parse::<u32>(), Ok(1..)),
            "Files per second must be a whole number above 0."
        );
        ensure!(
            matches!(self.max_megabytes.parse::<f64>(), Ok(n) if n > 0.0 && n <= 1_048_576.0),
            "Megabytes per second must be a number above 0."
        );
        ensure!(
            !self.log_file.is_empty() && !self.state_file.is_empty(),
            "The log file and the state file both need a location."
        );
        for drive in &mut self.drives {
            drive.local = drive_root(drive.local.trim());
            drive.remote = drive.remote.trim().to_owned();
        }
        self.drives
            .retain(|d| !d.local.is_empty() || !d.remote.is_empty());
        ensure!(
            !self.drives.is_empty(),
            "Add at least one drive to back up."
        );
        for (i, drive) in self.drives.iter().enumerate() {
            let local = drive.local.as_bytes();
            if !matches!(local, [c, b':', b'\\' | b'/', ..] if c.is_ascii_alphabetic()) {
                bail!(
                    "\"{}\" is not a drive or folder on this PC, such as C:\\",
                    drive.local
                );
            }
            let remote = drive.remote.as_bytes();
            if !drive.remote.starts_with("\\\\") && !matches!(remote, [_, b':', b'\\' | b'/', ..]) {
                bail!(
                    "The backup folder for {} must be a full path, such as \\\\nas\\Backups\\PC",
                    drive.local
                );
            }
            ensure!(
                !self.drives[..i]
                    .iter()
                    .any(|d| d.local.eq_ignore_ascii_case(&drive.local)),
                "{} is in the list twice.",
                drive.local
            );
        }
        self.ignored = self
            .ignored
            .iter()
            .map(|n| n.trim().to_owned())
            .filter(|n| !n.is_empty())
            .collect();
        if let Some(name) = self.ignored.iter().find(|n| n.contains(['\\', '/', ':'])) {
            bail!("Ignored folders are names such as node_modules, not paths: {name}");
        }
        Ok(self)
    }
    /// Local roots whose backup folder differs from `before`.
    pub fn moved(&self, before: &Self) -> Vec<String> {
        let same = |a: &str, b: &str| {
            a.trim_end_matches(['\\', '/'])
                .eq_ignore_ascii_case(b.trim_end_matches(['\\', '/']))
        };
        self.drives
            .iter()
            .filter(|new| {
                before
                    .drives
                    .iter()
                    .any(|old| same(&old.local, &new.local) && !same(&old.remote, &new.remote))
            })
            .map(|d| d.local.clone())
            .collect()
    }
    fn render(&self, source: &str) -> Result<String> {
        let mut document: DocumentMut = source.parse()?;
        let settings = document
            .entry("settings")
            .or_insert_with(table)
            .as_table_like_mut()
            .context("[settings] is not a section")?;
        set(
            settings,
            "copy_workers",
            self.copy_workers.parse::<i64>()?.into(),
        );
        set(
            settings,
            "max_megabytes_per_second",
            self.max_megabytes.parse::<f64>()?.into(),
        );
        set(
            settings,
            "max_files_per_second",
            self.max_files.parse::<i64>()?.into(),
        );
        set(settings, "adaptive_bandwidth", self.adaptive.into());
        set(settings, "log_file", self.log_file.as_str().into());
        set(settings, "state_file", self.state_file.as_str().into());
        let old = entries(&document)?;
        let mut mappings = ArrayOfTables::new();
        for drive in &self.drives {
            let mut entry = drive
                .entry
                .and_then(|i| old.get(i))
                .cloned()
                .unwrap_or_default();
            set(&mut entry, "local", drive.local.as_str().into());
            set(&mut entry, "remote", drive.remote.as_str().into());
            mappings.push(entry);
        }
        document.insert("mappings", Item::ArrayOfTables(mappings));
        if names(&document) != self.ignored {
            document
                .entry("ignore")
                .or_insert_with(table)
                .as_table_like_mut()
                .context("[ignore] is not a section")?
                .insert(
                    "directories",
                    Item::Value(self.ignored.iter().collect::<Array>().into()),
                );
        }
        Ok(document.to_string())
    }
    /// Replaces the file only when the engine can load the result; keeps the old one as .bak.
    pub fn save(&self, path: &Path) -> Result<()> {
        let folder = path.parent().context("Settings folder")?;
        std::fs::create_dir_all(folder)?;
        let fresh = path.with_extension("toml.new");
        std::fs::write(&fresh, self.render(&read(path)?)?)?;
        let saved = Config::load(&fresh).and_then(|_| {
            if path.exists() {
                std::fs::copy(path, backup(path))?;
            }
            Ok(std::fs::rename(&fresh, path)?)
        });
        if saved.is_err() {
            let _ = std::fs::remove_file(&fresh);
        }
        saved
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const FILE: &str = r#"# mine
[settings]
copy_workers = 4 # quiet NAS
max_megabytes_per_second = 10.0
idle_poll_seconds = 7
log_file = '%TEMP%\steadysync-form.log'

[[mappings]]
local = "C:\\"
remote = "\\\\nas\\PC\\C"
journal_megabytes = 256 # keep

[[mappings]]
local = "D:\\"
remote = "\\\\nas\\PC\\D"

[ignore]
directories = ["CrossDevice"]
"#;
    fn drive(local: &str, remote: &str) -> Drive {
        Drive {
            local: local.into(),
            remote: remote.into(),
            entry: None,
        }
    }
    #[test]
    fn unchanged_form_keeps_the_file() {
        let form = Form::parse(FILE).unwrap().checked().unwrap();
        assert_eq!(form.max_megabytes, "10");
        let text = form.render(FILE).unwrap();
        for line in FILE.lines() {
            assert!(text.contains(line), "lost: {line}\n{text}");
        }
        assert_eq!(Form::parse(&text).unwrap(), form);
    }
    #[test]
    fn edits_keep_comments_and_other_keys() {
        let mut form = Form::parse(FILE).unwrap();
        form.copy_workers = " 8 ".into();
        form.max_megabytes = "2,5".into();
        form.adaptive = false;
        form.drives.remove(1);
        form.drives[0].remote = r"\\other\C".into();
        form.drives.push(drive("e", r"\\nas\PC\E"));
        form.drives.push(Drive::default());
        form.ignored = vec!["CrossDevice".into(), " node_modules ".into(), "".into()];
        let before = Form::parse(FILE).unwrap();
        let form = form.checked().unwrap();
        assert_eq!(form.moved(&before), [r"C:\"]);
        let text = form.render(FILE).unwrap();
        for part in [
            "# mine",
            "copy_workers = 8 # quiet NAS",
            "max_megabytes_per_second = 2.5",
            "adaptive_bandwidth = false",
            "idle_poll_seconds = 7",
            "journal_megabytes = 256 # keep",
        ] {
            assert!(text.contains(part), "missing: {part}\n{text}");
        }
        let again = Form::parse(&text).unwrap();
        assert_eq!(again.drives.len(), 2);
        assert_eq!(again.drives[1].local, r"E:\");
        assert_eq!(again.ignored, ["CrossDevice", "node_modules"]);
        assert!(!text.contains(r"PC\\D"), "removed drive is still there");
    }
    #[test]
    fn problems_are_refused() {
        let good = Form::parse(FILE).unwrap();
        let bad = |change: &dyn Fn(&mut Form)| {
            let mut form = good.clone();
            change(&mut form);
            form.checked().unwrap_err().to_string()
        };
        assert!(bad(&|f| f.copy_workers = "9".into()).contains("1 to 8"));
        assert!(bad(&|f| f.max_files = "0".into()).contains("Files per second"));
        assert!(bad(&|f| f.max_megabytes = "fast".into()).contains("Megabytes"));
        assert!(bad(&|f| f.state_file.clear()).contains("location"));
        assert!(bad(&|f| f.drives.clear()).contains("at least one"));
        assert!(bad(&|f| f.drives[0].remote = "Backups".into()).contains("full path"));
        assert!(bad(&|f| f.drives[0].local = r"\\nas\x".into()).contains("on this PC"));
        assert!(bad(&|f| f.drives.push(drive("c:", r"\\nas\x"))).contains("twice"));
        assert!(bad(&|f| f.ignored.push(r"C:\Temp".into())).contains("not paths"));
    }
    #[test]
    fn new_file_gets_the_defaults_and_can_be_restored() {
        let folder = std::env::temp_dir().join(format!("steadysync-form-{}", std::process::id()));
        let path = folder.join("config.toml");
        let mut form = Form::load(&path).unwrap();
        assert_eq!(
            (form.copy_workers.as_str(), form.max_files.as_str()),
            ("8", "250")
        );
        assert_eq!(form.max_megabytes, "10");
        assert!(
            form.log_file.ends_with(r"\SteadySync\sync.log"),
            "{}",
            form.log_file
        );
        assert!(form.state_file.ends_with(r"\SteadySync\state-final.db"));
        form.drives.push(drive(r"C:\", r"\\nas\PC\C"));
        form.save(&path).unwrap();
        let first = std::fs::read_to_string(&path).unwrap();
        assert_eq!(Config::load(&path).unwrap().settings.copy_workers, 8);
        form.copy_workers = "2".into();
        form.save(&path).unwrap();
        assert_eq!(Config::load(&path).unwrap().settings.copy_workers, 2);
        // Overlapping trees load in the form but not in the engine: nothing may be replaced.
        form.drives[0].remote = r"C:\backup".into();
        assert!(form.save(&path).is_err());
        assert_eq!(Config::load(&path).unwrap().settings.copy_workers, 2);
        restore(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), first);
        std::fs::remove_dir_all(folder).unwrap();
    }
}
