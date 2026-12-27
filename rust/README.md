# SteadySync Rust

Native Windows implementation of the SteadySync 2.2 engine, focused on bounded
memory use. The original C# implementation remains in `../src/SteadySync/` as
the reference. This port does not install itself or change the startup task.

## Build and validate

Requires Windows x64, Rust 1.85 or later with the MSVC toolchain, and Visual
Studio's Desktop development with C++ tools / Windows SDK. SQLite is compiled
into the executable; no .NET installation or separate SQLite DLL is needed.
Dependency versions are recorded in `Cargo.lock`.
The Microsoft C runtime is built in too (`.cargo/config.toml`), so the program needs
no other files.

From the repository root:

```powershell
.\rust\build.ps1 -Test -InteractiveTests
```

The current package is staged in `artifacts/releases/<version>-rust/`. Unit tests can run
without administrator rights. The interactive tests briefly create a native
tray icon and require Explorer in the current desktop session.

Equivalent Cargo commands:

```powershell
cargo fmt --manifest-path rust/Cargo.toml --check
cargo clippy --manifest-path rust/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path rust/Cargo.toml -- --test-threads=1
cargo build --manifest-path rust/Cargo.toml --release --locked
.\rust\target\release\steadysync-rust.exe --self-test
```

`--self-test` covers schema upgrades, preserved checkpoints, queue counters and
rollback, fair baseline dispatch, journal filtering/coalescing, source-version
handoff, persistent cooldowns, one/two workers, changing/locked/missing sources,
destination failures, cancellation, Unicode/long paths, and the native tray.
It never loads production configuration, writes to production state, or uses a
NAS destination. Unique local fixtures are removed after success. Set
`STEADYSYNC_KEEP_TEST_DATA=1` to keep them for inspection. The optional
`STEADYSYNC_TEST_ROOT` must be on a local drive beneath a `CrossDevice` directory;
otherwise tests default to `%TEMP%/SteadySync/CrossDevice`.

## Run

Use `config.example.toml` as a template or pass the existing TOML configuration.
The same settings and per-volume SQLite state layout are supported. Opening an
older 2.x state database upgrades missing columns transactionally and recovers
unfinished claims; it does not reset a valid baseline or durable file prefix.

Check configuration without opening a database or destination:

```powershell
.\rust\target\release\steadysync-rust.exe --config .\config.toml --check-config
```

