# SteadySync for developers

SteadySync is one Windows program written in Rust. SQLite and the Microsoft C runtime are built in, so it needs no other files.

## Build and test

You need Rust and the Visual Studio C++ build tools. Run this from the root of the repository:

```powershell
cargo test --manifest-path rust/Cargo.toml -- --test-threads=1
cargo clippy --manifest-path rust/Cargo.toml --all-targets -- -D warnings
cargo build --manifest-path rust/Cargo.toml --release
.\rust\target\release\steadysync-cli.exe --self-test
```

The self-test copies, changes and interrupts files of its own, and briefly shows an icon next to the clock. It never uses your settings, backup or network. Set `STEADYSYNC_TEST_ROOT` to a local folder below one named `CrossDevice` to choose where, and `STEADYSYNC_KEEP_TEST_DATA=1` to keep the files.

There are two programs with the same engine:

- `steadysync-background.exe` has no console. It is installed as `SteadySync.exe`.
- `steadysync-cli.exe` is for the console. `--help` lists its commands, such as `--status`, `--check-config` and `--network-probe`.

Only one can back up at a time, and reading a drive needs administrator rights.

## Settings

The settings window changes the most important ones and keeps everything else in `config.toml`. The previous file is kept as `config.toml.bak`. If SteadySync can't start with new settings, it goes back to the previous ones and says why.

| Setting | Default | Meaning |
|---|---|---|
| `copy_workers` | 8 | Files copied at the same time, 1 to 8 |
| `max_large_copy_workers` | 2 | How many of those can be large files |
| `small_file_megabytes` | 1 | Files above this are large |
| `max_files_per_second` | 250 | Limit for all copying together |
| `adaptive_bandwidth` | true | Adapt the speed to the network |
| `adaptive_start_megabytes_per_second` | 0.5 | Speed at the start |
| `adaptive_min_megabytes_per_second` | 0.125 | Lowest speed on a busy network |
| `adaptive_latency_milliseconds` | 10 | Extra delay that means the network is busy |
| `max_megabytes_per_second` | 10 | Fixed limit when `adaptive_bandwidth` is off |
| `flush_small_files` | true | Off is faster, but a power cut can damage files that were just copied |
| `state_file` | `C:\ProgramData\SteadySync\state-final.db` | The progress |
| `log_file` | `%APPDATA%\SteadySync\sync.log` | The log, at most 10 MB per file |

Each drive has a `[[mappings]]` entry with `local` and `remote`. There, `journal_megabytes` is the smallest size of the list that Windows keeps of changes: 32 to 4096, or 0 to leave it alone. Folder names to skip are in `directories` below `[ignore]`. [`config.example.toml`](../config.example.toml) is an example, and [`config.rs`](src/config.rs) has the settings that are rarely needed.

## How it works

- **Finding files:** the first scan reads the list of files that NTFS keeps (the MFT). After that, SteadySync follows the USN change journal. If Windows has overwritten changes before they were read, the drive is scanned again.
- **Moved folders:** Windows reports these as one change, without the files in them. The contents are queued one folder at a time.
- **Order:** new changes go first, then moved folders, then the full scan, which always gets a share. A large file lets others go first after every 32 MB.
- **Copying:** a file is written under a temporary name and only replaces the old copy once it is complete. If the file changes in the meantime, the old copy stays and it is tried again later.
- **Restarting:** progress is stored after the data is on the NAS, so an interrupted large file continues from there.
- **Memory:** the list of files is in SQLite and not in memory.
- **Refused files:** Windows refuses a file while it is being deleted or replaced. It is tried again for a few minutes, and then once a day and at every start. Only in between does it count as failed.
- **Never copied:** links, permissions, alternate data streams, `$RECYCLE.BIN`, `$Extend`, where Windows keeps its own data, and `NearDiskCache`, where NearDisk keeps copies of files that are on the NAS already.

## Network speed

SteadySync sends the NAS one small ping per second, and looks at how much longer the answers take than on a quiet network:

- It starts at 0.5 MB/s and speeds up a little every 10 seconds, as long as the delay stays normal and the copying uses the speed it has.
- Two slow answers in a row lower the speed by 25%, and one very slow answer halves it. After that it waits a minute.
- Without answers, it stays at 0.5 MB/s or less.
- It remembers for up to a week how fast each network was, to get back to speed sooner.

A ping can behave differently from a copy, so this is a careful guess and not a guarantee.

## What is tested

GitHub runs the unit tests and the self-test for every push. `installer/test.ps1` then installs SteadySync on a clean Windows Server 2025, backs up a small NTFS drive to a network folder, changes, renames, moves and deletes files, updates, and uninstalls.

Not tested: Windows 10, a real sign-in, a power cut, and losing the network in the middle of a copy.

## Source

| File | What it does |
|---|---|
| `engine.rs` | Finds changes and hands out the work |
| `copy.rs` | Copies files |
| `store.rs`, `sql/` | Keeps the queue and the progress |
| `native.rs` | Everything NTFS and Windows |
| `bandwidth.rs`, `network.rs`, `rate.rs` | Speed limits and measurements |
| `tray.rs`, `settings.rs`, `form.rs` | The panel and the settings window |
| `neardisk.rs` | Shares the icon with NearDisk |
| `selftest.rs` | The self-test |
