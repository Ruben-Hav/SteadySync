"""Render the review report from retained measurements; no benchmark execution."""
import json
from pathlib import Path

ROOT = Path(__file__).resolve().parent
rows = json.loads((ROOT / 'results' / 'summary.json').read_text(encoding='utf-8'))
def get(suite, case, mode):
    matches = [r for r in rows if r['suite'].startswith('results-' + suite + '-') and r['case'] == case and r['mode'] == mode]
    if len(matches) != 1:
        raise ValueError((suite, case, mode, len(matches)))
    return matches[0]
def reduction(before, after):
    return (1 - after / before) * 100
def throughput(before, after):
    return (before / after - 1) * 100
def fmt(value, digits=1):
    return f'{value:,.{digits}f}'

base = get('steady', 'copy-steady', 'baseline')
jit = get('steady', 'copy-steady', 'candidate')
aot = get('steady', 'copy-steady', 'aot')
queue = get('full', 'queue', 'candidate')
queue_base = get('full', 'queue', 'baseline')
stat = get('full', 'status', 'candidate')
stat_base = get('full', 'status', 'baseline')
dup = get('ablations', 'journal-duplicates', 'all')
no_dup = get('ablations', 'journal-duplicates', 'no-coalescing')
unique = get('ablations', 'journal-unique', 'all')
unique_no_count = get('ablations', 'journal-unique', 'no-counters')
old_index = get('ablations', 'queue', 'legacy-index')
new_index = get('ablations', 'queue', 'all')
single_claim = get('ablations', 'queue', 'no-batching')
workers = get('workers', 'copy-small', 'aot-no-batching')
tasks = get('workers', 'copy-small', 'aot-tasks')
win_pool = get('pools', 'copy-steady', 'aot')
portable_pool = get('pools', 'copy-steady', 'aot-portable')
filtered = get('filter', 'journal-filter', 'aot')
filter_base = get('filter', 'journal-filter', 'baseline')
cool_base = get('confirm', 'cooldown', 'baseline')
cool = get('confirm', 'cooldown', 'aot')
counter_us = (unique['median_cpu_ms'] - unique_no_count['median_cpu_ms']) * 1000 / 160000
status_per_second = stat_base['median_ms'] / 250
break_even = status_per_second * 1000 / counter_us

lines = [
    '**SteadySync 2.2.0 — implementation and benchmark report**',
    '',
    'Measured on 16 October 2026 on this Windows machine: AMD Ryzen 9 7900X, 12 cores / 24 logical processors, .NET SDK 8.0.422 and .NET 8.0.30. All benchmark source files, destinations and databases were local. NAS throughput and a complete live-C: synchronization were not measured.',
    '',
    '**Recommendation:** keep counters, fair baseline/repair admission, conservative coalescing, adaptive durable claims, bounded dispatch, escalating copy-invalidation cooldown, and removal of the old index. Keep the 2 MiB SQLite cache. Use Native AOT with its Windows thread pool for the current limits. The portable AOT thread-pool option did not earn its extra cost. Persistent workers did not show a standalone CPU win; retain the reusable scheduling and bounded pipeline as part of the measured combined implementation, without counting worker persistence as an additional CPU saving.',
    '',
    '**Measured outcome at the current limits**',
    '',
    'The longer workload copied and SHA-256-verified 8,192 files of 16 KiB, with two copies, 10 MiB/s and 250 jobs/s limits. Three separate processes per build were run in rotating order. The steady CPU figure excludes the first five seconds and divides CPU time by completed files in the remaining interval.',
    '',
    '| Build | Median elapsed | Steady CPU per file | Resident RAM while resources are open | Private committed memory |',
    '|---|---:|---:|---:|---:|',
]
for label, row in [('Original 2.1.1 JIT', base), ('2.2 candidate JIT', jit), ('2.2 candidate Native AOT', aot)]:
    lines.append(f'| {label} | {row["median_ms"]/1000:.2f} s | {row["steady_cpu_ms_per_job"]:.3f} ms | {row["active_resident_mib"]:.1f} MiB | {row["active_private_mib"]:.1f} MiB |')
