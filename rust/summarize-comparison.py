"""Regenerate the Rust validation report from retained local comparison records."""
import hashlib
import json
import statistics
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
EXE = ROOT / 'artifacts/releases/2.2.0-rust/steadysync-rust.exe'


def read(path):
    text = path.read_text(encoding='utf-8-sig')
    return json.loads(text[text.index('{'):])


pairs = []
earlier_pairs = []
current_sha = hashlib.sha256(EXE.read_bytes()).hexdigest()
for folder in sorted((ROOT / 'benchmarks/results').glob('rust-port-*')):
    for rust_path in folder.glob('rust-*.json'):
        trial = rust_path.stem.removeprefix('rust-')
        if not trial.isdecimal():
            continue
        reference_path = folder / f'csharp-aot-{trial}.json'
        try:
            rust = read(rust_path)
            csharp = read(reference_path)
        except (OSError, ValueError):
            continue
        if not rust.get('tray_included') or csharp.get('Case') != 'copy-steady-tray':
            continue
        if rust.get('dataset_sha256') != csharp.get('DatasetSha256'):
            raise ValueError(f'Dataset mismatch: {folder.name}, trial {trial}')
        if (folder / 'metadata.json').exists():
            metadata = read(folder / 'metadata.json')
            if metadata['rustSha256'].lower() != current_sha:
                earlier_pairs.append(dict(folder=folder.name, seconds=rust['elapsed_ms']/1000))
                continue
        else:
            earlier_pairs.append(dict(folder=folder.name, seconds=rust['elapsed_ms']/1000))
            continue
        pairs.append(dict(folder=folder.name, trial=trial, rust=rust, csharp=csharp,
                          manifested=(folder / 'metadata.json').exists()))

if len(pairs) < 3:
    raise ValueError('Collect at least three complete tray-enabled pairs before generating this report.')


def median(fn, mode):
    return statistics.median(fn(p[mode]) for p in pairs)


r_mem = median(lambda d: d['active_memory']['private_working_set_mib'], 'rust')
c_mem = median(lambda d: d['ActivePrivateWorkingMiB'], 'csharp')
r_elapsed = median(lambda d: d['elapsed_ms'] / 1000, 'rust')
c_elapsed = median(lambda d: d['ElapsedMs'] / 1000, 'csharp')
r_cpu = median(lambda d: d['steady_cpu_ms_per_file'], 'rust')
c_cpu = median(lambda d: d['Details']['steady_cpu_ms'] / d['Details']['steady_jobs'], 'csharp')
rust_range = [p['rust']['elapsed_ms'] / 1000 for p in pairs]
csharp_range = [p['csharp']['ElapsedMs'] / 1000 for p in pairs]
raw = sorted({p['folder'] for p in pairs})
manifested = sum(p['manifested'] for p in pairs)
sha = hashlib.sha256(EXE.read_bytes()).hexdigest().upper()
deployment_path = ROOT / 'artifacts/CrossDevice/deployment-backups/20261016-202242-rust/live-verification.json'
deployment = read(deployment_path) if deployment_path.exists() else {}
installed = deployment.get('Deployment', {})
live_verified = (
    installed.get('Status') == 'installed'
    and installed.get('InstalledHash') == sha
    and deployment.get('TaskState') == 'Running'
)
live_note = 'A live whole-drive/NAS run remains unverified.'
acceptance = 'The read-only C: volume probe returned Win32 error 5 (access denied) because this tool session is not elevated. Live MFT/USN volume enumeration, an extended whole-C: scan, production database migration, real SMB interruption/reconnect, and NAS power-loss behavior have not been exercised with this build. The native APIs and persistent state code are implemented; administrator-level live acceptance is still required before treating this as a verified production replacement.'
installation = 'The existing C# installation and startup action have not been replaced. No Rust process has been started against the production NAS destinations. Foreground/background mode and the existing TOML keys are implemented; the release also refuses a write run while the older `SteadySync.exe` is present.'
if live_verified:
    live_note = f'The matching Rust build was installed and verified against the production C: and D: mappings at {deployment["VerifiedUtc"]}; extended whole-drive acceptance remains incomplete.'
    acceptance = 'The elevated startup task opened both production NTFS volumes, continued the existing SQLite state without resetting baseline cursors, advanced both USN positions, and completed additional copies to both NAS mappings. An extended whole-drive scan, forced SMB interruption/reconnect, and NAS power-loss behavior remain untested. The earlier unelevated volume-probe denial was a token limitation; production startup uses the existing highest-privilege user task.'
    installation = f'The installed executable hash matches the staged Rust build. The enabled elevated logon task launches it with the existing configuration and `--minimized`; its three-day execution limit was removed. Configuration hashes matched before/after deployment. The previous C# executable, exported startup task, and a consistent SQLite backup (`quick_check=ok`, 346,999 jobs) are retained under `../artifacts/CrossDevice/deployment-backups/20261016-202242-rust/`. A startup-entry audit found no other SteadySync entry. At the recorded verification, private working set was {deployment["PrivateWorkingSetMiB"]:.2f} MiB, total working set {deployment["TotalWorkingSetMiB"]:.2f} MiB, and private commit {deployment["PrivateCommitMiB"]:.2f} MiB. This is a short live snapshot, not a long-run memory guarantee. An actual Windows reboot was not performed. Evidence is in `../artifacts/rust-deployment-current.json`.'
