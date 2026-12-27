param([switch]$Test, [switch]$InteractiveTests)
$ErrorActionPreference = 'Stop'
$projectRoot = Split-Path -Parent $PSScriptRoot
$cargoCommand = Get-Command cargo -ErrorAction SilentlyContinue
$cargoPath = if ($cargoCommand) { $cargoCommand.Source } else { Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe' }
if (-not (Test-Path -LiteralPath $cargoPath)) { throw 'Install the Rust MSVC toolchain first.' }
$env:PATH = (Split-Path -Parent $cargoPath) + ';' + $env:PATH
if (-not $env:CARGO_HOME) { $env:CARGO_HOME = Join-Path $projectRoot 'artifacts\cargo' }
$env:STEADYSYNC_TEST_ROOT = Join-Path $projectRoot 'artifacts\CrossDevice\rust-tests'
$env:TEMP = Join-Path $projectRoot 'artifacts\CrossDevice\rust-temp'
$env:TMP = $env:TEMP
New-Item -ItemType Directory -Path $env:TEMP -Force | Out-Null
$manifest = Join-Path $PSScriptRoot 'Cargo.toml'
& $cargoPath build --manifest-path $manifest --release --locked
if ($LASTEXITCODE -ne 0) { throw 'Rust release build failed.' }
if ($Test) {
    & $cargoPath test --manifest-path $manifest --locked -- --test-threads=1
    if ($LASTEXITCODE -ne 0) { throw 'Rust tests failed.' }
}
$binary = Join-Path $PSScriptRoot 'target\release\steadysync-rust.exe'
if ($InteractiveTests) {
    & $binary --self-test
    if ($LASTEXITCODE -ne 0) { throw 'Interactive Rust self-tests failed.' }
}
$version = (Get-Item -LiteralPath $binary).VersionInfo.ProductVersion
$package = Join-Path $projectRoot "artifacts\releases\$version-rust"
New-Item -ItemType Directory -Path $package -Force | Out-Null
Copy-Item -LiteralPath $binary -Destination (Join-Path $package 'steadysync-rust.exe')
# The same engine without a console window: the one to start at sign-in.
Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'target\release\steadysync-background.exe') -Destination (Join-Path $package 'SteadySync.exe')
Copy-Item -LiteralPath (Join-Path $projectRoot 'config.example.toml') -Destination $package
Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'README.md') -Destination $package
Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'VALIDATION.md') -Destination $package
foreach($report in @('SMALL-FILE-REPORT.md','PORT-VALIDATION.md')) {
    if(Test-Path -LiteralPath (Join-Path $PSScriptRoot $report)) {
        Copy-Item -LiteralPath (Join-Path $PSScriptRoot $report) -Destination $package
    }
}
Write-Output ('Staged Rust package: ' + $package)
