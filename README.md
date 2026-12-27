# SteadySync 2.5.0

SteadySync is a Windows-only, restart-safe, eventually consistent backup engine for copying entire NTFS volumes to a NAS.

The aim is to preserve most recoverable files from a live C: or D: drive while
keeping background CPU, memory, disk and NAS traffic modest. Some lag, missed
locked files and loss of the newest changes are acceptable. This is why discovery
is incremental, work is rate-limited, and busy files can settle before another
attempt. It does not require the entire drive to be consistent at one instant.

The baseline inventory is read incrementally from the NTFS Master File Table. Its cursor, the USN change-journal position, pending jobs, retries, and partial-copy offsets are committed to a small SQLite database. A baseline can therefore span any number of boots without starting over.

## Rust build

The native Rust implementation is in [`rust/`](rust/README.md). Build and stage
it with `./rust/build.ps1 -Test -InteractiveTests`; its measured validation notes
are in [`rust/VALIDATION.md`](rust/VALIDATION.md). The C# implementation below is
retained as the reference. Neither build command changes the installed startup task.

```powershell
.\rust\build.ps1 -Test -InteractiveTests
.\artifacts\releases\2.5.0-rust\steadysync-rust.exe --config .\config.toml --check-config
```

`SteadySync.exe` in the same folder is the same engine without a console window, for
starting at sign-in. Click the gear in its tray panel to change the speed, drives,
ignored folders and file locations; saving applies them right away.

See the Rust README for elevated live-run and background commands. The staged
Rust executable is `artifacts/releases/2.5.0-rust/steadysync-rust.exe`. The measured
small-file changes and their trade-offs are in
[`rust/SMALL-FILE-REPORT.md`](rust/SMALL-FILE-REPORT.md).

The Rust tray shows current, one-minute and one-hour MiB/s, plus files/s,
files/min and files/hour, using the history available since startup. Continuous
SMB backups adapt conservatively to measured network delay without a fixed
bandwidth ceiling, and remember recent behavior per network across restarts.
Drive cards group the destination, scan state, queue, copied totals and errors.
See the Rust README for defaults, fallback behavior and limitations.

On this PC, the Rust build replaced the installed C# executable on 16 October
2026. The existing elevated logon task now launches it in the background with
the preserved configuration and state. See the validation report for deployment
evidence and the rollback snapshot location; a Windows reboot was not performed.

## C# reference build

```powershell
dotnet restore .\src\SteadySync\SteadySync.csproj
dotnet publish .\src\SteadySync\SteadySync.csproj -c Release -r win-x64 --self-contained true -o .\artifacts\release
```

The C# reference supports Native AOT. On Windows it requires the Visual Studio C++ build
tools and Windows SDK at build time. The measured recommendation for the current
rate limits is Native AOT with the Windows thread pool:

```powershell
dotnet publish .\src\SteadySync\SteadySync.csproj -c Release -r win-x64 -p:PublishAot=true -o .\artifacts\release-aot
```

Distribute `SteadySync.exe` and `e_sqlite3.dll` together in an AOT deployment. Its
PDB is optional diagnostic data. The JIT build remains available for comparison.

## C# reference run

For a fresh checkout, copy `config.example.toml` to `config.toml` and edit the
destination share before running. Your local `config.toml` is ignored by Git.

Stop the old SteadySync process first. Then open an elevated PowerShell in this
repository and verify that the NTFS APIs are available:

```powershell
.\artifacts\release\SteadySync.exe --probe C:\
```

Start the continuous sync with the existing configuration:

```powershell
.\artifacts\release\SteadySync.exe --config .\config.toml
```

For background operation, launch with `--background` or the existing startup
task's `--minimized` alias. Both detach SteadySync's console while retaining the
tray icon and file log. The existing terminal stays available. When launching
manually from PowerShell, use a hidden, separate process:

```powershell
Start-Process -FilePath 'D:\SteadySync\artifacts\release\SteadySync.exe' -ArgumentList '--config "D:\SteadySync\config.toml" --background' -WindowStyle Hidden
```

Without either flag, foreground operation and the console commands below keep
their existing behavior. Do not add a background flag to a diagnostic command
whose console output you want to read.

Useful commands:

