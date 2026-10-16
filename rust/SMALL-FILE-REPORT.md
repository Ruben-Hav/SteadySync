# Small-file improvements — 16 October 2026

The repeated NAS comparison favors **8 workers with strict file flushing**, giving **4.11 times the small-file throughput** of the previous two-worker copy path. Large copies remain limited to two active transfers and yield at durable 32 MiB turns. The global 10 MiB/s and 250-job/s production limits are retained.

## Repeated small-file comparison

Medians of three runs per setting on the existing TrueNAS SMB share. Each run copied 256 fresh 4 KiB files across 32 directories. Test payloads are deterministic and compressible, with identical contents across variants. The byte cap was 10 MiB/s; the benchmark job limit was raised to 2,000/s to reveal overhead. Even the winning observed throughput remains below the production 250/s ceiling. These were separate, uniquely owned test directories, never the production C:/D: backup destinations.

| Setting | Files/sec | Elapsed | Private working set | CPU ms/file |
|---|---:|---:|---:|---:|
| Previous path, 2 workers | 13.9 | 18.36 s | 3.21 MiB | 4.58 |
| New path, 2 workers | 17.3 | 14.80 s | 3.30 MiB | 4.09 |
| New path, 4 workers | 34.7 | 7.39 s | 4.45 MiB | 3.60 |
| New path, 8 workers | 57.3 | 4.47 s | 6.75 MiB | 3.60 |
| 4 workers, previous metadata calls | 30.1 | 8.51 s | 4.40 MiB | 4.58 |
| 4 workers, small-file flush disabled | 42.8 | 5.98 s | 4.37 MiB | 4.09 |

Elapsed ranges: baseline-2 17.24–22.53 s; fast-2 13.50–17.34 s; fast-4 7.28–7.52 s; fast-8 4.20–4.53 s; metadata-control-4 7.83–10.18 s; relaxed-4 5.91–6.03 s.

Memory is the Task Manager-style private working set. These copy-only harnesses omit the live tray and volume-discovery buffers. CPU is work per file, not a prediction of the running application percentage. File generation, SHA-256 validation and cleanup are outside the timed/CPU copy interval. Order was reversed for the second repetition to reduce order/cache bias.

## Mixed large and small files

Each run started two 64 MiB files ahead of the same 256 small files, sharing the same 10 MiB/s byte budget. Times are coordinator-observed completion times; the normal completion wake-up adds a small observation delay.

| Setting | First small file | Small-file p95 | Whole workload |
|---|---:|---:|---:|
| mixed-baseline-2 | 12.53 s | 30.24 s | 31.04 s |
| mixed-fast-2 | 6.65 s | 24.79 s | 25.43 s |
| mixed-fast-4 | 0.35 s | 18.08 s | 18.42 s |

## Changes and decisions

- **Keep checkpoint turns and indexed copy lanes.** Unknown/ordinary jobs retain their indexed queue, and files classified as large have a separate lane. Bulk work receives a share of dispatches while waiting; the existing one-in-eight baseline/repair rule also remains. No full-backlog sorting or in-memory inventory is introduced. Two bulk permits prevent extra workers from becoming additional large transfers.
- **Use 8 total workers on this installation.** The selection rule requires at least a 30% throughput gain over four workers before choosing eight, with private working set below 12 MiB in this harness. The application default remains two; the installed configuration explicitly selects the measured setting. Each extra worker has a reusable 512 KiB buffer and a small native stack.
- **Keep the destination setup/metadata fast path.** A genuinely new temporary file skips redundant truncation and seeks. Last-write time and supported DOS attributes are applied through the existing handle in one call; read-only is deferred until after rename, and unsupported combined metadata falls back to the previous calls.
- **Keep strict flushing enabled.** The relaxed option was measured separately and remains opt-in (`flush_small_files = false`). It can report a copy complete before its buffered contents are durable, and NAS power-loss behavior was not tested. Checkpointed large files always retain explicit flushes. Normal successful-read/SHA-256 checks do not demonstrate power-loss durability.
- **Keep rate limits unchanged.** The NAS small-file results do not approach 250 job starts/sec. Raising that limit would not explain the measured improvement.

## Safety and limitations

All timed runs SHA-256 verified their outputs, including resumed large files. Each test run was bounded to at most 256 MiB of payload in the candidate. Cleanup verified its unique directory and ownership marker before removing test data. The running scheduled task was stopped for each suite and restarted in `finally`. Production configuration, state and backup files were not loaded by benchmark processes.

