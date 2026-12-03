# Builds Model Gateway's installer: the command line (model-gateway.exe, from the repository's
# root crate) and the desktop app (desktop\) in release, then model-gateway.iss with Inno Setup.
#
#   pwsh packaging\inno\build.ps1 [-OutDir <folder>] [-SkipBuild] [-Iscc <ISCC.exe>]
#
# The version is the desktop app's (desktop\Cargo.toml). CARGO_TARGET_DIR is honoured; without
# it each crate builds into its own target folder. The installer is written to -OutDir
# (default: dist\ at the repository's root).

[CmdletBinding()]
param(
    [string]$OutDir = "",
    [switch]$SkipBuild,
    [string]$Iscc = ""
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$desktop = Join-Path $root 'desktop'

$manifest = Get-Content (Join-Path $desktop 'Cargo.toml') -Raw
if ($manifest -notmatch '(?m)^version\s*=\s*"([^"]+)"') { throw 'no version in desktop\Cargo.toml' }
$version = $Matches[1]

if (-not $SkipBuild) {
    Push-Location $root
    try {
        cargo build --release --locked --bin model-gateway
        if ($LASTEXITCODE -ne 0) { throw 'the command line did not build' }
    } finally { Pop-Location }
    Push-Location $desktop
    try {
        cargo build --release --locked
        if ($LASTEXITCODE -ne 0) { throw 'the desktop app did not build' }
    } finally { Pop-Location }
}

if ($env:CARGO_TARGET_DIR) {
    $cliExe = Join-Path $env:CARGO_TARGET_DIR 'release\model-gateway.exe'
    $appExe = Join-Path $env:CARGO_TARGET_DIR 'release\model-gateway-desktop.exe'
} else {
    $cliExe = Join-Path $root 'target\release\model-gateway.exe'
    $appExe = Join-Path $desktop 'target\release\model-gateway-desktop.exe'
}
foreach ($exe in @($cliExe, $appExe)) {
    if (-not (Test-Path $exe)) { throw "missing $exe" }
}

if (-not $Iscc) {
    $found = @(
        "$env:ProgramFiles\Inno Setup 7\ISCC.exe",
        "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe",
        "$env:ProgramFiles\Inno Setup 6\ISCC.exe"
    ) | Where-Object { $_ -and (Test-Path $_) } | Select-Object -First 1
    if (-not $found) { throw 'ISCC.exe not found; install Inno Setup 6 or 7, or give -Iscc' }
    $Iscc = $found
}
if (-not $OutDir) { $OutDir = Join-Path $root 'dist' }
New-Item -ItemType Directory -Force $OutDir | Out-Null

& $Iscc "/DAppVersion=$version" "/DAppExe=$appExe" "/DCliExe=$cliExe" "/O$OutDir" (Join-Path $PSScriptRoot 'model-gateway.iss')
if ($LASTEXITCODE -ne 0) { throw "ISCC failed ($LASTEXITCODE)" }
$setup = Join-Path $OutDir "model-gateway-setup-$version.exe"
Write-Host "installer: $setup ($([math]::Round((Get-Item $setup).Length / 1MB, 2)) MB)"
