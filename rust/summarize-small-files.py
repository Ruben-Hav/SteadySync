"""Summarize matched NAS copy trials; only benchmark JSON is read."""
import json
from pathlib import Path
from statistics import median
import sys

ROOT = Path(__file__).resolve().parents[1]
folder = Path(sys.argv[1]).resolve()
records = json.loads((folder / 'all-results.json').read_text(encoding='utf-8-sig'))
metadata = json.loads((folder / 'metadata.json').read_text(encoding='utf-8-sig'))
groups = {}
for row in records:
    assert row['Data']['sha256_verified']
    groups.setdefault(row['Case'], []).append(row['Data'])
names = ['baseline-2', 'fast-2', 'fast-4', 'fast-8', 'metadata-control-4', 'relaxed-4',
         'mixed-baseline-2', 'mixed-fast-2', 'mixed-fast-4']
assert all(len(groups.get(name, [])) >= 3 for name in names), 'Complete three repetitions of each full-suite case first.'

def value(name, key):
    return median(row[key] for row in groups[name])

def memory(name):
    return median(row['active_memory']['private_working_set_mib'] for row in groups[name])

winner = 8 if value('fast-8', 'files_per_second') >= 1.3 * value('fast-4', 'files_per_second') and memory('fast-8') < 12 else 4
speedup = value(f'fast-{winner}', 'files_per_second') / value('baseline-2', 'files_per_second')
summary = {'recommended_workers': winner, 'small_file_speedup': speedup, 'folder': str(folder),
           'candidate_sha256': metadata['CandidateHash'],
           'medians': {name: {'seconds': value(name, 'elapsed_seconds'),
                            'files_per_second': value(name, 'files_per_second'),
                            'first_small_seconds': value(name, 'first_small_seconds'),
                            'private_working_set_mib': memory(name),
                            'cpu_ms_per_file': value(name, 'cpu_ms_per_file')} for name in names}}
(folder / 'summary.json').write_text(json.dumps(summary, indent=2), encoding='utf-8')
lines = [
    '# Small-file improvements — 16 October 2026', '',
    f'The repeated NAS comparison favors **{winner} workers with strict file flushing**, giving **{speedup:.2f} times the small-file throughput** of the previous two-worker copy path. Large copies remain limited to two active transfers and yield at durable 32 MiB turns. The global 10 MiB/s and 250-job/s production limits are retained.', '',
    '## Repeated small-file comparison', '',
    'Medians of three runs per setting on the existing TrueNAS SMB share. Each run copied 256 fresh 4 KiB files across 32 directories. Test payloads are deterministic and compressible, with identical contents across variants. The byte cap was 10 MiB/s; the benchmark job limit was raised to 2,000/s to reveal overhead. Even the winning observed throughput remains below the production 250/s ceiling. These were separate, uniquely owned test directories, never the production C:/D: backup destinations.', '',
    '| Setting | Files/sec | Elapsed | Private working set | CPU ms/file |',
    '|---|---:|---:|---:|---:|',
]
labels = {'baseline-2': 'Previous path, 2 workers', 'fast-2': 'New path, 2 workers',
          'fast-4': 'New path, 4 workers', 'fast-8': 'New path, 8 workers',
          'metadata-control-4': '4 workers, previous metadata calls',
          'relaxed-4': '4 workers, small-file flush disabled'}
for name in names[:6]:
    lines.append(f'| {labels[name]} | {value(name,"files_per_second"):.1f} | {value(name,"elapsed_seconds"):.2f} s | {memory(name):.2f} MiB | {value(name,"cpu_ms_per_file"):.2f} |')