The optimized self-test passed all 18 scenarios, including junction exclusion, checkpoint recovery, superseded partial cleanup, changed/locked files, indexed query plans, baseline/bulk fairness, 2/4/8-worker bulk bounds, timestamps/attributes (including zero FILETIME and empty files), growing-source read bounds, and native tray startup. Source-version checks also run at yielded turns, so busy files retain changed-copy cooldown accounting. Rustfmt and Clippy with warnings denied passed. The junction test requires running outside the filesystem sandbox; the initial sandbox-only failure passed when repeated with normal Windows filesystem access.

The dataset is a controlled empty-destination workload. Deep real-world directory trees, existing destination matches, hot files, antivirus activity, competing NAS use, and larger files can change results. This is not a prediction that an entire C: backup completes the same factor faster. No forced NAS disconnect or power-loss test was performed.

## Reproduction and evidence

- Results: `../benchmarks/results/small-files-20261016-211155/` (per-run JSON, stderr, source manifests, suite completion state and summary JSON).
- Preserved old-path harness SHA-256: `7AE934ADB1D6A1386D51817D3DD5B5BB392F68720FDF50196A9D21B0BD46B5D9`.
- Comparison candidate SHA-256: `D08D0C89965D3EE287C2B2D3539567F55E78031901B64D418DEBE94949066452`.
- The previous copy engine was preserved with the same benchmark scaffold before changing the copy/scheduler implementation. Its separate source-hash manifest is retained with the baseline binary in `../artifacts/CrossDevice/small-file-improvements/`.
- Run `./rust/benchmark-small-files.ps1 -Suite Full -Repeats 3` for the matched suite. It uses the preserved baseline fixture binary. Override `-Destination` for a different dedicated UNC benchmark parent; `-LocalOnly` avoids the NAS.
- Run `python rust/summarize-small-files.py <results-folder>` to regenerate this report.

Combined file metadata uses the documented [FILE_BASIC_INFO](https://learn.microsoft.com/en-us/windows/win32/api/winbase/ns-winbase-file_basic_info) and [SetFileInformationByHandle](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-setfileinformationbyhandle) interfaces. Microsoft describes the per-file SMB latency and the benefit of concurrent small copies in its [SMB transfer guidance](https://learn.microsoft.com/en-us/troubleshoot/windows-server/networking/slow-smb-file-transfer#slow-transfer-when-using-small-files).

## Exact release confirmation

After the full comparison, safety review added exact zero-FILETIME handling, source-version checks at yielded turns, and a read bound at the captured file size so continuously appended files cannot prolong a copy indefinitely. The final selected settings were then repeated with this exact release binary. Each confirmation run checked SHA-256, file sizes, last-write timestamps and DOS archive attributes. The copy algorithms and rate limits otherwise match the comparison above.

| Release setting | Files/sec | First small file | Whole workload | Private working set |
|---|---:|---:|---:|---:|
| fast-8 | 57.3 | 0.21 s | 4.47 s | 6.71 MiB |
| relaxed-8 | 68.2 | 0.12 s | 3.75 s | 6.71 MiB |
| mixed-fast-8 | 17.2 | 0.37 s | 15.01 s | 6.93 MiB |

Exact release SHA-256: `2D4D4A9D0CB7852B0D9A0D814C4FC88E8B86129770DEE1F91AAE495EAE45BD11`. Raw confirmation records: `../benchmarks/results/small-files-20261016-213254/`. All mixed confirmation samples observed no more than two bulk workers. Generation, validation and owned-folder cleanup remain outside copy timing.

## Installed verification

The 2.2.1 build was installed and verified at 2026-10-16T19:41:45.9787937Z, with 8 workers, strict flushing, the existing mappings/state, and the existing elevated background logon task. The previous executable/configuration, exported task and consistent SQLite snapshot are under `D:\SteadySync\artifacts\CrossDevice\deployment-backups\20261016-213231-rust-2.2.1`. The installed hash is `2D4D4A9D0CB7852B0D9A0D814C4FC88E8B86129770DEE1F91AAE495EAE45BD11`. No Windows reboot was performed.

The recorded live private working set was 10.06 MiB; a 30.0-second sample used 0.262% of the whole CPU. These are short live samples, not long-run guarantees.
