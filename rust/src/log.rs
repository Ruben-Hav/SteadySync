use anyhow::Result;
use std::{
    fs::{File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
};
pub struct Log {
    inner: Mutex<LogFile>,
}
struct LogFile {
    path: PathBuf,
    file: Option<File>,
}
impl Log {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?
        }
        let mut inner = LogFile {
            path: path.to_owned(),
            file: None,
        };
        inner.rotate()?;
        inner.file = Some(OpenOptions::new().create(true).append(true).open(path)?);
        Ok(Self {
            inner: Mutex::new(inner),
        })
    }
    pub fn write(&self, level: &str, message: &str) {
        if let Ok(mut inner) = self.inner.lock() {
            if inner.file.is_none() {
                inner.file = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&inner.path)
                    .ok();
            }
            if let Some(file) = inner.file.as_mut() {
                let _ = writeln!(
                    file,
                    "{} [{level}] {}",
                    crate::store::timestamp(),
                    message.replace(['\r', '\n'], " ")
                );
            }
            if inner
                .file
                .as_ref()
                .and_then(|f| f.metadata().ok())
                .is_some_and(|m| m.len() > 10 * 1024 * 1024)
            {
                inner.file.take();
                let _ = inner.rotate();
                inner.file = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&inner.path)
                    .ok();
            }
        }
    }
}
impl LogFile {
    fn rotate(&mut self) -> Result<()> {
        if std::fs::metadata(&self.path).is_ok_and(|m| m.len() > 10 * 1024 * 1024) {
            let previous = PathBuf::from(format!("{}.1", self.path.display()));
            if previous.exists() {
                std::fs::remove_file(&previous)?
            }
            std::fs::rename(&self.path, previous)?;
        }
        Ok(())
    }
}