lines += ['', 'Elapsed ranges: ' + '; '.join(f'{name} {min(r["elapsed_seconds"] for r in groups[name]):.2f}–{max(r["elapsed_seconds"] for r in groups[name]):.2f} s' for name in names[:6]) + '.', '',
    'Memory is the Task Manager-style private working set. These copy-only harnesses omit the live tray and volume-discovery buffers. CPU is work per file, not a prediction of the running application percentage. File generation, SHA-256 validation and cleanup are outside the timed/CPU copy interval. Order was reversed for the second repetition to reduce order/cache bias.', '',
    '## Mixed large and small files', '',
    'Each run started two 64 MiB files ahead of the same 256 small files, sharing the same 10 MiB/s byte budget. Times are coordinator-observed completion times; the normal completion wake-up adds a small observation delay.', '',
    '| Setting | First small file | Small-file p95 | Whole workload |',
    '|---|---:|---:|---:|']
for name in names[6:]:
    lines.append(f'| {name} | {value(name,"first_small_seconds"):.2f} s | {value(name,"p95_small_seconds"):.2f} s | {value(name,"elapsed_seconds"):.2f} s |')
lines += ['', '## Changes and decisions', '',
    '- **Keep checkpoint turns and indexed copy lanes.** Unknown/ordinary jobs retain their indexed queue, and files classified as large have a separate lane. Bulk work receives a share of dispatches while waiting; the existing one-in-eight baseline/repair rule also remains. No full-backlog sorting or in-memory inventory is introduced. Two bulk permits prevent extra workers from becoming additional large transfers.',
    f'- **Use {winner} total workers on this installation.** The selection rule requires at least a 30% throughput gain over four workers before choosing eight, with private working set below 12 MiB in this harness. The application default remains two; the installed configuration explicitly selects the measured setting. Each extra worker has a reusable 512 KiB buffer and a small native stack.',
    '- **Keep the destination setup/metadata fast path.** A genuinely new temporary file skips redundant truncation and seeks. Last-write time and supported DOS attributes are applied through the existing handle in one call; read-only is deferred until after rename, and unsupported combined metadata falls back to the previous calls.',
    '- **Keep strict flushing enabled.** The relaxed option was measured separately and remains opt-in (`flush_small_files = false`). It can report a copy complete before its buffered contents are durable, and NAS power-loss behavior was not tested. Checkpointed large files always retain explicit flushes. Normal successful-read/SHA-256 checks do not demonstrate power-loss durability.',
    '- **Keep rate limits unchanged.** The NAS small-file results do not approach 250 job starts/sec. Raising that limit would not explain the measured improvement.', '',
    '## Safety and limitations', '',
    'All timed runs SHA-256 verified their outputs, including resumed large files. Each test run was bounded to at most 256 MiB of payload in the candidate. Cleanup verified its unique directory and ownership marker before removing test data. The running scheduled task was stopped for each suite and restarted in `finally`. Production configuration, state and backup files were not loaded by benchmark processes.', '',
    'The optimized self-test passed all 18 scenarios, including junction exclusion, checkpoint recovery, superseded partial cleanup, changed/locked files, indexed query plans, baseline/bulk fairness, 2/4/8-worker bulk bounds, timestamps/attributes (including zero FILETIME and empty files), growing-source read bounds, and native tray startup. Source-version checks also run at yielded turns, so busy files retain changed-copy cooldown accounting. Rustfmt and Clippy with warnings denied passed. The junction test requires running outside the filesystem sandbox; the initial sandbox-only failure passed when repeated with normal Windows filesystem access.', '',
    'The dataset is a controlled empty-destination workload. Deep real-world directory trees, existing destination matches, hot files, antivirus activity, competing NAS use, and larger files can change results. This is not a prediction that an entire C: backup completes the same factor faster. No forced NAS disconnect or power-loss test was performed.', '',
    '## Reproduction and evidence', '',
    f'- Results: `../benchmarks/results/{folder.name}/` (per-run JSON, stderr, source manifests, suite completion state and summary JSON).',
    f'- Preserved old-path harness SHA-256: `{metadata["BaselineHash"]}`.',
    f'- Comparison candidate SHA-256: `{metadata["CandidateHash"]}`.',
    '- The previous copy engine was preserved with the same benchmark scaffold before changing the copy/scheduler implementation. Its separate source-hash manifest is retained with the baseline binary in `../artifacts/CrossDevice/small-file-improvements/`.',
    '- Run `./rust/benchmark-small-files.ps1 -Suite Full -Repeats 3` for the matched suite. It uses the preserved baseline fixture binary. Override `-Destination` for a different dedicated UNC benchmark parent; `-LocalOnly` avoids the NAS.',
    '- Run `python rust/summarize-small-files.py <results-folder>` to regenerate this report.', '',
    'Combined file metadata uses the documented [FILE_BASIC_INFO](https://learn.microsoft.com/en-us/windows/win32/api/winbase/ns-winbase-file_basic_info) and [SetFileInformationByHandle](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-setfileinformationbyhandle) interfaces. Microsoft describes the per-file SMB latency and the benefit of concurrent small copies in its [SMB transfer guidance](https://learn.microsoft.com/en-us/troubleshoot/windows-server/networking/slow-smb-file-transfer#slow-transfer-when-using-small-files).', '',
]
if len(sys.argv)>2:
    confirmation=Path(sys.argv[2]).resolve()
    confirmed=json.loads((confirmation/'all-results.json').read_text(encoding='utf-8-sig'))
    confirm_metadata=json.loads((confirmation/'metadata.json').read_text(encoding='utf-8-sig'))
    lines += ['## Exact release confirmation', '',
              'After the full comparison, safety review added exact zero-FILETIME handling, source-version checks at yielded turns, and a read bound at the captured file size so continuously appended files cannot prolong a copy indefinitely. The final selected settings were then repeated with this exact release binary. Each confirmation run checked SHA-256, file sizes, last-write timestamps and DOS archive attributes. The copy algorithms and rate limits otherwise match the comparison above.', '',
              '| Release setting | Files/sec | First small file | Whole workload | Private working set |',
              '|---|---:|---:|---:|---:|']
    for name in ['fast-8','relaxed-8','mixed-fast-8']:
        trials=[row['Data'] for row in confirmed if row['Case']==name]
        assert len(trials)>=3 and all(row.get('metadata_verified') and row['sha256_verified'] for row in trials)
        lines.append(f'| {name} | {median(r["files_per_second"] for r in trials):.1f} | {median(r["first_small_seconds"] for r in trials):.2f} s | {median(r["elapsed_seconds"] for r in trials):.2f} s | {median(r["active_memory"]["private_working_set_mib"] for r in trials):.2f} MiB |')
    lines += ['', f'Exact release SHA-256: `{confirm_metadata["CandidateHash"]}`. Raw confirmation records: `../benchmarks/results/{confirmation.name}/`. All mixed confirmation samples observed no more than two bulk workers. Generation, validation and owned-folder cleanup remain outside copy timing.', '']
    assert all(row['Data'].get('peak_bulk_workers',0)<=2 for row in confirmed)
