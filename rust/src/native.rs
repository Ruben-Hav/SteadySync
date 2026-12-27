//! Small Win32 boundary. File owns every kernel handle; discovery buffers never cross threads.
use crate::model::{Entry, FILE, FOLDER, Journal, MOVED_FOLDER, Source};
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs::File,
    io,
    mem::{size_of, zeroed},
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        io::{AsRawHandle, FromRawHandle},
    },
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::Arc,
};
use windows_sys::Win32::{
    Foundation::*,
    Security::*,
    Storage::FileSystem::*,
    System::{Diagnostics::ToolHelp::*, IO::DeviceIoControl, Ioctl::*, Threading::*},
};

pub fn wide(value: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain(Some(0)).collect()
}
fn wide_path(path: &Path) -> Vec<u16> {
    // Windows allows names that are not valid Unicode. As a string they would change.
    let mut text = wide(path);
    for c in &mut text {
        if *c == u16::from(b'/') {
            *c = u16::from(b'\\');
        }
    }
    let starts = |prefix: &str| {
        text.iter()
            .copied()
            .zip(prefix.encode_utf16())
            .all(|(a, b)| a == b)
    };
    let (prefix, rest) = if starts("\\\\?\\") || starts("\\\\.\\") {
        ("", 0)
    } else if starts("\\\\") {
        ("\\\\?\\UNC\\", 2)
    } else if path.is_absolute() {
        ("\\\\?\\", 0)
    } else {
        ("", 0)
    };
    prefix
        .encode_utf16()
        .chain(text[rest..].iter().copied())
        .collect()
}
pub fn full_path(path: &Path) -> Result<PathBuf> {
    let input = wide(path);
    let mut buffer = vec![0u16; 512];
    // Both buffers are owned for the duration of this synchronous call.
    let mut n = unsafe {
        GetFullPathNameW(
            input.as_ptr(),
            buffer.len() as u32,
            buffer.as_mut_ptr(),
            null_mut(),
        )
    };
    if n as usize >= buffer.len() && n < 32768 {
        buffer.resize(n as usize + 1, 0);
        n = unsafe {
            GetFullPathNameW(
                input.as_ptr(),
                buffer.len() as u32,
                buffer.as_mut_ptr(),
                null_mut(),
            )
        };
    }
    ensure!(
        n > 0 && (n as usize) < buffer.len(),
        "Invalid or too-long path: {}",
        path.display()
    );
    Ok(PathBuf::from(std::ffi::OsString::from_wide(
        &buffer[..n as usize],
    )))
}
pub fn open(path: &Path, access: u32, flags: u32) -> io::Result<File> {
    let path = wide_path(path);
    // The returned handle is transferred once to File, which closes it.
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            null(),
            OPEN_EXISTING,
            flags,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_handle(handle) })
    }
}
fn control(file: &File, code: u32, input: &[u8], output: &mut [u8]) -> io::Result<usize> {
    let mut returned = 0;
    // Handles are synchronous; DeviceIoControl does not retain pointers after return.
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            code,
            if input.is_empty() {
                null()
            } else {
                input.as_ptr().cast()
            },
            input.len() as u32,
            if output.is_empty() {
                null_mut()
            } else {
                output.as_mut_ptr().cast()
            },
            output.len() as u32,
            &mut returned,
            null_mut(),
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(returned as usize)
    }
}
pub fn backup_privilege() -> Result<()> {
    let mut token = null_mut();
    // Current process is a pseudo handle; only the newly opened token is owned.
    if unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )
    } == 0
    {
        return Err(io::Error::last_os_error().into());
    }
    let _token = unsafe { File::from_raw_handle(token) };
    let mut privileges: TOKEN_PRIVILEGES = unsafe { zeroed() };
    privileges.PrivilegeCount = 1;
    privileges.Privileges[0].Attributes = SE_PRIVILEGE_ENABLED;
    let name = wide("SeBackupPrivilege");
    if unsafe { LookupPrivilegeValueW(null(), name.as_ptr(), &mut privileges.Privileges[0].Luid) }
        == 0
    {
        return Err(io::Error::last_os_error().into());
    }
    unsafe { SetLastError(0) };
    let ok = unsafe { AdjustTokenPrivileges(token, 0, &privileges, 0, null_mut(), null_mut()) };
    if ok == 0 || unsafe { GetLastError() } == ERROR_NOT_ALL_ASSIGNED {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

const NEW_JOURNAL_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum size to request, or None when the existing journal is already large enough.
fn journal_size(existing: Option<u64>, minimum: u64) -> Option<u64> {
    match existing {
        None => Some(minimum.max(NEW_JOURNAL_BYTES)),
        Some(maximum) => (maximum < minimum).then_some(minimum),
    }
}

pub struct NtfsVolume {
    pub root: String,
    pub serial: String,
    pub filesystem: String,
    pub root_handle: Arc<File>,
    device: File,
    scratch: Vec<u8>,
    self_ids: std::collections::HashSet<String>,
}
impl NtfsVolume {
    pub fn open(configured: &str) -> Result<Self> {
        let p = full_path(Path::new(configured))?;
        let text = p.to_string_lossy();
        ensure!(
            text.len() >= 3 && text.as_bytes()[1] == b':',
            "NTFS source must have a drive letter"
        );
        let root = format!("{}\\", &text[..2]);
        let root_w = wide(&root);
        let mut serial = 0;
        let mut filesystem = [0u16; 32];
        if unsafe {
            GetVolumeInformationW(
                root_w.as_ptr(),
                null_mut(),
                0,
                &mut serial,
                null_mut(),
                null_mut(),
                filesystem.as_mut_ptr(),
                filesystem.len() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error()).context("Query source volume");
        }
        let filesystem = String::from_utf16_lossy(
            &filesystem[..filesystem
                .iter()
                .position(|c| *c == 0)
                .unwrap_or(filesystem.len())],
        );
        ensure!(
            filesystem.eq_ignore_ascii_case("NTFS"),
            "{root} requires NTFS, found {filesystem}"
        );
        let device = open(
            Path::new(&format!("\\\\.\\{}", &root[..2])),
            GENERIC_READ | GENERIC_WRITE,
            0,
        )
        .context("Open NTFS volume; run as administrator")?;
        let root_handle = Arc::new(open(
            Path::new(&root),
            GENERIC_READ,
            FILE_FLAG_BACKUP_SEMANTICS,
        )?);
        Ok(Self {
            root,
            serial: format!("{serial:08X}"),
            filesystem,
            root_handle,
            device,
            scratch: vec![0; 256 * 1024],
            self_ids: Default::default(),
        })
    }
    fn journal_data(&self) -> Result<[u8; 80]> {
        let mut b = [0u8; 80];
        let n = control(&self.device, FSCTL_QUERY_USN_JOURNAL, &[], &mut b)?;
        ensure!(n >= 56, "Truncated USN journal information");
        Ok(b)
    }
    pub fn query(&self) -> Result<Journal> {
        let b = self.journal_data()?;
        Ok(Journal {
            id: u64_at(&b, 0),
            first: i64_at(&b, 8),
            next: i64_at(&b, 16),
        })
    }
    pub fn journal_maximum(&self) -> Result<u64> {
        Ok(u64_at(&self.journal_data()?, 40))
    }
    /// Creates the journal, or raises the limits of an existing one without losing records.
    fn set_journal_size(&self, maximum: u64) -> Result<()> {
        let mut data = [0u8; 16];
        data[..8].copy_from_slice(&maximum.to_le_bytes());
        data[8..].copy_from_slice(&(maximum / 8).to_le_bytes());
        control(&self.device, FSCTL_CREATE_USN_JOURNAL, &data, &mut [])?;
        Ok(())
    }
    pub fn ensure_journal(&self, minimum: u64) -> Result<Journal> {
        match self.query() {
            Ok(j) => Ok(j),
            Err(e) if os_error(&e) == Some(1179) => {
                self.set_journal_size(journal_size(None, minimum).unwrap_or(NEW_JOURNAL_BYTES))?;
                self.query()
            }
            Err(e) => Err(e),
        }
    }
    /// Returns the old and new maximum when the journal was too small and has been enlarged.
    pub fn enlarge_journal(&self, minimum: u64) -> Result<Option<(u64, u64)>> {
        let before = self.journal_maximum()?;
        let Some(wanted) = journal_size(Some(before), minimum) else {
            return Ok(None);
        };
        self.set_journal_size(wanted)?;
        let after = self.journal_maximum()?;
        ensure!(after >= wanted, "Windows kept the journal at {after} bytes");
        Ok(Some((before, after)))
    }
    pub fn mft(&mut self, cursor: u64) -> Result<(u64, Vec<Entry>, bool)> {
        let mut input = [0u8; 24];
        input[..8].copy_from_slice(&cursor.to_le_bytes());
        input[16..24].copy_from_slice(&i64::MAX.to_le_bytes());
        let n = match control(&self.device, FSCTL_ENUM_USN_DATA, &input, &mut self.scratch) {
            Ok(n) => n,
            Err(e) if e.raw_os_error() == Some(38) => return Ok((cursor, vec![], true)),
            Err(e) => return Err(e.into()),
        };
        ensure!(n >= 8, "Truncated MFT enumeration header");
        let next = u64_at(&self.scratch, 0);
        let entries = parse_records(&self.scratch[8..n], 10)?;
        ensure!(
            next != cursor || entries.is_empty(),
            "MFT enumeration made no progress"
        );
        Ok((next, entries, false))
    }
    pub fn journal(&mut self, start: i64, id: u64) -> Result<(i64, Vec<Entry>)> {
        let mut input = [0u8; 40];
        input[..8].copy_from_slice(&start.to_le_bytes());
        input[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        input[12..16].copy_from_slice(&1u32.to_le_bytes());
        input[32..40].copy_from_slice(&id.to_le_bytes());
        let n = control(
            &self.device,
            FSCTL_READ_USN_JOURNAL,
            &input,
            &mut self.scratch,
        )?;
        ensure!(n >= 8, "Truncated journal read header");
        let next = i64_at(&self.scratch, 0);
        let mut entries = parse_records(&self.scratch[8..n], 100)?;
        entries.retain(|entry| {
            if entry.reason & 0x3000 != 0 {
                self.self_ids.clear();
                return true;
            }
            if entry.reason & 0x200 != 0 {
                self.self_ids
                    .remove(entry.reference.as_deref().unwrap_or(""));
                return true;
            }
            !self
                .self_ids
                .contains(entry.reference.as_deref().unwrap_or(""))
        });
        Ok((next, entries))
    }
    pub fn exclude_self(&mut self, paths: &[PathBuf]) {
        for path in paths.iter().take(8) {
            if !path
                .to_string_lossy()
                .to_lowercase()
                .starts_with(&self.root.to_lowercase())
            {
                continue;
            }
            if let Ok(file) = open(path, FILE_READ_ATTRIBUTES, FILE_FLAG_BACKUP_SEMANTICS) {
                let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { zeroed() };
                if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } != 0 {
                    self.self_ids.insert(format!(
                        "{:016X}",
                        ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64
                    ));
                }
            }
        }
    }
    pub fn clear_exclusions(&mut self) {
        self.self_ids.clear()
    }
}
pub fn resolve(root: &File, reference: &str) -> Result<Option<Source>> {
    let mut descriptor: FILE_ID_DESCRIPTOR = unsafe { zeroed() };
    descriptor.dwSize = size_of::<FILE_ID_DESCRIPTOR>() as u32;
    if let Some(hex) = reference.strip_prefix('X') {
        ensure!(hex.len() == 32, "Malformed extended file identity");
        let mut raw = [0u8; 16];
        for (i, byte) in raw.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)?
        }
        descriptor.Type = ExtendedFileIdType;
        descriptor.Anonymous.ExtendedFileId = FILE_ID_128 { Identifier: raw };
    } else {
        descriptor.Type = FileIdType;
        descriptor.Anonymous.FileId = u64::from_str_radix(reference, 16)? as i64;
    }
    let h = unsafe {
        OpenFileById(
            root.as_raw_handle(),
            &descriptor,
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            null(),
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
        )
    };
    if h == INVALID_HANDLE_VALUE {
        let e = io::Error::last_os_error();
        if matches!(e.raw_os_error(), Some(2 | 3 | 87 | 1168)) {
            return Ok(None);
        }
        return Err(e.into());
    }
    let file = unsafe { File::from_raw_handle(h) };
    let mut path = vec![0u16; 1024];
    loop {
        let n = unsafe { GetFinalPathNameByHandleW(h, path.as_mut_ptr(), path.len() as u32, 0) }
            as usize;
        if n == 0 {
            return Err(io::Error::last_os_error().into());
        }
        if n >= path.len() {
            ensure!(n < 32768, "Resolved path exceeds Windows path limit");
            path.resize(n + 1, 0);
            continue;
        }
        path.truncate(n);
        break;
    }
    let path = PathBuf::from(std::ffi::OsString::from_wide(&path));
    Ok(Some(source_from_file(&file, path)?))
}
/// Something in a folder.
pub struct Child {
    pub reference: String,
    pub attributes: u32,
}
/// Lists what is directly in a folder, a limited number at a time.
pub fn folder_contents(
    folder: &File,
    mut part: impl FnMut(Vec<Child>) -> Result<()>,
) -> Result<()> {
    // Windows wants this aligned to 8 bytes.
    let mut buffer = vec![0u64; 8 * 1024];
    let size = buffer.len() * size_of::<u64>();
    loop {
        // The buffer outlives this synchronous call.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                folder.as_raw_handle(),
                FileIdBothDirectoryInfo,
                buffer.as_mut_ptr().cast(),
                size as u32,
            )
        };
        if ok == 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                return Ok(());
            }
            return Err(e.into());
        }
        let bytes = unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), size) };
        part(parse_folder(bytes)?)?;
    }
}
/// Reads FILE_ID_BOTH_DIR_INFO records.
fn parse_folder(bytes: &[u8]) -> Result<Vec<Child>> {
    let mut children = Vec::new();
    let mut offset = 0;
    loop {
        let b = bytes
            .get(offset..)
            .filter(|b| b.len() >= 104)
            .context("Truncated folder record")?;
        let name = b[104..]
            .get(..u32_at(b, 60) as usize)
            .context("Truncated name in folder record")?;
        if name != [b'.', 0] && name != [b'.', 0, b'.', 0] {
            children.push(Child {
                reference: format!("{:016X}", u64_at(b, 96)),
                attributes: u32_at(b, 56),
            });
        }
        match u32_at(b, 0) as usize {
            0 => return Ok(children),
            next => offset += next,
        }
    }
}
pub fn source_from_file(file: &File, path: PathBuf) -> Result<Source> {
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { zeroed() };
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(Source {
        path,
        directory: info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0,
        size: (((info.nFileSizeHigh as u64) << 32) | info.nFileSizeLow as u64).try_into()?,
        modified: ((((info.ftLastWriteTime.dwHighDateTime as u64) << 32)
            | info.ftLastWriteTime.dwLowDateTime as u64)
            + 504_911_232_000_000_000)
            .try_into()?,
        attributes: info.dwFileAttributes,
    })
}
pub fn source_path(path: &Path) -> Result<Source> {
    let file = open(
        path,
        FILE_READ_ATTRIBUTES,
        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
    )?;
    source_from_file(&file, path.to_owned())
}
pub fn probe_identity(path: &Path) -> Result<Source> {
    let path = full_path(path)?;
    let file = open(
        &path,
        FILE_READ_ATTRIBUTES,
        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
    )?;
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { zeroed() };
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    let reference = format!(
        "{:016X}",
        ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64
    );
    let text = path.to_string_lossy();
    ensure!(
        text.as_bytes().get(1) == Some(&b':'),
        "Probe requires a local drive path"
    );
    let root = open(
        Path::new(&format!("{}\\", &text[..2])),
        GENERIC_READ,
        FILE_FLAG_BACKUP_SEMANTICS,
    )?;
    let source = resolve(&root, &reference)?.context("File identity disappeared during probe")?;
    ensure!(
        crate::copy::plain(&source.path).eq_ignore_ascii_case(&crate::copy::plain(&path)),
        "File-ID probe resolved a different path"
    );
    Ok(source)
}
pub fn file_usn(file: &File) -> Option<i64> {
    let mut b = [0u8; 128];
    let n = control(file, FSCTL_READ_FILE_USN_DATA, &[], &mut b).ok()?;
    if n < 32 {
        return None;
    }
    match u16_at(&b, 4) {
        2 => Some(i64_at(&b, 24)),
        3 if n >= 48 => Some(i64_at(&b, 40)),
        _ => None,
    }
}
pub fn set_modified(file: &File, ticks: i64) -> Result<()> {
    let ticks: u64 = (ticks - 504_911_232_000_000_000).try_into()?;
    let value = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    if unsafe { SetFileTime(file.as_raw_handle(), null(), null(), &value) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}
pub fn replace(temp: &Path, dest: &Path) -> Result<()> {
    let (temp, dest) = (wide_path(temp), wide_path(dest));
    if unsafe {
        MoveFileExW(
            temp.as_ptr(),
            dest.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}
/// Combine timestamp and supported DOS attributes on the existing handle.
/// Read-only is applied after rename, so failed-copy cleanup can still remove the temp.
pub fn set_copy_metadata(file: &File, ticks: i64, attributes: u32) -> Result<bool> {
    let write_time = ticks
        .checked_sub(504_911_232_000_000_000)
        .context("Invalid file timestamp")?;
    ensure!(write_time >= 0, "File timestamp predates FILETIME");
    // FILE_BASIC_INFO treats zero as "unchanged". SetFileTime can represent the epoch.
    if write_time == 0 {
        set_modified(file, ticks)?;
        return Ok(false);
    }
    let value = FILE_BASIC_INFO {
        CreationTime: 0,
        LastAccessTime: 0,
        LastWriteTime: write_time,
        ChangeTime: 0,
        FileAttributes: {
            let value = attributes
                & (FILE_ATTRIBUTE_ARCHIVE
                    | FILE_ATTRIBUTE_HIDDEN
                    | FILE_ATTRIBUTE_SYSTEM
                    | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED
                    | FILE_ATTRIBUTE_TEMPORARY);
            if value == 0 {
                FILE_ATTRIBUTE_NORMAL
            } else {
                value
            }
        },
    };
    if unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileBasicInfo,
            (&value as *const FILE_BASIC_INFO).cast(),
            size_of::<FILE_BASIC_INFO>() as u32,
        )
    } == 0
    {
        let error = io::Error::last_os_error();
        if matches!(error.raw_os_error(), Some(1 | 50 | 87)) {
            set_modified(file, ticks)?;
            return Ok(false);
        }
        return Err(error.into());
    }
    Ok(true)
}
pub fn attributes(path: &Path, attributes: u32) {
    let attributes = attributes
        & !(FILE_ATTRIBUTE_DIRECTORY
            | FILE_ATTRIBUTE_REPARSE_POINT
            | FILE_ATTRIBUTE_DEVICE
            | FILE_ATTRIBUTE_OFFLINE);
    let path = wide_path(path);
    unsafe {
        SetFileAttributesW(
            path.as_ptr(),
            if attributes == 0 {
                FILE_ATTRIBUTE_NORMAL
            } else {
                attributes
            },
        )
    };
}
pub fn os_error(e: &anyhow::Error) -> Option<i32> {
    e.chain().find_map(|e| {
        e.downcast_ref::<io::Error>()
            .and_then(io::Error::raw_os_error)
    })
}
pub fn other_engine_running() -> Result<bool> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error().into());
    }
    let _owned = unsafe { File::from_raw_handle(snapshot) };
    let mut entry: PROCESSENTRY32W = unsafe { zeroed() };
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
    let mut valid = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
    while valid {
        let n = entry
            .szExeFile
            .iter()
            .position(|c| *c == 0)
            .unwrap_or(entry.szExeFile.len());
        if entry.th32ProcessID != std::process::id()
            && String::from_utf16_lossy(&entry.szExeFile[..n])
                .eq_ignore_ascii_case("SteadySync.exe")
        {
            return Ok(true);
        }
        valid = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
    }
    Ok(false)
}
pub fn named_mutex(name: &str) -> Result<File> {
    let name = wide(name);
    let handle = unsafe { CreateMutexW(null(), 1, name.as_ptr()) };
    if handle.is_null() {
        return Err(io::Error::last_os_error().into());
    }
    let file = unsafe { File::from_raw_handle(handle) };
    ensure!(
        unsafe { GetLastError() } != ERROR_ALREADY_EXISTS,
        "Another SteadySync process holds this instance lock"
    );
    Ok(file)
}
pub fn detach_console() {
    unsafe { windows_sys::Win32::System::Console::FreeConsole() };
}
pub fn parse_records(bytes: &[u8], priority: i64) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    let mut offset = 0;
    while offset < bytes.len() {
        ensure!(bytes.len() - offset >= 8, "Truncated USN record header");
        let b = &bytes[offset..];
        let len = u32_at(b, 0) as usize;
        ensure!(len >= 8 && len <= b.len(), "Invalid USN record length");
        let (reference, usn, reason, attributes) = match u16_at(b, 4) {
            2 if len >= 60 => (
                format!("{:016X}", u64_at(b, 8)),
                i64_at(b, 24),
                u32_at(b, 40),
                u32_at(b, 52),
            ),
            3 if len >= 76 => (
                format!(
                    "X{}",
                    b[8..24]
                        .iter()
                        .map(|v| format!("{v:02X}"))
                        .collect::<String>()
                ),
                i64_at(b, 40),
                u32_at(b, 56),
                u32_at(b, 68),
            ),
            version => bail!(
                "Unsupported or truncated USN record version {version}; cursor was not advanced"
            ),
        };
        entries.push(Entry {
            key: format!("F:{reference}"),
            reference: Some(reference),
            usn,
            kind: if attributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
                FILE
            } else if reason & USN_REASON_RENAME_NEW_NAME != 0 {
                MOVED_FOLDER
            } else {
                FOLDER
            },
            relative: None,
            priority,
            reason,
        });
        offset += len;
    }
    Ok(entries)
}
fn u16_at(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes(b[o..o + 2].try_into().unwrap())
}
fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}
fn i64_at(b: &[u8], o: usize) -> i64 {
    i64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;
    const MIB: u64 = 1024 * 1024;
    #[test]
    fn journal_only_grows() {
        assert_eq!(journal_size(None, 0), Some(64 * MIB));
        assert_eq!(journal_size(None, 512 * MIB), Some(512 * MIB));
        assert_eq!(journal_size(Some(32 * MIB), 0), None);
        assert_eq!(journal_size(Some(32 * MIB), 512 * MIB), Some(512 * MIB));
        assert_eq!(journal_size(Some(512 * MIB), 512 * MIB), None);
        assert_eq!(journal_size(Some(1024 * MIB), 512 * MIB), None);
    }
    /// Changes the journal of the drive named in STEADYSYNC_JOURNAL_TEST_DRIVE, such as `T:`.
    #[test]
    #[ignore = "Requires administrator rights and a disposable NTFS drive"]
    fn journal_enlarges_on_real_drive() {
        let drive = std::env::var("STEADYSYNC_JOURNAL_TEST_DRIVE").expect("disposable drive");
        let system = std::env::var("SystemDrive").unwrap();
        assert!(
            !drive.eq_ignore_ascii_case(&system),
            "Not on the Windows drive"
        );
        let volume = NtfsVolume::open(&format!("{drive}\\")).unwrap();
        let before = volume.ensure_journal(0).unwrap();
        let old = volume.journal_maximum().unwrap();
        let wanted = old + 64 * MIB;
        std::fs::write(format!("{drive}\\steadysync-journal-test.txt"), "x").unwrap();
        let (from, to) = volume.enlarge_journal(wanted).unwrap().unwrap();
        assert_eq!(from, old);
        assert!(to >= wanted);
        let after = volume.query().unwrap();
        assert_eq!(after.id, before.id, "Journal was replaced");
        assert_eq!(after.first, before.first, "Records were dropped");
        assert!(after.next > before.next);
        assert_eq!(volume.enlarge_journal(wanted).unwrap(), None);
        assert_eq!(volume.enlarge_journal(0).unwrap(), None);
        assert_eq!(volume.journal_maximum().unwrap(), to);
    }
}