lines += [
    '',
    f'For the AOT candidate, that is **{reduction(base["steady_cpu_ms_per_job"], aot["steady_cpu_ms_per_job"]):.1f}% less CPU work per file**, **{base["active_resident_mib"]-aot["active_resident_mib"]:.1f} MiB less resident RAM**, and **{throughput(base["median_ms"],aot["median_ms"]):.1f}% more files per second** by the medians. Private committed memory fell by {base["active_private_mib"]-aot["active_private_mib"]:.1f} MiB. Resident and private memory overlap and must not be added.',
    '',
    'Elapsed-time ranges were original ' + fmt(base['min_ms']/1000,2) + '–' + fmt(base['max_ms']/1000,2) + ' s, candidate JIT ' + fmt(jit['min_ms']/1000,2) + '–' + fmt(jit['max_ms']/1000,2) + ' s, and candidate AOT ' + fmt(aot['min_ms']/1000,2) + '–' + fmt(aot['max_ms']/1000,2) + ' s. Filesystem latency varied substantially. These are observed local-test medians, not a promised production percentage.',
    '',
    '**Decisions for all nine proposals**',
    '',
    '| # | Decision | Evidence and qualification |',
    '|---|---|---|',
    f'| 1 — counters / snapshot | **Keep** | The identical batch of 50 status reads and 2,000 count reads on 160,000 queued jobs fell from {fmt(stat_base["median_ms"])} ms to {fmt(stat["median_ms"])} ms: over 99.9% less elapsed bookkeeping time. Counters update in job transactions, reconcile once at startup, and support the tray snapshot without a second database connection. |',
    '| 2 — baseline / repair | **Keep** | Under journal pressure, baseline attempts increased from 0 to 128 out of 1,024 claims: **12.5%**. Each volume gets its own baseline-only backlog allowance. The quota counts jobs, not bytes or time; two long copies can still delay the next dispatch. Expiring lookahead refunds an unstarted baseline turn. |',
    f'| 3 — coalescing / filtering | **Keep conservatively** | Ten records per identity produced 16,000 upserts instead of 160,000. With other candidate features held constant, CPU fell {reduction(no_dup["median_cpu_ms"],dup["median_cpu_ms"]):.1f}% and cumulative managed allocation fell {reduction(no_dup["allocation_mib"],dup["allocation_mib"]):.1f}%. The reused window holds at most 4,096 identities. In the final synthetic 80%-alternate-stream-only case, queued jobs fell 160,000 → 32,000 and AOT CPU fell {reduction(filter_base["median_cpu_ms"],filtered["median_cpu_ms"]):.1f}% versus the original. Security changes stay eligible so newly readable files can recover. |',
    f'| 4 — adaptive claims | **Keep** | The fixed 4,096-job queue trial used 256 claim commits instead of 2,048: **87.5% fewer**. Combined queue elapsed fell {queue_base["median_ms"]/queue["median_ms"]:.2f}×, with {reduction(queue_base["median_cpu_ms"],queue["median_cpu_ms"]):.1f}% less CPU and {reduction(queue_base["write_mib"],queue["write_mib"]):.1f}% fewer process file-write bytes. The isolated candidate 2-versus-16 claim trial fell {single_claim["median_ms"]/new_index["median_ms"]:.2f}× in elapsed time. Only two copies run; unstarted lookahead expires after two seconds. |',
    f'| 5 — persistent workers / timer | **Mixed; keep integrated scheduling** | Strict 1–2-job admission on AOT: persistent workers took {fmt(workers["median_ms"])} ms versus {fmt(tasks["median_ms"])} ms for per-file tasks, while CPU was {fmt(workers["median_cpu_ms"])} versus {fmt(tasks["median_cpu_ms"])} ms. This is **not a standalone CPU win**. The bounded dispatcher, reusable timer, independent discovery and recovery behavior are retained with batching; do not add an imagined worker CPU saving to the combined results. |',
    f'| 6 — changing-copy cooldown | **Keep** | Actual scheduling code produced waits of 5, 30, 60, 120, 240, then 300 seconds. A model with a 100 MiB copy taking 10 seconds and invalidating every time produced {int(cool_base["details"]["wasted_mib"]):,} → {int(cool["details"]["wasted_mib"]):,} MiB of wasted traffic in a 30-minute horizon, a {reduction(cool_base["details"]["wasted_mib"],cool["details"]["wasted_mib"]):.1f}% reduction. This traffic figure is a model driven by tested retry deadlines, not a 30-minute SMB measurement. Restart and new journal changes cannot bypass the deadline. |',
    f'| 7 — old queue index | **Remove it** | The old index occupied approximately 4.2 MiB in the earlier read-only production snapshot. In the isolated candidate queue trial, removing it reduced process file-write bytes {old_index["write_mib"]:.2f} → {new_index["write_mib"]:.2f} MiB ({reduction(old_index["write_mib"],new_index["write_mib"]):.1f}%). Freed database pages become reusable; the file is not vacuumed or forcibly shrunk. |',
    '| 8 — larger SQLite cache | **Reject as the default** | 4/8 MiB gave small, inconsistent wall-time changes and no dependable CPU reduction. Keep 2 MiB. Larger allowances remain configurable for future workload-specific trials. The measured cache did not always fill its full allowance. |',
    f'| 9 — Native AOT | **Keep the Windows-pool build** | The longer CPU/RAM result above is the strongest resource improvement. A matched AOT pool trial took {win_pool["median_ms"]/1000:.2f} s with the Windows pool versus {portable_pool["median_ms"]/1000:.2f} s with the portable pool, while CPU rose {win_pool["median_cpu_ms"]:.0f} → {portable_pool["median_cpu_ms"]:.0f} ms and resident memory also increased. Reject the portable-pool override here. Keep JIT as the alternative for comparison and uncapped workloads. |',
    '',
    '**The counter trade-off**',
    '',
    f'Inserting 160,000 entirely unique journal jobs took {unique["median_cpu_ms"]:.0f} ms CPU with counters and {unique_no_count["median_cpu_ms"]:.0f} ms without: approximately **{counter_us:.2f} microseconds extra per unique job** in this test. Coalescing itself had no detectable median CPU penalty for unique records in the matched trial. The counters are kept because they replace repeated scans of a large backlog. The status/count replay represents about {status_per_second:.1f} ms of query runtime per second at the configured polling frequencies. A rough component-cost model puts the break-even near {break_even:,.0f} unique insertions/sec for that 160,000-job backlog; this is an inference, not a measured whole-engine crossover. Benefits shrink as the backlog empties.',
    '',
    '**Cache results, five trials per setting**',
    '',
    '| Setting | Queue median | Queue CPU | Active private memory | Small-copy median | Small-copy CPU |',
    '|---|---:|---:|---:|---:|---:|',
]
for mode, label in [('all','2 MiB'),('cache4','4 MiB'),('cache8','8 MiB')]:
    q=get('ablations','queue',mode); c=get('ablations','copy-small',mode)
    lines.append(f'| {label} | {q["median_ms"]:.0f} ms | {q["median_cpu_ms"]:.0f} ms | {q["active_private_mib"]:.1f} MiB | {c["median_ms"]:.0f} ms | {c["median_cpu_ms"]:.0f} ms |')
