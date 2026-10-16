# Rust port validation — 16 October 2026

The Rust implementation is staged in `../artifacts/releases/2.2.0-rust/`. In the local tray-enabled comparison it used **5.2 MiB of private working-set RAM versus 27.9 MiB for C# AOT**, a 81.4% reduction. Median copy times were 35.61 and 36.65 seconds respectively. These are local workload results. The matching Rust build was installed and verified against the production C: and D: mappings at 2026-10-16T18:25:56.1297378Z; extended whole-drive acceptance remains incomplete.

## Matched local comparison

3 complete pairs, both with the native tray active. Each copied and SHA-256 verified 8,192 files of 16 KiB, using the same Random(42) payload, 32-directory layout, two workers, 10 MiB/s and 250 files/s limits, FULL SQLite WAL durability, and 32 MiB copy checkpoints. Dataset hashes match. Later repeat order alternates Rust/C# and C#/Rust.

| Metric, median | C# 2.2 AOT / Windows pool | Rust 2.2 |
|---|---:|---:|
| Task Manager-style private working set | 27.86 MiB | 5.19 MiB |
| Total working set | 45.29 MiB | 16.06 MiB |
| Private committed memory | 31.79 MiB | 6.70 MiB |
| Copy elapsed time | 36.65 s | 35.61 s |
| Files per second | 223.5 | 230.0 |
| Steady CPU time per copied file | 1.349 ms | 1.227 ms |

Elapsed ranges: C# 32.51–41.91 s; Rust 32.23–57.76 s. The slow Rust run is retained: median throughput is similar, but these samples do not establish equivalent tail latency. The CPU measure excludes the first five seconds. This is a comparison of the complete implementations and their bindings/library versions, not an isolation of language/compiler cost.

Private working set is the closest match to Task Manager’s usual Memory column. Total working set also includes shareable pages; private commit is a different measure. Do not add these figures. Windows file-cache use is outside the process figure. Real journal/MFT discovery buffers, path distributions, backlog composition and SMB behavior can change production memory use.

The running installation was paused only for timed suites and restored in each wrapper’s `finally` block. All generated files, test databases and destinations were local beneath `artifacts/CrossDevice/`; no production mappings or state were loaded by benchmark processes.

All 3 final pairs have source/binary hash manifests matching the current executable. Earlier revisions are excluded from this table and retained on disk. Their slowest completed Rust GUI run was 54.75 seconds; this outlier remains relevant to latency expectations. One earlier wrapper failed after both processes finished because C# logged a startup message before its JSON. Raw output is preserved, and the wrapper now extracts JSON correctly.

Raw result folders (ignored by Git):

- `../benchmarks/results/rust-port-20261016-200649/`

## Functional checks

- Rustfmt check, Clippy with warnings denied, optimized MSVC build, and all 13 local scenarios passed on Rust 1.91.0.
- Tests cover 2.0 schema upgrade, valid checkpoint retention, unfinished claim recovery, transactional counters/rollback, one-in-eight baseline dispatch, coalescing/filtering, newer-version handoff, cooldown persistence, one/two workers, damaged tails, changing and locked files, missing destinations, cancellation/resume, ignored paths, Unicode/long paths, and native tray initialization/shutdown.
- A real Windows file-ID copy and synchronous file-USN query passed. A local directory junction was opened by identity without following it and excluded from copying. The target remained unchanged.
- The status panel was rendered through its actual Win32/GDI drawing code to a local bitmap and visually checked. It retains a dark, read-only native panel and the monochrome tray glyph.
- C# AOT and Rust both read the same Rust-upgraded local database and reported its retained retry. Production state/configuration and the installed executable are kept separate from these fixtures.

## Remaining acceptance scope

The elevated startup task opened both production NTFS volumes, continued the existing SQLite state without resetting baseline cursors, advanced both USN positions, and completed additional copies to both NAS mappings. An extended whole-drive scan, forced SMB interruption/reconnect, and NAS power-loss behavior remain untested. The earlier unelevated volume-probe denial was a token limitation; production startup uses the existing highest-privilege user task.

The installed executable hash matches the staged Rust build. The enabled elevated logon task launches it with the existing configuration and `--minimized`; its three-day execution limit was removed. Configuration hashes matched before/after deployment. The previous C# executable, exported startup task, and a consistent SQLite backup (`quick_check=ok`, 346,999 jobs) are retained under `../artifacts/CrossDevice/deployment-backups/20261016-202242-rust/`. A startup-entry audit found no other SteadySync entry. At the recorded verification, private working set was 5.82 MiB, total working set 16.16 MiB, and private commit 6.39 MiB. This is a short live snapshot, not a long-run memory guarantee. An actual Windows reboot was not performed. Evidence is in `../artifacts/rust-deployment-current.json`.

The MSVC executable imports `VCRUNTIME140.dll`, so a target PC needs the Microsoft Visual C++ x64 runtime. SQLite is bundled into the executable, and no .NET host or separate SQLite DLL is required.

## Build identification and reproduction

- Rust executable: 3.06 MiB.
- Rust executable SHA-256: `711709A1D6222F365C99A61B30FFCDE0BBCC67D535037DB5284409C8E21BBE8E`.
- Dependencies and versions are pinned in `Cargo.lock`. Build settings are in `Cargo.toml`.
- See `README.md` for build/test commands and `compare.ps1 -Repeats 3 -PauseInstalledTask -WithTray` for the matched comparison.
- Run `python rust/summarize-comparison.py` from the repository root to regenerate this report from retained results.
