**SteadySync 2.2.0 — implementation and benchmark report**

Measured on 16 October 2026 on this Windows machine: AMD Ryzen 9 7900X, 12 cores / 24 logical processors, .NET SDK 8.0.422 and .NET 8.0.30. All benchmark source files, destinations and databases were local. NAS throughput and a complete live-C: synchronization were not measured.

**Recommendation:** keep counters, fair baseline/repair admission, conservative coalescing, adaptive durable claims, bounded dispatch, escalating copy-invalidation cooldown, and removal of the old index. Keep the 2 MiB SQLite cache. Use Native AOT with its Windows thread pool for the current limits. The portable AOT thread-pool option did not earn its extra cost. Persistent workers did not show a standalone CPU win; retain the reusable scheduling and bounded pipeline as part of the measured combined implementation, without counting worker persistence as an additional CPU saving.

**Measured outcome at the current limits**

The longer workload copied and SHA-256-verified 8,192 files of 16 KiB, with two copies, 10 MiB/s and 250 jobs/s limits. Three separate processes per build were run in rotating order. The steady CPU figure excludes the first five seconds and divides CPU time by completed files in the remaining interval.

| Build | Median elapsed | Steady CPU per file | Resident RAM while resources are open | Private committed memory |
|---|---:|---:|---:|---:|
| Original 2.1.1 JIT | 38.25 s | 1.432 ms | 60.8 MiB | 36.1 MiB |
| 2.2 candidate JIT | 36.61 s | 1.175 ms | 60.9 MiB | 35.7 MiB |
| 2.2 candidate Native AOT | 33.60 s | 1.069 ms | 43.5 MiB | 31.5 MiB |

For the AOT candidate, that is **25.3% less CPU work per file**, **17.3 MiB less resident RAM**, and **13.8% more files per second** by the medians. Private committed memory fell by 4.6 MiB. Resident and private memory overlap and must not be added.

Elapsed-time ranges were original 38.06–46.19 s, candidate JIT 32.78–48.74 s, and candidate AOT 32.72–44.65 s. Filesystem latency varied substantially. These are observed local-test medians, not a promised production percentage.

**Decisions for all nine proposals**

| # | Decision | Evidence and qualification |
|---|---|---|
| 1 — counters / snapshot | **Keep** | The identical batch of 50 status reads and 2,000 count reads on 160,000 queued jobs fell from 8,215.0 ms to 6.3 ms: over 99.9% less elapsed bookkeeping time. Counters update in job transactions, reconcile once at startup, and support the tray snapshot without a second database connection. |
| 2 — baseline / repair | **Keep** | Under journal pressure, baseline attempts increased from 0 to 128 out of 1,024 claims: **12.5%**. Each volume gets its own baseline-only backlog allowance. The quota counts jobs, not bytes or time; two long copies can still delay the next dispatch. Expiring lookahead refunds an unstarted baseline turn. |
| 3 — coalescing / filtering | **Keep conservatively** | Ten records per identity produced 16,000 upserts instead of 160,000. With other candidate features held constant, CPU fell 75.8% and cumulative managed allocation fell 89.7%. The reused window holds at most 4,096 identities. In the final synthetic 80%-alternate-stream-only case, queued jobs fell 160,000 → 32,000 and AOT CPU fell 58.0% versus the original. Security changes stay eligible so newly readable files can recover. |
| 4 — adaptive claims | **Keep** | The fixed 4,096-job queue trial used 256 claim commits instead of 2,048: **87.5% fewer**. Combined queue elapsed fell 3.82×, with 67.6% less CPU and 52.9% fewer process file-write bytes. The isolated candidate 2-versus-16 claim trial fell 3.76× in elapsed time. Only two copies run; unstarted lookahead expires after two seconds. |
| 5 — persistent workers / timer | **Mixed; keep integrated scheduling** | Strict 1–2-job admission on AOT: persistent workers took 4,142.6 ms versus 4,278.8 ms for per-file tasks, while CPU was 1,437.5 versus 1,296.9 ms. This is **not a standalone CPU win**. The bounded dispatcher, reusable timer, independent discovery and recovery behavior are retained with batching; do not add an imagined worker CPU saving to the combined results. |
| 6 — changing-copy cooldown | **Keep** | Actual scheduling code produced waits of 5, 30, 60, 120, 240, then 300 seconds. A model with a 100 MiB copy taking 10 seconds and invalidating every time produced 12,000 → 1,000 MiB of wasted traffic in a 30-minute horizon, a 91.7% reduction. This traffic figure is a model driven by tested retry deadlines, not a 30-minute SMB measurement. Restart and new journal changes cannot bypass the deadline. |
| 7 — old queue index | **Remove it** | The old index occupied approximately 4.2 MiB in the earlier read-only production snapshot. In the isolated candidate queue trial, removing it reduced process file-write bytes 23.27 → 20.30 MiB (12.8%). Freed database pages become reusable; the file is not vacuumed or forcibly shrunk. |
| 8 — larger SQLite cache | **Reject as the default** | 4/8 MiB gave small, inconsistent wall-time changes and no dependable CPU reduction. Keep 2 MiB. Larger allowances remain configurable for future workload-specific trials. The measured cache did not always fill its full allowance. |
| 9 — Native AOT | **Keep the Windows-pool build** | The longer CPU/RAM result above is the strongest resource improvement. A matched AOT pool trial took 32.69 s with the Windows pool versus 32.73 s with the portable pool, while CPU rose 9578 → 9938 ms and resident memory also increased. Reject the portable-pool override here. Keep JIT as the alternative for comparison and uncapped workloads. |

