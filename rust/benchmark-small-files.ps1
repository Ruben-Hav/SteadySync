param(
    [ValidateRange(1,5)][int]$Repeats=3,
    [ValidateSet('Pilot','Full','Final')][string]$Suite='Full',
    [string]$Destination='\\nas\Backups\MyPC\SteadySyncBenchmarks',
    [switch]$LocalOnly
)
$ErrorActionPreference='Stop'
$projectRoot=Split-Path -Parent $PSScriptRoot
$baseline=Join-Path $projectRoot 'artifacts\CrossDevice\small-file-improvements\baseline-instrumented.exe'
$candidate=Join-Path $PSScriptRoot 'target\release\steadysync-rust.exe'
$results=Join-Path $projectRoot ('benchmarks\results\small-files-'+(Get-Date -Format 'yyyyMMdd-HHmmss'))
$env:STEADYSYNC_TEST_ROOT=Join-Path $projectRoot 'artifacts\CrossDevice\rust-speed-tests'
New-Item -ItemType Directory -Path $results,$env:STEADYSYNC_TEST_ROOT -Force | Out-Null
$cases=@(
    @{Name='baseline-2';Exe=$baseline;Args=@('--legacy','--workers','2')},
    @{Name='fast-2';Exe=$candidate;Args=@('--workers','2')},
    @{Name='fast-4';Exe=$candidate;Args=@('--workers','4')}
)
if($Suite -eq 'Full') {
    $cases+=@(
        @{Name='fast-8';Exe=$candidate;Args=@('--workers','8')},
        @{Name='metadata-control-4';Exe=$candidate;Args=@('--workers','4','--legacy-metadata')},
        @{Name='relaxed-4';Exe=$candidate;Args=@('--workers','4','--relaxed-small-files')},
        @{Name='mixed-baseline-2';Exe=$baseline;Args=@('--legacy','--workers','2','--mixed','--files','256')},
        @{Name='mixed-fast-2';Exe=$candidate;Args=@('--workers','2','--mixed','--files','256')},
        @{Name='mixed-fast-4';Exe=$candidate;Args=@('--workers','4','--mixed','--files','256')}
    )
}
if($Suite -eq 'Final') {
    $cases=@(
        @{Name='fast-8';Exe=$candidate;Args=@('--workers','8')},
        @{Name='relaxed-8';Exe=$candidate;Args=@('--workers','8','--relaxed-small-files')},
        @{Name='mixed-fast-8';Exe=$candidate;Args=@('--workers','8','--mixed','--files','256')}
    )
}
$task=Get-ScheduledTask -TaskName SteadySync
$wasRunning=$task.State -eq 'Running'
$records=[Collections.Generic.List[object]]::new()
try {
    if($wasRunning) {
        Stop-ScheduledTask -TaskName SteadySync
        $deadline=(Get-Date).AddSeconds(20)
        while(@(Get-Process -Name SteadySync -ErrorAction SilentlyContinue).Count -gt 0) {
            if((Get-Date)-gt$deadline){throw 'Installed engine did not stop; benchmark aborted.'}
            Start-Sleep -Milliseconds 100
        }
    }
    [pscustomobject]@{
        DateUtc=[DateTime]::UtcNow.ToString('o'); BaselineHash=(Get-FileHash -LiteralPath $baseline).Hash
        CandidateHash=(Get-FileHash -LiteralPath $candidate).Hash; PausedInstalledTask=$wasRunning
        LocalOnly=[bool]$LocalOnly; Destination=if($LocalOnly){$null}else{$Destination}; Suite=$Suite
        Sources=@(Get-ChildItem (Join-Path $PSScriptRoot 'src') -Recurse -File | ForEach-Object {
            [pscustomobject]@{Path=$_.FullName;Sha256=(Get-FileHash -LiteralPath $_.FullName).Hash}
        })
    } | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath (Join-Path $results 'metadata.json') -Encoding utf8
    for($trial=0;$trial-lt$Repeats;$trial++) {
        # Reverse run order on alternate repetitions to reduce warm-cache/order bias.
        $order=@($cases)
        if($trial%2-eq1){[array]::Reverse($order)}
        foreach($case in $order) {
            $args=@('--speed-benchmark','--size','4096','--rate','10','--file-limit','2000')
            if($case.Name-notlike'mixed-*'){$args+=@('--files',$(if($Suite-eq'Pilot'){'512'}else{'256'}))}
            $args+=$case.Args
            if(-not$LocalOnly){$args+=@('--benchmark-destination',('"'+$Destination+'"'))}
            $stdout=Join-Path $results ($case.Name+'-'+$trial+'.json')
            $stderr=Join-Path $results ($case.Name+'-'+$trial+'.stderr.txt')
            $process=Start-Process -FilePath $case.Exe -ArgumentList $args -WindowStyle Hidden -PassThru -RedirectStandardOutput $stdout -RedirectStandardError $stderr
            if(-not$process.WaitForExit(240000)){$process.Kill();throw ('Benchmark timed out: '+$case.Name)}
            if($process.ExitCode-ne0){throw ($case.Name+': '+(Get-Content -LiteralPath $stderr -Raw))}
            $data=Get-Content -LiteralPath $stdout -Raw | ConvertFrom-Json
            if(-not$data.sha256_verified){throw 'Benchmark did not verify content.'}
            $records.Add([pscustomobject]@{Case=$case.Name;Trial=$trial;Data=$data})
            $records | ConvertTo-Json -Depth 10 | Set-Content -LiteralPath (Join-Path $results 'all-results.json') -Encoding utf8
            Write-Output ('{0} trial {1}: {2:N2} s, {3:N1} files/s, first small {4:N2} s, private WS {5:N2} MiB' -f $case.Name,$trial,$data.elapsed_seconds,$data.files_per_second,$data.first_small_seconds,$data.active_memory.private_working_set_mib)
        }
    }
    Write-Output ('Results: '+$results)
} finally {
    if($wasRunning){Start-ScheduledTask -TaskName SteadySync}
    [pscustomobject]@{FinishedUtc=[DateTime]::UtcNow.ToString('o');TaskState=[string](Get-ScheduledTask -TaskName SteadySync).State;CompletedRuns=$records.Count} |
        ConvertTo-Json | Set-Content -LiteralPath (Join-Path $results 'completion.json') -Encoding utf8
}