```powershell
.\artifacts\release\SteadySync.exe --config .\config.toml --status
.\artifacts\release\SteadySync.exe --config .\config.toml --check-config
.\artifacts\release\SteadySync.exe --config .\config.toml --once
.\artifacts\release\SteadySync.exe --self-test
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
sqlite_cache_megabytes = 2
claim_batch_size = 16
changed_copy_cooldown_seconds = 30
max_changed_copy_cooldown_seconds = 300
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
on a timer independently of completed file count. Queue counters update in the
same SQLite transactions as job changes and are reconciled once at startup.
Status and admission checks read these per-volume counters. The tray consumes
the engine's immutable status snapshot instead of opening its own database.

Each volume reserves one of every eight claims for ready baseline/repair work
while it competes with journal changes. The baseline allowance counts only
baseline jobs, so a journal backlog cannot prevent further inventory discovery.
Discovery pauses at its configured allowance and resumes below 75% of it. The
share is a job-dispatch quota, not a byte or time quota.

Journal records are coalesced in a reusable window of at most 4,096 identities;
reasons are combined and the newest USN is retained. Unknown reasons and security
changes remain eligible: a permission change can make a previously unreadable
file recoverable. Changes solely to alternate streams are ignored because that
data is outside the documented backup format. Exact local state/log identities
can be excluded before queuing; any rename or journal gap invalidates that cache.

Two persistent copy workers share a bounded dispatcher and one reusable wake
timer. Fast jobs permit claims of up to 16; slower jobs reduce lookahead to eight
or the worker count. Unstarted reservations older than two seconds are released
before another dispatch, preserving a waiting baseline's turn. `claim_batch_size`
caps lookahead at 16 and must be at least `copy_workers`. Only the configured one
or two copies run at a time. Completion statistics are aggregated per volume.

The writer cache remains 2 MiB after testing 2/4/8 MiB. Increasing
`sqlite_cache_megabytes` is optional; it accepts 1–64. The old broad queue index
is removed during migration; its pages can be reused without a full vacuum.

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

Repeated invalidations during copying also receive a persistent cooldown. With
the defaults, waits progress from the normal quiet interval to 30, 60, 120, 240,
then at most 300 seconds. New journal versions and restarts preserve that deadline;
a successfully copied version clears its failure history. Set
`changed_copy_cooldown_seconds` to 0 to disable new escalations. The previous
complete destination stays in place throughout these retries.

`--self-test` uses a unique local temporary directory, without loading production
mappings or writing to a NAS. It exercises schema upgrades, queue selection with
future retries, version handoff, global limits, one/two-worker local trials,
checkpoint recovery with a damaged tail, and changing sources. Its timing output
is a local functional comparison, not a measurement of SMB throughput.

Additional tests cover counter reconciliation and rollback, baseline progress
under journal pressure, reservation expiration and restart, permission-based
recovery, conservative reason filtering, and cooldown persistence. Reproducible
benchmarks and the keep/reject report are in `benchmarks/`; retained local results
are in `benchmarks/results/`. See `benchmarks/README.md` for reproduction commands.

## Repository layout

- `rust/`: native Rust implementation, dependency lock file, build and validation tooling.
- `src/SteadySync/`: C# reference source and dependency lock file.
- `assets/`: editable tray icon.
- `benchmarks/`: benchmark tooling, original baseline source, and `REPORT.md`.
- `artifacts/`: ignored local releases, deployment backups, and legacy state.

The Rust package is in `artifacts/releases/2.5.0-rust/`. The retained C# 2.2.0 builds are in `artifacts/releases/2.2.0-aot/` and
`artifacts/releases/2.2.0-jit/`. The previous 2.1.1 release is in
`artifacts/releases/2.1.1/`. Local logs and 1.x checkpoints are archived under
`artifacts/legacy/runtime/`; the installed runtime keeps its separate state.
Build output, local configuration, logs, state databases and benchmark data are
ignored. Source files, dependency lock files, the example configuration and the
benchmark report remain trackable.

Destination deletion is intentionally disabled. Locked files are counted and skipped; a later USN change can enqueue a newer version.

This is a file-level backup, not a bootable disk image. It copies normal files,
directories, timestamps, and portable attributes. Reparse points are skipped to
avoid loops; NTFS ACLs, alternate data streams, and exact hard-link topology are
not recreated on the NAS.