**The counter trade-off**

Inserting 160,000 entirely unique journal jobs took 1328 ms CPU with counters and 750 ms without: approximately **3.61 microseconds extra per unique job** in this test. Coalescing itself had no detectable median CPU penalty for unique records in the matched trial. The counters are kept because they replace repeated scans of a large backlog. The status/count replay represents about 32.9 ms of query runtime per second at the configured polling frequencies. A rough component-cost model puts the break-even near 9,094 unique insertions/sec for that 160,000-job backlog; this is an inference, not a measured whole-engine crossover. Benefits shrink as the backlog empties.

**Cache results, five trials per setting**

| Setting | Queue median | Queue CPU | Active private memory | Small-copy median | Small-copy CPU |
|---|---:|---:|---:|---:|---:|
| 2 MiB | 1143 ms | 188 ms | 40.2 MiB | 2617 ms | 1703 ms |
| 4 MiB | 1051 ms | 188 ms | 42.7 MiB | 2847 ms | 1719 ms |
| 8 MiB | 1043 ms | 234 ms | 42.7 MiB | 2413 ms | 1688 ms |

**Measurement boundaries and checks**

- The original production source is preserved in `baseline-src/`; candidate settings are exercised by internal benchmark controls. Normal source configuration has no broad new folder exclusions.
- The installed scheduled task was stopped only around timed suites and restarted in each suite’s `finally` block. Benchmarks never loaded production mappings or opened the production state database. Generated data was under the already-ignored local `CrossDevice` directory.
- Runs were sequential, order rotated across trials, source bytes deterministic, and all copied files checked with SHA-256 plus job/byte counts. Both modes used FULL WAL durability and the same two-copy, checkpoint and bandwidth semantics.
- CPU is whole-process CPU time. Small CPU values have about 15.6 ms accounting granularity. Allocation totals are cumulative allocation during a workload, not resident RAM. File-write bytes are process I/O counters, not physical SSD writes or NAS traffic.
- The longer comparison excludes its first five seconds. Shorter workloads use an identical warm-up. Three or five repeats support medians and ranges, not narrow statistical confidence claims.
- The latency trial requested a 5 ms local source-open delay; Windows scheduling affects the actual delay. It is a scheduling scenario, not an SMB latency benchmark.
- Initial filter results in the first full suite used an early security-only filter and are superseded by `results-filter-*`. Final code retains security changes. The initial no-batching control in `results-ablations-*` allowed pair prefetch; strict worker comparisons use `results-workers-*` instead. Pilot results are excluded from summaries.
- Final validation covers 2.0 schema migration with an existing durable prefix, checkpoint recovery after a damaged tail, source-version handoff, cancellation/restart, counter rollback/reconciliation, permission-based retry, conservative reason merging, reservation bounds/expiration, and native tray initialization.

**Artifacts and reproduction**

- Recommended staged runtime: `../artifacts/releases/2.2.0-aot/SteadySync.exe` together with `e_sqlite3.dll` and the existing configuration. Its PDB is optional diagnostics. JIT alternative: `../artifacts/releases/2.2.0-jit/`.
- The running/autostart installation remains the original 2.1.1; the candidates have not been installed or started against production mappings.
- `results/summary.csv` and `results/summary.json` contain per-workload medians, ranges, allocation, active/settled memory and write counters. Every `results/results-*/all-results.json` retains individual measurements. Later suites include source/binary hashes in `metadata.json`. These local measurements are ignored by Git; this report and its tooling remain trackable.
- From the project root, publish `benchmarks/SteadySync.Benchmarks.csproj` with `-p:Baseline=true` for the original, normally for candidate JIT, or with `-p:PublishAot=true` for AOT. Use the independent intermediate/output paths shown in `build-benchmarks.ps1`.
- Run `benchmarks/run-benchmarks.ps1 -Suite full -Repeats 5`, `-Suite ablations`, `-Suite workers -FeatureBuild aot`, or `-Suite steady -Repeats 3`. The script pauses/restores the known scheduled task automatically and accepts only local test directories containing `CrossDevice`.
- Run `summarize.py` and `write_report.py` with Python to regenerate this report from retained results.

Technical references: [SQLite cache allocation](https://www.sqlite.org/pragma.html#pragma_cache_size), [SQLite WAL durability](https://www.sqlite.org/wal.html), [USN reason semantics](https://learn.microsoft.com/en-us/windows/win32/api/winioctl/ns-winioctl-read_usn_journal_data_v0), and [Windows versus .NET thread pools](https://learn.microsoft.com/en-us/dotnet/core/runtime-config/threading#windows-thread-pool). Numerical results above are from these local tests, not vendor performance claims.
