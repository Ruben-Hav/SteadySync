# SteadySync benchmarks

The measured decisions are in [REPORT.md](REPORT.md). The benchmark runner and
the original 2.1.1 source in `baseline-src/` are retained for comparison.

From the repository root, build the benchmark executables with:

```powershell
.\benchmarks\build-benchmarks.ps1
```

This recreates `out-baseline/`, `out-candidate/`, `out-aot/` and
`out-aot-portable/`. Native AOT requires the Visual Studio C++ build tools and
Windows SDK. Generated binaries and intermediate files are ignored by Git.

Run a suite from an elevated PowerShell:

```powershell
.\benchmarks\run-benchmarks.ps1 -Suite full -Repeats 5
```

The runner pauses the known installed SteadySync task for the suite and restores
it in `finally` if it was running. It uses local test data under `CrossDevice/`.
It does not load production mappings or the production state database.

Raw measurements go into `results/results-<suite>-<timestamp>/`. The existing
measurements, validation records and installation snapshot are retained under
`results/`. This directory is ignored because it contains machine-specific data.
Build output and temporary test datasets can be deleted and recreated.

To regenerate summaries and the report from retained measurements:

```powershell
python .\benchmarks\summarize.py
python .\benchmarks\write_report.py
```

The report generator uses all of the original comparison suites. A fresh clone
must collect those suites before regenerating the complete report.