lines = [
    '# Rust port validation — 16 October 2026', '',
    f'The Rust implementation is staged in `../artifacts/releases/2.2.0-rust/`. In the local tray-enabled comparison it used **{r_mem:.1f} MiB of private working-set RAM versus {c_mem:.1f} MiB for C# AOT**, a {(1-r_mem/c_mem)*100:.1f}% reduction. Median copy times were {r_elapsed:.2f} and {c_elapsed:.2f} seconds respectively. These are local workload results. {live_note}', '',
    '## Matched local comparison', '',
    f'{len(pairs)} complete pairs, both with the native tray active. Each copied and SHA-256 verified 8,192 files of 16 KiB, using the same Random(42) payload, 32-directory layout, two workers, 10 MiB/s and 250 files/s limits, FULL SQLite WAL durability, and 32 MiB copy checkpoints. Dataset hashes match. Later repeat order alternates Rust/C# and C#/Rust.', '',
    '| Metric, median | C# 2.2 AOT / Windows pool | Rust 2.2 |',
    '|---|---:|---:|',
    f'| Task Manager-style private working set | {c_mem:.2f} MiB | {r_mem:.2f} MiB |',
    f"| Total working set | {median(lambda d:d['ActiveWorkingMiB'], 'csharp'):.2f} MiB | {median(lambda d:d['active_memory']['total_working_set_mib'], 'rust'):.2f} MiB |",
    f"| Private committed memory | {median(lambda d:d['ActivePrivateMiB'], 'csharp'):.2f} MiB | {median(lambda d:d['active_memory']['private_commit_mib'], 'rust'):.2f} MiB |",
    f'| Copy elapsed time | {c_elapsed:.2f} s | {r_elapsed:.2f} s |',
    f'| Files per second | {8192/c_elapsed:.1f} | {8192/r_elapsed:.1f} |',
    f'| Steady CPU time per copied file | {c_cpu:.3f} ms | {r_cpu:.3f} ms |', '',
    f'Elapsed ranges: C# {min(csharp_range):.2f}–{max(csharp_range):.2f} s; Rust {min(rust_range):.2f}–{max(rust_range):.2f} s. The slow Rust run is retained: median throughput is similar, but these samples do not establish equivalent tail latency. The CPU measure excludes the first five seconds. This is a comparison of the complete implementations and their bindings/library versions, not an isolation of language/compiler cost.', '',
    'Private working set is the closest match to Task Manager’s usual Memory column. Total working set also includes shareable pages; private commit is a different measure. Do not add these figures. Windows file-cache use is outside the process figure. Real journal/MFT discovery buffers, path distributions, backlog composition and SMB behavior can change production memory use.', '',
    'The running installation was paused only for timed suites and restored in each wrapper’s `finally` block. All generated files, test databases and destinations were local beneath `artifacts/CrossDevice/`; no production mappings or state were loaded by benchmark processes.', '',
    f'All {manifested} final pairs have source/binary hash manifests matching the current executable. Earlier revisions are excluded from this table and retained on disk. Their slowest completed Rust GUI run was {max((p["seconds"] for p in earlier_pairs),default=0):.2f} seconds; this outlier remains relevant to latency expectations. One earlier wrapper failed after both processes finished because C# logged a startup message before its JSON. Raw output is preserved, and the wrapper now extracts JSON correctly.', '',
    'Raw result folders (ignored by Git):', '',
    *[f'- `../benchmarks/results/{name}/`' for name in raw], '',
    '## Functional checks', '',
    '- Rustfmt check, Clippy with warnings denied, optimized MSVC build, and all 13 local scenarios passed on Rust 1.91.0.',
    '- Tests cover 2.0 schema upgrade, valid checkpoint retention, unfinished claim recovery, transactional counters/rollback, one-in-eight baseline dispatch, coalescing/filtering, newer-version handoff, cooldown persistence, one/two workers, damaged tails, changing and locked files, missing destinations, cancellation/resume, ignored paths, Unicode/long paths, and native tray initialization/shutdown.',
    '- A real Windows file-ID copy and synchronous file-USN query passed. A local directory junction was opened by identity without following it and excluded from copying. The target remained unchanged.',
    '- The status panel was rendered through its actual Win32/GDI drawing code to a local bitmap and visually checked. It retains a dark, read-only native panel and the monochrome tray glyph.',
    '- C# AOT and Rust both read the same Rust-upgraded local database and reported its retained retry. Production state/configuration and the installed executable are kept separate from these fixtures.', '',
    '## Remaining acceptance scope', '',
    acceptance, '',
    installation, '',
    'The MSVC executable imports `VCRUNTIME140.dll`, so a target PC needs the Microsoft Visual C++ x64 runtime. SQLite is bundled into the executable, and no .NET host or separate SQLite DLL is required.', '',
    '## Build identification and reproduction', '',
    f'- Rust executable: {EXE.stat().st_size/1048576:.2f} MiB.',
    f'- Rust executable SHA-256: `{sha}`.',
    '- Dependencies and versions are pinned in `Cargo.lock`. Build settings are in `Cargo.toml`.',
    '- See `README.md` for build/test commands and `compare.ps1 -Repeats 3 -PauseInstalledTask -WithTray` for the matched comparison.',
    '- Run `python rust/summarize-comparison.py` from the repository root to regenerate this report from retained results.', '',
]
(ROOT / 'rust/PORT-VALIDATION.md').write_text('\n'.join(lines), encoding='utf-8')
print(f'Wrote rust/PORT-VALIDATION.md from {len(pairs)} pairs.')
