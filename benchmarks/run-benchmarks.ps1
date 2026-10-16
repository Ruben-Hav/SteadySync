param(
    [ValidateSet('pilot','full','ablations','confirm','steady','workers','pools','filter')][string]$Suite = 'full',
    [int]$Repeats = 5,
    [ValidateSet('candidate','aot')][string]$FeatureBuild = 'candidate'
)
$ErrorActionPreference = 'Stop'
$benchmarkRoot = $PSScriptRoot
$datasetRoot = Join-Path $benchmarkRoot 'CrossDevice\runs'
$resultsRoot = Join-Path (Join-Path $benchmarkRoot 'results') ('results-' + $Suite + '-' + (Get-Date -Format 'yyyyMMdd-HHmmss'))
New-Item -ItemType Directory -Path $datasetRoot,$resultsRoot -Force | Out-Null
$env:TEMP = Join-Path $benchmarkRoot 'CrossDevice\temp'
$env:TMP = $env:TEMP
New-Item -ItemType Directory -Path $env:TEMP -Force | Out-Null
$records = [Collections.Generic.List[object]]::new()
$cases = if ($Suite -eq 'pilot') { @('queue','copy-small','cooldown') } elseif ($Suite -eq 'filter') { @('journal-filter') } elseif ($Suite -eq 'pools') { @('copy-small','copy-steady') } elseif ($Suite -eq 'steady') { @('copy-steady') } elseif ($Suite -eq 'workers') { @('copy-small') } elseif ($Suite -eq 'confirm') { @('copy-capped','copy-large','journal-duplicates','journal-unique','cooldown') } elseif ($Suite -eq 'ablations') { @('queue','copy-small','journal-duplicates','journal-unique') } else { @('status','queue','fairness','journal-duplicates','journal-unique','journal-filter','copy-small','copy-latency','copy-capped','copy-large','cooldown') }
$scheduled = Get-ScheduledTask -TaskName SteadySync -ErrorAction SilentlyContinue
$wasRunning = $null -ne $scheduled -and $scheduled.State -eq 'Running'
if ($null -eq $scheduled -and (Get-Process -Name SteadySync -ErrorAction SilentlyContinue)) {
    throw 'A live SteadySync process exists without the known scheduled task; stop it before timed tests.'
}
$metadata = [ordered]@{
    startedUtc = [DateTime]::UtcNow.ToString('o')
    suite = $Suite
    repeats = $Repeats
    featureBuild = $FeatureBuild
    logicalProcessors = [Environment]::ProcessorCount
    os = [Environment]::OSVersion.VersionString
    binaries = @('baseline','candidate','aot') | ForEach-Object {
        $binary = Join-Path $benchmarkRoot ('out-' + $_ + '\SteadySync.Benchmarks.exe')
        [pscustomobject]@{ mode = $_; sha256 = (Get-FileHash -LiteralPath $binary -Algorithm SHA256).Hash }
    }
    sources = Get-ChildItem -LiteralPath (Join-Path $benchmarkRoot '..\src\SteadySync') -File -Filter '*.cs' | ForEach-Object {
        [pscustomobject]@{ file = $_.Name; sha256 = (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash }
    }
}
$metadata | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath (Join-Path $resultsRoot 'metadata.json') -Encoding UTF8
try {
    if ($wasRunning) {
        Stop-ScheduledTask -TaskName SteadySync
        $stopDeadline = [DateTime]::UtcNow.AddSeconds(15)
        while ((Get-ScheduledTask -TaskName SteadySync).State -eq 'Running') {
            if ([DateTime]::UtcNow -gt $stopDeadline) { throw 'Live backup did not stop; timed tests aborted.' }
            Start-Sleep -Milliseconds 200
        }
    }
    foreach ($case in $cases) {
        for ($trial = 0; $trial -lt $Repeats; $trial++) {
            $modes = if ($Suite -eq 'pools') { @('aot','aot-portable') } elseif ($Suite -eq 'workers') { @('all','tasks','no-batching') } elseif ($Suite -eq 'ablations') {
                switch ($case) {
                    'queue' { @('all','legacy-index','no-batching','no-counters','cache4','cache8') }
                    'copy-small' { @('all','tasks','no-batching','cache4','cache8') }
                    default { @('all','no-coalescing','no-counters') }
                }
            } else { @('baseline','candidate','aot') }
            # Rotate run order to distribute cache and background-load effects.
            for ($offset = 0; $offset -lt $modes.Count; $offset++) {
                $mode = $modes[($offset + $trial) % $modes.Count]
                $variant = 'all'; $cache = 2; $build = $mode
                if ($Suite -in @('ablations','workers')) {
                    $build = $FeatureBuild; $variant = $mode
                    if ($mode -eq 'cache4') { $cache = 4; $variant = 'all' }
                    if ($mode -eq 'cache8') { $cache = 8; $variant = 'all' }
                }
                $exe = Join-Path $benchmarkRoot ('out-' + $build + '\SteadySync.Benchmarks.exe')
                $stem = '{0}-{1}-{2}' -f $case,$trial,$mode
                $stdout = Join-Path $resultsRoot ($stem + '.json')
                $stderr = Join-Path $resultsRoot ($stem + '.stderr.txt')
                $arguments = @($case,$variant,$cache.ToString(),('"' + $datasetRoot + '"'))
                $process = Start-Process -FilePath $exe -ArgumentList $arguments -WorkingDirectory $benchmarkRoot -WindowStyle Hidden -PassThru -RedirectStandardOutput $stdout -RedirectStandardError $stderr
                if (-not $process.WaitForExit(180000)) { $process.Kill(); throw ('Benchmark timed out: ' + $stem) }
                if ($process.ExitCode -ne 0) { throw ('Benchmark failed: ' + $stem + ': ' + (Get-Content -LiteralPath $stderr -Raw)) }
                $result = Get-Content -LiteralPath $stdout -Raw | ConvertFrom-Json
                if (($build -eq 'baseline' -and $result.Build -ne 'baseline') -or ($build -ne 'baseline' -and $result.Build -ne 'candidate')) { throw 'Build identity mismatch.' }
                $displayMode = if ($Suite -in @('ablations','workers') -and $FeatureBuild -eq 'aot') { 'aot-' + $mode } else { $mode }
                $result | Add-Member -NotePropertyName Mode -NotePropertyValue $displayMode
                $result | Add-Member -NotePropertyName Trial -NotePropertyValue $trial
                $records.Add($result)
                $records | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath (Join-Path $resultsRoot 'all-results.json') -Encoding UTF8
                Write-Output ('{0}: {1:N1} ms, {2:N1} CPU ms, {3:N1} MiB resident' -f $stem,$result.ElapsedMs,$result.CpuMs,$result.WorkingMiB)
            }
        }
    }
} finally {
    if ($wasRunning) { Start-ScheduledTask -TaskName SteadySync }
    Write-Output ('Results: ' + $resultsRoot)
}
