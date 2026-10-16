"""Summarize completed trials without mixing workloads or feature profiles."""
import csv
import json
import statistics
from pathlib import Path

ROOT = Path(__file__).resolve().parent
RESULTS = ROOT / 'results'
groups = []
for results in sorted(RESULTS.glob('results-*/all-results.json')):
    if 'pilot' in results.parent.name:
        continue
    rows = json.loads(results.read_text(encoding='utf-8-sig'))
    if isinstance(rows, dict):
        rows = [rows]
    for case, mode in dict.fromkeys((r['Case'], r['Mode']) for r in rows):
        subset = [r for r in rows if r['Case'] == case and r['Mode'] == mode]
        def median(key, default=None):
            values = [r[key] for r in subset if key in r and r[key] is not None]
            return statistics.median(values) if values else default
        details = {}
        for key in dict.fromkeys(k for r in subset for k in r['Details']):
            if key.startswith('delay_attempt_'):
                continue
            details[key] = statistics.median(r['Details'][key] for r in subset if key in r['Details'])
        steady_per_job = [r['Details']['steady_cpu_ms'] / r['Details']['steady_jobs'] for r in subset
                          if r['Details'].get('steady_jobs', 0) > 0]
        groups.append(dict(
            suite=results.parent.name, case=case, mode=mode, n=len(subset),
            note=('Superseded filter semantics; use results-filter for the final alternate-stream-only filter.'
                  if case == 'journal-filter' and 'results-full-' in results.parent.name else
                  'Initial admission control; use results-workers for strict worker isolation.'
                  if case == 'copy-small' and mode == 'no-batching' and 'results-ablations-' in results.parent.name else ''),
            median_ms=median('ElapsedMs'), min_ms=min(r['ElapsedMs'] for r in subset), max_ms=max(r['ElapsedMs'] for r in subset),
            median_cpu_ms=median('CpuMs'),
            cpu_ms_per_job=statistics.median(r['CpuMs'] / r['Jobs'] for r in subset if r['Jobs']) if any(r['Jobs'] for r in subset) else None,
            steady_cpu_ms_per_job=statistics.median(steady_per_job) if steady_per_job else None,
            allocation_mib=median('AllocatedBytes') / 1048576,
            active_resident_mib=median('ActiveWorkingMiB'), active_private_mib=median('ActivePrivateMiB'),
            settled_resident_mib=median('WorkingMiB'), settled_private_mib=median('PrivateMiB'),
            write_mib=median('WriteBytes') / 1048576, write_operations=median('WriteOperations'), details=details))
(RESULTS / 'summary.json').write_text(json.dumps(groups, indent=2), encoding='utf-8')
with (RESULTS / 'summary.csv').open('w', newline='', encoding='utf-8') as stream:
    fields = [key for key in groups[0] if key != 'details']
    writer = csv.DictWriter(stream, fieldnames=fields, extrasaction='ignore')
    writer.writeheader()
    writer.writerows(groups)
print(f'{len(groups)} grouped results written to results/summary.json and results/summary.csv')
