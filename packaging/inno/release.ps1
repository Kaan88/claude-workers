# Build the installer and its release metadata. This script only writes local files.
[CmdletBinding()]
param(
    [string]$OutDir = '',
    [string]$Tag = '',
    [string]$Iscc = ''
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$manifest = Get-Content -LiteralPath (Join-Path $root 'desktop\Cargo.toml') -Raw
if ($manifest -notmatch '(?m)^version\s*=\s*"([0-9]+\.[0-9]+\.[0-9]+)"') {
    throw 'The desktop version must be X.Y.Z in desktop\Cargo.toml.'
}
$version = $Matches[1]
if ($Tag -and $Tag -cne "v$version") { throw "Release tag '$Tag' must match desktop version v$version." }

$notes = Get-Item -LiteralPath (Join-Path $root "docs\release-notes\$version.md")
$summary = Get-Content -LiteralPath $notes.FullName -Encoding UTF8 -TotalCount 1
if ([string]::IsNullOrWhiteSpace($summary) -or $notes.Length -gt 64KB) {
    throw 'Release notes must start with a one-line summary and fit in 64 KiB.'
}
$notesName = "release-notes-$version.md"

if (!$OutDir) { $OutDir = Join-Path $root "dist\release-$version" }
& (Join-Path $PSScriptRoot 'build.ps1') -OutDir $OutDir -Iscc $Iscc -VerifyVersion

$setupName = "claude-workers-setup-$version.exe"
$setupPath = Join-Path $OutDir $setupName
if (!(Test-Path -LiteralPath $setupPath -PathType Leaf)) { throw "The build made no $setupName." }
Copy-Item -LiteralPath $notes.FullName -Destination (Join-Path $OutDir $notesName)
& (Join-Path $PSScriptRoot 'write-update-manifest.ps1') -Version $version -Setup $setupPath -Notes $summary `
    -Out (Join-Path $OutDir 'claude-workers-update.txt')