lines += [
    '',
    '**Measurement boundaries and checks**',
    '',
    '- The original production source is preserved in `baseline-src/`; candidate settings are exercised by internal benchmark controls. Normal source configuration has no broad new folder exclusions.',
    '- The installed scheduled task was stopped only around timed suites and restarted in each suite’s `finally` block. Benchmarks never loaded production mappings or opened the production state database. Generated data was under the already-ignored local `CrossDevice` directory.',
    '- Runs were sequential, order rotated across trials, source bytes deterministic, and all copied files checked with SHA-256 plus job/byte counts. Both modes used FULL WAL durability and the same two-copy, checkpoint and bandwidth semantics.',
    '- CPU is whole-process CPU time. Small CPU values have about 15.6 ms accounting granularity. Allocation totals are cumulative allocation during a workload, not resident RAM. File-write bytes are process I/O counters, not physical SSD writes or NAS traffic.',
    '- The longer comparison excludes its first five seconds. Shorter workloads use an identical warm-up. Three or five repeats support medians and ranges, not narrow statistical confidence claims.',
    '- The latency trial requested a 5 ms local source-open delay; Windows scheduling affects the actual delay. It is a scheduling scenario, not an SMB latency benchmark.',
    '- Initial filter results in the first full suite used an early security-only filter and are superseded by `results-filter-*`. Final code retains security changes. The initial no-batching control in `results-ablations-*` allowed pair prefetch; strict worker comparisons use `results-workers-*` instead. Pilot results are excluded from summaries.',
    '- Final validation covers 2.0 schema migration with an existing durable prefix, checkpoint recovery after a damaged tail, source-version handoff, cancellation/restart, counter rollback/reconciliation, permission-based retry, conservative reason merging, reservation bounds/expiration, and native tray initialization.',
    '',
    '**Artifacts and reproduction**',
    '',
    '- Recommended staged runtime: `../artifacts/releases/2.2.0-aot/SteadySync.exe` together with `e_sqlite3.dll` and the existing configuration. Its PDB is optional diagnostics. JIT alternative: `../artifacts/releases/2.2.0-jit/`.',
    '- The running/autostart installation remains the original 2.1.1; the candidates have not been installed or started against production mappings.',
    '- `results/summary.csv` and `results/summary.json` contain per-workload medians, ranges, allocation, active/settled memory and write counters. Every `results/results-*/all-results.json` retains individual measurements. Later suites include source/binary hashes in `metadata.json`. These local measurements are ignored by Git; this report and its tooling remain trackable.',
    '- From the project root, publish `benchmarks/SteadySync.Benchmarks.csproj` with `-p:Baseline=true` for the original, normally for candidate JIT, or with `-p:PublishAot=true` for AOT. Use the independent intermediate/output paths shown in `build-benchmarks.ps1`.',
    '- Run `benchmarks/run-benchmarks.ps1 -Suite full -Repeats 5`, `-Suite ablations`, `-Suite workers -FeatureBuild aot`, or `-Suite steady -Repeats 3`. The script pauses/restores the known scheduled task automatically and accepts only local test directories containing `CrossDevice`.',
    '- Run `summarize.py` and `write_report.py` with Python to regenerate this report from retained results.',
    '',
    'Technical references: [SQLite cache allocation](https://www.sqlite.org/pragma.html#pragma_cache_size), [SQLite WAL durability](https://www.sqlite.org/wal.html), [USN reason semantics](https://learn.microsoft.com/en-us/windows/win32/api/winioctl/ns-winioctl-read_usn_journal_data_v0), and [Windows versus .NET thread pools](https://learn.microsoft.com/en-us/dotnet/core/runtime-config/threading#windows-thread-pool). Numerical results above are from these local tests, not vendor performance claims.',
    '',
]
(ROOT / 'REPORT.md').write_text('\n'.join(lines), encoding='utf-8')
print('REPORT.md written')
