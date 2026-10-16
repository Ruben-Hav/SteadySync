param([ValidateRange(1,5)][int]$Repeats=3,[switch]$PauseInstalledTask,[switch]$WithTray)
$ErrorActionPreference='Stop'
$projectRoot=Split-Path -Parent $PSScriptRoot
$rust=Join-Path $PSScriptRoot 'target\release\steadysync-rust.exe'
$reference=Join-Path $projectRoot 'artifacts\reference-bench-aot\SteadySync.Benchmarks.exe'
if(-not (Test-Path -LiteralPath $rust) -or -not (Test-Path -LiteralPath $reference)){throw 'Build the Rust release and reference C# AOT benchmark first.'}
$outputRoot=Join-Path $projectRoot ('benchmarks\results\rust-port-'+(Get-Date -Format 'yyyyMMdd-HHmmss'))
$dataset=Join-Path $projectRoot 'artifacts\CrossDevice\rust-comparison'
$env:STEADYSYNC_TEST_ROOT=$dataset
$env:TEMP=Join-Path $projectRoot 'artifacts\CrossDevice\rust-temp'
$env:TMP=$env:TEMP
New-Item -ItemType Directory -Path $outputRoot,$dataset,$env:TEMP -Force | Out-Null
$task=Get-ScheduledTask -TaskName SteadySync -ErrorAction SilentlyContinue
$wasRunning=$PauseInstalledTask -and $null -ne $task -and $task.State -eq 'Running'
$records=[Collections.Generic.List[object]]::new()
try {
    if($wasRunning){
        Stop-ScheduledTask -TaskName SteadySync
        $deadline=[DateTime]::UtcNow.AddSeconds(15)
        while((Get-ScheduledTask -TaskName SteadySync).State -eq 'Running'){
            if([DateTime]::UtcNow -gt $deadline){throw 'Installed task did not stop; comparison aborted.'}
            Start-Sleep -Milliseconds 100
        }
    }
    for($trial=0;$trial -lt $Repeats;$trial++){
        $order=if($trial%2 -eq 0){@('rust','csharp-aot')}else{@('csharp-aot','rust')}
        foreach($mode in $order){
            $stdout=Join-Path $outputRoot ($mode+'-'+$trial+'.json')
            $stderr=Join-Path $outputRoot ($mode+'-'+$trial+'.stderr.txt')
            if($mode -eq 'rust'){$exe=$rust;$arguments=@('--benchmark');if($WithTray){$arguments+='--tray'}}else{$exe=$reference;$case=if($WithTray){'copy-steady-tray'}else{'copy-steady'};$arguments=@($case,'all','2',('"'+$dataset+'"'))}
            $process=Start-Process -FilePath $exe -ArgumentList $arguments -WorkingDirectory $projectRoot -WindowStyle Hidden -PassThru -RedirectStandardOutput $stdout -RedirectStandardError $stderr
            if(-not $process.WaitForExit(180000)){$process.Kill();throw ('Benchmark timed out: '+$mode)}
            if($process.ExitCode -ne 0){throw ('Benchmark failed: '+$mode+' '+(Get-Content -LiteralPath $stderr -Raw))}
            $rawOutput=Get-Content -LiteralPath $stdout -Raw
            $jsonStart=$rawOutput.IndexOf('{')
            if($jsonStart -lt 0){throw ('Benchmark returned no JSON: '+$mode)}
            Copy-Item -LiteralPath $stdout -Destination (Join-Path $outputRoot ($mode+'-'+$trial+'.stdout.txt'))
            $data=$rawOutput.Substring($jsonStart) | ConvertFrom-Json
            $data | ConvertTo-Json -Depth 12 | Set-Content -LiteralPath $stdout -Encoding UTF8
            $payloadHash=if($mode -eq 'rust'){$data.dataset_sha256}else{$data.DatasetSha256}
            if(-not $payloadHash){throw 'Comparison binary is missing its dataset hash; rebuild it.'}
            if($records.Count -gt 0){
                $first=$records[0];$firstHash=if($first.Mode -eq 'rust'){$first.Data.dataset_sha256}else{$first.Data.DatasetSha256}
                if($payloadHash -ne $firstHash){throw 'Rust and C# generated different payloads.'}
            }
            $record=[pscustomobject]@{Mode=$mode;Trial=$trial;Data=$data}
            $records.Add($record)
            $records | ConvertTo-Json -Depth 12 | Set-Content -LiteralPath (Join-Path $outputRoot 'all-results.json') -Encoding UTF8
            $elapsed=if($mode -eq 'rust'){$data.elapsed_ms}else{$data.ElapsedMs}
            Write-Output ('{0} trial {1}: {2:N2} s' -f $mode,$trial,($elapsed/1000))
        }
    }
    if(-not $WithTray){
    $guiOut=Join-Path $outputRoot 'rust-with-tray.json'
    $guiError=Join-Path $outputRoot 'rust-with-tray.stderr.txt'
    $process=Start-Process -FilePath $rust -ArgumentList @('--benchmark','--tray') -WorkingDirectory $projectRoot -WindowStyle Hidden -PassThru -RedirectStandardOutput $guiOut -RedirectStandardError $guiError
    if(-not $process.WaitForExit(180000)){$process.Kill();throw 'Tray benchmark timed out.'}
    if($process.ExitCode -ne 0){throw ('Tray benchmark failed: '+(Get-Content -LiteralPath $guiError -Raw))}
    }
    [ordered]@{
        dateUtc=[DateTime]::UtcNow.ToString('o')
        rustSha256=(Get-FileHash -LiteralPath $rust -Algorithm SHA256).Hash
        referenceSha256=(Get-FileHash -LiteralPath $reference -Algorithm SHA256).Hash
        installedTaskPaused=[bool]$wasRunning
        localOnly=$true
        trayIncluded=[bool]$WithTray
        workload='8192 files, 16 KiB, Random(42), 32 directories, 2 workers, 10 MiB/s, 250 files/s'
        sources=@(Get-ChildItem (Join-Path $PSScriptRoot 'src') -File -Recurse | ForEach-Object {[pscustomobject]@{Path=[IO.Path]::GetRelativePath($PSScriptRoot,$_.FullName);Sha256=(Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash}})
        cargoLockSha256=(Get-FileHash -LiteralPath (Join-Path $PSScriptRoot 'Cargo.lock') -Algorithm SHA256).Hash
        referenceSources=@(@(Get-ChildItem (Join-Path $projectRoot 'src\SteadySync') -File -Filter '*.cs') + @(Get-Item (Join-Path $projectRoot 'benchmarks\BenchmarkRunner.cs')) | ForEach-Object {[pscustomobject]@{Path=[IO.Path]::GetRelativePath($projectRoot,$_.FullName);Sha256=(Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash}})
    } | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath (Join-Path $outputRoot 'metadata.json') -Encoding UTF8
    Write-Output ('Results: '+$outputRoot)
} finally {
    if($wasRunning){Start-ScheduledTask -TaskName SteadySync}
}
