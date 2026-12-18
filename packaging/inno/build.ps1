# Build the Claude Workers Windows app and package it with the bridge from the repo root.
#   powershell -File packaging\inno\build.ps1 [-OutDir <folder>] [-SkipBuild] [-VerifyVersion] [-Iscc <ISCC.exe>]
[CmdletBinding()]
param(
    [string]$OutDir = "",
    [switch]$SkipBuild,
    [switch]$VerifyVersion,
    [string]$Iscc = ""
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$manifestPath = Join-Path $root 'desktop\Cargo.toml'
$bridgeManifestPath = Join-Path $root 'bridge\Cargo.toml'
$manifest = Get-Content -LiteralPath $manifestPath -Raw
if ($manifest -notmatch '(?m)^version\s*=\s*"([^"]+)"') { throw 'No version in desktop\Cargo.toml.' }
$version = $Matches[1]

$target = $env:CARGO_TARGET_DIR
if (!$target) {
    $target = Join-Path $root 'desktop\target'
    $bridgeTarget = Join-Path $root 'bridge\target'
} elseif (![IO.Path]::IsPathRooted($target)) {
    $target = Join-Path $root $target
    $bridgeTarget = $target
} else {
    $bridgeTarget = $target
}
if (!$SkipBuild) {
    Push-Location $root
    try {
        cargo build --manifest-path $manifestPath --target-dir $target --release --locked
        if ($LASTEXITCODE -ne 0) { throw 'The desktop app did not build.' }
        cargo build --manifest-path $bridgeManifestPath --target-dir $bridgeTarget --release --locked
        if ($LASTEXITCODE -ne 0) { throw 'The Rust bridge did not build.' }
    } finally { Pop-Location }
}
$appExe = Join-Path $target 'release\model-gateway-desktop.exe'
if (!(Test-Path -LiteralPath $appExe -PathType Leaf)) { throw "Missing $appExe." }
$bridgeExe = Join-Path $bridgeTarget 'release\workers-bridge.exe'
if (!(Test-Path -LiteralPath $bridgeExe -PathType Leaf)) { throw "Missing $bridgeExe." }
if ($VerifyVersion) {
    $fileVersion = (Get-Item -LiteralPath $appExe).VersionInfo.FileVersion
    if ($fileVersion -cne $version) { throw "Desktop exe version is '$fileVersion'; expected '$version'." }
    $bridgeManifest = Get-Content -LiteralPath $bridgeManifestPath -Raw
    if ($bridgeManifest -notmatch '(?m)^version\s*=\s*"([^"]+)"') { throw 'No version in bridge\Cargo.toml.' }
    $bridgeVersion = $Matches[1]
    $reader = (Get-Content -LiteralPath (Join-Path $root 'bridge/claude-cli-reader.txt') -Raw).Trim()
    $marker = (& $bridgeExe --claude-cli-reader) -join ' '
    if ($LASTEXITCODE -ne 0 -or $reader -cnotmatch '^[0-9a-f]{64}$' -or $marker -cne "workers-cli-v1:${reader}:end") {
        throw "Bridge reader mismatch: $marker"
    }
    $reported = (& $bridgeExe --version) -join ' '
    if ($LASTEXITCODE -ne 0 -or $reported.Trim() -cne "workers-bridge $bridgeVersion") {
        throw "Bridge exe reported '$reported'; expected 'workers-bridge $bridgeVersion'."
    }
}

if (!$Iscc) {
    $Iscc = @(
        "$env:ProgramFiles\Inno Setup 7\ISCC.exe",
        "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe",
        "$env:ProgramFiles\Inno Setup 6\ISCC.exe"
    ) | Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } | Select-Object -First 1
    if (!$Iscc) { throw 'ISCC.exe not found. Install Inno Setup or supply -Iscc.' }
}
if (!$OutDir) { $OutDir = Join-Path $root 'dist' }
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$OutDir = (Resolve-Path -LiteralPath $OutDir).Path

& $Iscc "/DAppVersion=$version" "/DAppExe=$appExe" "/DBridgeExe=$bridgeExe" "/O$OutDir" (Join-Path $PSScriptRoot 'claude-workers.iss')
if ($LASTEXITCODE -ne 0) { throw "ISCC failed ($LASTEXITCODE)." }
$installer = Get-Item -LiteralPath (Join-Path $OutDir "claude-workers-setup-$version.exe")
Write-Host "Installer: $($installer.FullName) ($([math]::Round($installer.Length / 1MB, 2)) MB)"
