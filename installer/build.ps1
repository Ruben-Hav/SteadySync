# Builds dist\SteadySync-Setup.exe. Needs Rust, the Visual Studio C++ build tools, Python and Inno Setup 6.
$ErrorActionPreference = 'Stop'
Set-Location "$PSScriptRoot\.."
New-Item -ItemType Directory -Force dist | Out-Null

cargo build --manifest-path rust\Cargo.toml --release --locked
if ($LASTEXITCODE) { throw 'The build failed.' }
python installer\licenses.py dist\THIRD-PARTY.txt
if ($LASTEXITCODE) { throw 'Collecting licenses failed.' }

$iscc = (Get-Command iscc -ErrorAction SilentlyContinue).Source
if (-not $iscc) { $iscc = "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe" }
& $iscc /Qp installer\steadysync.iss
if ($LASTEXITCODE) { throw 'Making the installer failed.' }
