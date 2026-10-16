$ErrorActionPreference = 'Stop'
$project = Join-Path $PSScriptRoot 'SteadySync.Benchmarks.csproj'
foreach ($mode in @('baseline','candidate','aot','aot-portable')) {
    $arguments = @('publish',$project,'-c','Release',('-p:BaseIntermediateOutputPath=obj/' + $mode + '/'),
        ('-p:OutputPath=bin/' + $mode + '/'),'-o',(Join-Path $PSScriptRoot ('out-' + $mode)))
    if ($mode -eq 'baseline') { $arguments += '-p:Baseline=true' }
    if ($mode -like 'aot*') { $arguments += '-p:PublishAot=true' }
    if ($mode -eq 'aot-portable') { $arguments += '-p:UseWindowsThreadPool=false' }
    & dotnet @arguments
    if ($LASTEXITCODE -ne 0) { throw ('Build failed: ' + $mode) }
}
