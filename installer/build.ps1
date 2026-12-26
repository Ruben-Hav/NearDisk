# Builds dist\NearDisk-Setup.exe. Needs Rust, LLVM, Python and Inno Setup 6.
$ErrorActionPreference = 'Stop'
Set-Location "$PSScriptRoot\.."
New-Item -ItemType Directory -Force dist | Out-Null

$winfsp = 'https://github.com/winfsp/winfsp/releases/download/v2.2/winfsp-2.2.26323.msi'
$hash = '36ce01f9eedbbe6842b7fb4bedc79d7d4f71983e8aceb6877b46a07b331c7e19'
if (-not (Test-Path dist\winfsp.msi)) { Invoke-WebRequest $winfsp -OutFile dist\winfsp.msi -UseBasicParsing }
if ((Get-FileHash dist\winfsp.msi -Algorithm SHA256).Hash -ne $hash) {
    Remove-Item dist\winfsp.msi
    throw 'The WinFsp installer is not the expected file.'
}

cargo build --release --locked
if ($LASTEXITCODE) { throw 'The build failed.' }
python installer\licenses.py dist\THIRD-PARTY.txt
if ($LASTEXITCODE) { throw 'Collecting licenses failed.' }

$iscc = (Get-Command iscc -ErrorAction SilentlyContinue).Source
if (-not $iscc) { $iscc = "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe" }
& $iscc /Qp installer\neardisk.iss
if ($LASTEXITCODE) { throw 'Making the installer failed.' }