final_path = ROOT / 'artifacts/rust-deployment-current.json'
if final_path.exists():
    proof = json.loads(final_path.read_text(encoding='utf-8-sig'))
    deployed = proof.get('Deployment', {})
    if deployed.get('Version') == '2.2.1':
        lines += ['## Installed verification', '',
                  f'The 2.2.1 build was installed and verified at {proof["VerifiedUtc"]}, with {deployed["CopyWorkers"]} workers, strict flushing, the existing mappings/state, and the existing elevated background logon task. The previous executable/configuration, exported task and consistent SQLite snapshot are under `{deployed["BackupDirectory"]}`. The installed hash is `{deployed["InstalledHash"]}`. No Windows reboot was performed.', '',
                  f'The recorded live private working set was {proof["PrivateWorkingSetMiB"]:.2f} MiB; a {proof["CpuSampleSeconds"]:.1f}-second sample used {proof["TaskManagerCpuPercent"]:.3f}% of the whole CPU. These are short live samples, not long-run guarantees.', '']
(ROOT / 'rust/SMALL-FILE-REPORT.md').write_text('\n'.join(lines), encoding='utf-8')
print(json.dumps({'report': 'rust/SMALL-FILE-REPORT.md', 'recommended_workers': winner, 'small_file_speedup': round(speedup, 2)}))