Before switching engines, stop the installed C# instance and retain a consistent
backup of its SQLite database (including WAL state, or use SQLite's backup API).
The Rust engine refuses a write run while `SteadySync.exe` is running and also
holds an instance mutex. Do not start either engine while the other is syncing.
Existing destination files are preserved until a checked replacement is ready.

In an elevated PowerShell, probe NTFS access and start:

```powershell
.\rust\target\release\steadysync-rust.exe --probe C:\
.\rust\target\release\steadysync-rust.exe --config .\config.toml
```

For background operation, start `SteadySync.exe` from the staged package (built as
`steadysync-background.exe`). It never has a console window and shows a message if
it cannot start. Use it for the logon task. Without a `config.toml` it opens the
settings window first and saves to `%APPDATA%\SteadySync\config.toml`.
In the console program, `--background` (or `--minimized`) only detaches the console,
so a window can flash. Foreground Ctrl+C requests a durable shutdown.
`--once` performs one discovery cycle and at most one copy per configured volume.
`--status` and `--find-job <pattern>` return read-only JSON diagnostics.
`--open-id-probe <local-file>` checks Windows file-ID resolution without scanning
a volume. Building does not install or update anything. `installer/build.ps1` makes a
setup program that does.

## Settings

Click the gear in the tray panel, or run `steadysync-rust.exe --settings`. The
window edits copy workers, speed limits, drives, ignored folder names, and the log
and state files. Other keys and comments in `config.toml` are kept, and the previous
file stays next to it as `config.toml.bak`. Saving restarts the engine inside the
running process. If it cannot start with the new settings, it goes back to the
previous file and says why.

The folder `NearDiskCache` is always skipped, without being in the list. NearDisk keeps
its index there, and copies of files that are on the NAS already. `$RECYCLE.BIN` is
skipped too: what is in it is still in the backup under its old name.

## Together with NearDisk

While NearDisk 0.6.0 or later runs, its icon is the only one: its panel shows a card
with SteadySync's state, and a click on that opens the panel described here. Without
NearDisk, or once it stops, SteadySync's own icon is back within a few seconds. Both
stay separate programs, so a problem in one does not stop the other.

Defaults are 8 copy workers, 250 files/s, 10 MiB/s (only used when
`adaptive_bandwidth` is off), `%APPDATA%\SteadySync\sync.log` and
`C:\ProgramData\SteadySync\state-final.db`. Before 2.4.0 the defaults were 2 workers
and `state.db`; a configuration that relied on those starts a new full scan.

## Behavior and resource bounds

- Incremental MFT baseline and USN journal discovery, including 64/128-bit file
  identities and persistent repair after a journal gap. Malformed or unknown
  record formats stop that batch without acknowledging its cursor.
- Windows reports a moved or renamed folder as one change, without the files in it. Its
  contents are queued one folder at a time, after new changes and before the full scan.
  Files that are already at the new place are not copied again. Versions before 2.5.2
  missed these files, so the first start after updating scans every drive once more.
- At startup the change journal of the Windows drive is enlarged to at least 512 MiB.
  Windows' usual 32 MiB can be overwritten before it is read, which forces a repair
  scan of the whole drive. Existing records are kept, a journal is never made smaller,
  and a failure is only logged. Other drives are left alone unless their
  `[[mappings]]` entry sets `journal_megabytes` (32 to 4096, or 0 for never).
- Eight persistent copy workers by default, configurable from one to eight, each
  with one reusable 512 KiB buffer. Files larger than 1 MiB use at most two bulk
  permits by default, and yield after a durable 32 MiB turn. Indexed ordinary/bulk
  lanes let small jobs pass yielded files; waiting bulk jobs retain a dispatch share.
  Each volume reuses a 256 KiB discovery buffer. Discovery continues during slow
  copies. A bounded dispatcher claims up to 16 jobs and expires unused claims
  after two seconds. Baseline work receives one of every eight claims when ready.
- One SQLite connection behind a short-held mutex, FULL WAL durability, a default
  2 MiB cache allowance, transactional queue counters, bounded completion batches,
  conservative journal coalescing, debounce and escalating changed-copy cooldowns.
- Durable prefixes are recorded only after flushing file data. A restart discards
  any uncheckpointed tail. Source changes leave the previous complete backup in
  place. Files and directory metadata use native Windows APIs.
- A bounded destination-directory cache, per-destination serialization, and
  shared byte/file rate limits across workers. State/log identities and configured
  ignored directory names are excluded. Logs rotate at 10 MiB.
- New temporary files avoid redundant initialization. Supported DOS attributes
  and last-write time are combined through the open handle; unsupported servers
  fall back to the previous metadata path. Read-only is applied after publication.
- The native Win32 tray provides a dark DPI-aware read-only status panel, with no
  webview or managed host. Its rounded white icon uses the original 4x4 coverage
  antialiasing, generated once at startup. The panel shows current MiB/s and
  files/s, rolling one-minute MiB/s and files/min, and rolling one-hour MiB/s and
  files/hour. Startup averages use the available history, shown in the panel;
  idle time is included. Fixed history storage is about 113 KiB. Byte counters
  count successful payload writes, including retries, without waiting for a
  checkpoint; file counters count successfully published copies. These are
  application rates, excluding SMB/VPN overhead, rather than NIC wire readings.
  Reparse points are skipped and
  destination deletion remains disabled. ACLs, alternate streams, exact hard-link topology, and a
  bootable disk image are outside the backup format.

Changing a destination drops partial copies made at the old one and starts a full
scan that skips files the new destination already has. Nothing is deleted at the old
destination. Overlapping source and destination trees are rejected.

## Conservative adaptive bandwidth

Continuous SMB runs enable uncapped delay-aware application pacing by default. It borrows
the feedback principle of OneDrive's automatic bandwidth management. Windows owns
the SMB sockets; this is not native TCP LEDBAT or an exact percentage-of-capacity
measurement. There is no unrestricted upload or separate speed test.

```toml
# Optional [settings] keys. Adaptive mode has no fixed byte ceiling.
adaptive_bandwidth = true
adaptive_start_megabytes_per_second = 0.5
adaptive_min_megabytes_per_second = 0.125
adaptive_latency_milliseconds = 10.0
# Only used in fixed mode (adaptive_bandwidth = false) and local benchmarks:
# max_megabytes_per_second = 10.0
```

At the defaults, the controller starts at 0.5 MiB/s, measures configured NAS IPv4
addresses with one small ICMP request per second per address, and waits at least
30 healthy seconds before increasing. Ordinary increases are at most once per
10 seconds, by 7.5% or 0.125 MiB/s, whichever is larger, capped at 0.5 MiB/s per
step. Growth also requires actual copies to use at least 70% of the existing allowance.
With continuous healthy demand, a deterministic cold-start simulation reaches
10 MiB/s in about 6 minutes 20 seconds and 20 MiB/s in about 9 minutes 40 seconds
on a new network. These timings assume no congestion or copy bottleneck; growth
continues beyond those rates while conditions permit it. Congestion thresholds
and recovery holds are unchanged from 2.3.1.

Two consecutive samples with at least 10 ms extra round-trip delay reduce the
rate by 25%. A single sample with at least 40 ms extra delay halves it. Recovery
waits at least 60 seconds. Unanswered/unsupported probes clamp the rate to at most
0.5 MiB/s; a separate five-second watchdog does the same if monitoring stalls.
The 0.125 MiB/s floor retains some progress. After 30 seconds without data writes,
the next transfer starts cautiously again. Routes and cached gateway identity
are rechecked every 15 seconds, with a cautious reset on path changes or resume.

All workers share paced write credit, bounded to about 50 ms of the active limit
(minimum 16 KiB, maximum 512 KiB), rather than accumulating a second of traffic.
Changing the pacing rate rechecks the write size, so a decrease cannot strand a
larger waiting write. The monitor has one bounded thread and reuses the engine's
SQLite connection through short, opportunistic locks. It never holds a database
lock over DNS or latency probes. Pacing, state and sampled delay are logged once
per minute. The legacy `max_megabytes_per_second` setting is ignored by adaptive
mode, including when an existing configuration still contains `10.0`.

A `network_history` table retains at most 32 observations keyed by a SHA-256
digest of adapter GUID, gateway identity and resolved NAS addresses. Adapter
indices are not treated as persistent identity. Missing reliable identity
disables persistence, while adaptive feedback continues normally. No network
names, credentials or separate file inventory are stored in this table.

Observations record baseline delay, recent comfortable payload rate, confidence
and timestamp. Startup still begins at 0.5 MiB/s and remeasures delay. After ten
valid samples and 30 healthy seconds, fresh matching history can accelerate
paced recovery toward half the prior comfortable rate (one day old or less),
or a quarter (one to three days old). Recovery steps remain at most 0.5 MiB/s,
at most once per five seconds. Beyond that hint, ordinary adaptive growth
continues without a fixed ceiling. This is a hint, not a capacity estimate.
Stale/future/invalid observations, changed base delay and low confidence disable
accelerated recovery. History expires after seven days. Congestion or missing
probes cancels acceleration and invalidates trust; healthy observations are
checkpointed about once per minute, with additional writes on path/confidence
changes. Quiet or partially warmed samples do not overwrite useful history.

ICMP can be filtered, deprioritized or differ from the SMB path. IPv6 or more
than four resolved NAS addresses use the cautious fallback in this first
version. The lowest observed delay is retained until a path reset/restart, so a
lasting increase in base path latency can keep transfers slow. This is a
conservative best-effort background policy, not a guarantee against interference.
Local destinations, `--once`, and isolated benchmarks use fixed paced limits.
Setting `adaptive_bandwidth = false` selects fixed pacing for continuous runs.

`--config <path> --network-probe` prints read-only DNS, route and latency
diagnostics without opening NAS files or the production database. The tray
shows the current pacing rate and whether it is learning, adapting, yielding or
using fallback. Each mapping has a compact card with a friendly scan-status
badge, destination path, queue/retry counts, copied totals, failed and locked
counts. Numbers use grouping; long destination paths keep path ellipsis.

References: [OneDrive automatic management](https://learn.microsoft.com/en-us/sharepoint/use-group-policy#enable-automatic-upload-bandwidth-management-for-onedrive),
[Windows LEDBAT/socket integration](https://techcommunity.microsoft.com/blog/networkingblog/ledbat-background-data-transfer-for-windows/3639278).

## Local memory and throughput benchmark

```powershell
$env:STEADYSYNC_TEST_ROOT = "$PWD\artifacts\CrossDevice\rust-tests"
.\rust\target\release\steadysync-rust.exe --benchmark
.\rust\target\release\steadysync-rust.exe --benchmark --tray
```

The default workload copies and SHA-256 verifies 8,192 files of 16 KiB at
10 MiB/s and 250 files/s with two workers. Files use the C# benchmark's seeded
Random(42) payload and 32-directory layout. Generation and verification occur
outside the timed copy interval. JSON includes active total/private working set,
private commit, CPU, throughput and claim counts. Private working set corresponds
to Task Manager's usual Memory column. `--tray` includes the native status UI.

This is a local workload, not a full-drive/NAS acceptance test.

For the matched C# AOT comparison, build the reference harness and run:

```powershell
dotnet publish benchmarks/SteadySync.Benchmarks.csproj -c Release -p:BaseIntermediateOutputPath=obj/rust-comparison/ -p:OutputPath=bin/rust-comparison/ -p:PublishAot=true -p:UseWindowsThreadPool=true -o artifacts/reference-bench-aot
.\rust\compare.ps1 -Repeats 3 -PauseInstalledTask -WithTray
```

`-PauseInstalledTask` temporarily stops the installed SteadySync task and restores
it in `finally`. Omit the switch to leave it running, accepting the extra
measurement noise. Results and source/binary hashes are retained in the ignored
`benchmarks/results/rust-port-<timestamp>/` folder. The C# harness also records
private working set so both languages use the same Task Manager memory metric.

## Small-file settings and NAS comparison

```toml
# Optional [settings] keys. The installed worker count is chosen from NAS measurements.
copy_workers = 2
max_large_copy_workers = 2
small_file_megabytes = 1
copy_turn_megabytes = 32
file_metadata_fast_path = true
flush_small_files = true
```

`copy_turn_megabytes = 0` disables turns. Scheduling deferrals do not increment
failure attempts. A newer journal version invalidates a saved prefix and retires
the explicitly owned previous temporary file when processing resumes.

`flush_small_files = false` is an experimental durability trade-off: recently
completed small files may still be buffered and can be lost or damaged on a
power failure. There is no promised loss window. Large-file checkpoints still
flush explicitly. Strict flushing remains the default and recommended setting.

`--speed-benchmark` runs separate, bounded fixtures without loading production
configuration or state. `--benchmark-destination` must name a dedicated UNC
subfolder; it creates a unique child with an ownership marker and cleans up only
that child. Every successful run SHA-256 verifies its copies. See
[SMALL-FILE-REPORT.md](SMALL-FILE-REPORT.md) for measured NAS results, controls,
limitations and reproduction commands.

## What is tested

GitHub runs the unit tests and `--self-test` for every push. `installer/test.ps1` then
installs SteadySync on a clean Windows Server 2025, backs up a small NTFS drive to a
network folder, changes, renames, moves and deletes files, updates, and uninstalls.

Not tested: Windows 10, a real sign-in, a power cut, and losing the network in the middle of a copy.

## Source map

`config.rs` parses configuration; `native.rs` contains the Win32/NTFS boundary;
`store.rs` and `sql/` implement compatible durable state; `copy.rs` handles file
versions/checkpoints/rate limits; `engine.rs` coordinates discovery and workers;
`tray.rs` provides native UI; `rate.rs` owns live counters and bounded history;
`bandwidth.rs` and `network.rs` implement adaptive pacing and read-only probes.
`selftest.rs` and `benchmark.rs` use isolated local
fixtures. Application inventory stays in SQLite instead of being loaded into RAM.
