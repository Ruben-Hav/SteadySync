# SteadySync 2.1.1

SteadySync is a Windows-only, restart-safe, eventually consistent backup engine for copying entire NTFS volumes to a NAS.

The aim is to preserve most recoverable files from a live C: or D: drive while
keeping background CPU, memory, disk and NAS traffic modest. Some lag, missed
locked files and loss of the newest changes are acceptable. This is why discovery
is incremental, work is rate-limited, and busy files can settle before another
attempt. It does not require the entire drive to be consistent at one instant.

The baseline inventory is read incrementally from the NTFS Master File Table. Its cursor, the USN change-journal position, pending jobs, retries, and partial-copy offsets are committed to a small SQLite database. A baseline can therefore span any number of boots without starting over.

## Build

```powershell
dotnet restore .\src\SteadySync\SteadySync.csproj
dotnet publish .\src\SteadySync\SteadySync.csproj -c Release -r win-x64 --self-contained true -o .\release
```

## Run

Stop the old SteadySync process first. Then open an elevated PowerShell in this
repository and verify that the NTFS APIs are available:

```powershell
.\release\SteadySync.exe --probe C:\
```

Start the continuous sync with the existing configuration:

```powershell
.\release\SteadySync.exe --config .\config.toml
```

For background operation, launch with `--background` or the existing startup
task's `--minimized` alias. Both detach SteadySync's console while retaining the
tray icon and file log. The existing terminal stays available. When launching
manually from PowerShell, use a hidden, separate process:

```powershell
Start-Process -FilePath 'D:\SteadySync\release\SteadySync.exe' -ArgumentList '--config "D:\SteadySync\config.toml" --background' -WindowStyle Hidden
```

Without either flag, foreground operation and the console commands below keep
their existing behavior. Do not add a background flag to a diagnostic command
whose console output you want to read.

Useful commands:

```powershell
.\release\SteadySync.exe --config .\config.toml --status
.\release\SteadySync.exe --config .\config.toml --check-config
.\release\SteadySync.exe --config .\config.toml --once
.\release\SteadySync.exe --self-test
```

The new durable state defaults to `C:\ProgramData\SteadySync\state.db`. The old
`checkpoint.txt` and `state.json` are left untouched; moving from 1.x starts a
fresh resumable MFT baseline. Existing 2.0 SQLite state upgrades in place without
resetting the baseline or valid copy checkpoints. Do not run the old and new
engines at the same time against the same destinations.

Continuous mode adds a lightweight native Windows notification-area icon. Hover
over it to see whether SteadySync is running, recent throughput, total data copied,
and the queued work for each configured volume. Click it for a larger read-only
dark, DPI-aware status panel with the same live details. The panel uses rounded
corners where Windows supports them and intentionally has no pause controls.
The tray glyph is a thin monochrome white drive with a downward backup arrow,
matching the visual weight of standard Windows notification-area icons. Its
editable vector source is `assets/steadysync-tray-icon.svg`.

The existing TOML keys remain supported. Optional settings are:

```toml
[settings]
state_file = "C:\\ProgramData\\SteadySync\\state.db"
max_pending_baseline_jobs = 25000
copy_checkpoint_megabytes = 32
idle_poll_seconds = 5
copy_workers = 2
journal_poll_milliseconds = 1000
state_batch_size = 16
state_flush_milliseconds = 250
directory_cache_entries = 1024
change_debounce_seconds = 5
max_change_debounce_seconds = 30
```

These values are the defaults, so existing configuration files need no changes.
`copy_workers` accepts 1 or 2. Both workers share the configured byte and file
rate limits; two workers allow metadata and SMB waits to overlap. Set it to 1
for a quieter NAS. Each active copy rents one 512 KiB buffer. The directory cache
has a fixed entry limit; setting it to 0 disables it.

Ready jobs use an ordered partial index. Future retries live in a separate
indexed queue and are promoted when due, so a backlog of unavailable files does
not require scanning and sorting every time a small file completes. The single
coordinator reuses one 256 KiB MFT/journal buffer per volume and polls the journal
on a timer independently of completed file count. Baseline queue checks run at
most four times per second.

Claims remain durable before copying. Resolved metadata is kept only for active
copies and saved together with the first durable checkpoint or a retry.
Completions are committed together at `state_batch_size`, or after approximately
`state_flush_milliseconds`, and flushed on a graceful shutdown. SQLite retains
FULL WAL durability. A crash before a completion batch commits may cause files
to be checked again; discovery cursors and claimed work are still recoverable.

Destination writes use asynchronous, sequential, buffered handles. SteadySync
explicitly flushes each `copy_checkpoint_megabytes` prefix to disk before recording
its offset, and flushes at the end before replacing the destination. On restart
it truncates any uncheckpointed temporary tail and resumes only the recorded
prefix. The previous complete destination stays in place until the new file
passes its source-version checks. A flush depends on the NAS honoring SMB flush
requests and on its storage hardware; this is not a power-loss guarantee for the
NAS itself. Changing this interval trades flush overhead against recopied work
after interruption.

Changed queued files wait for `change_debounce_seconds` of quiet, capped at
`max_change_debounce_seconds` per waiting period. New baseline discoveries start
immediately. A file that changes during a copy is queued again; a journal update
received during an active copy is retained for its next attempt. The maximum
delay limits postponement of an attempt, not the time until a continually changing
file can be backed up. Set the quiet interval to 0 to disable debounce.

`--self-test` uses a unique local temporary directory, without loading production
mappings or writing to a NAS. It exercises schema upgrades, queue selection with
future retries, version handoff, global limits, one/two-worker local trials,
checkpoint recovery with a damaged tail, and changing sources. Its timing output
is a local functional comparison, not a measurement of SMB throughput.

Destination deletion is intentionally disabled. Locked files are counted and skipped; a later USN change can enqueue a newer version.

This is a file-level backup, not a bootable disk image. It copies normal files,
directories, timestamps, and portable attributes. Reparse points are skipped to
avoid loops; NTFS ACLs, alternate data streams, and exact hard-link topology are
not recreated on the NAS.
