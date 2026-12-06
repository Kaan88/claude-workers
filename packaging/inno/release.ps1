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
$hubManifest = Join-Path $OutDir 'hub.txt'
Copy-Item -LiteralPath $notes.FullName -Destination (Join-Path $OutDir $notesName)
& (Join-Path $root 'tools\write-hub-txt.ps1') -App 'claude-workers' -Repo 'claude-workers' -Version $version `
    -Notes $summary -NotesFile $notesName -Kind setup -Exe 'claude-workers.exe' `
    -Uninstall '{a95ad41d-45dc-4d47-a6bc-67ba26bd9cd9}_is1' -Wait 'claude-workers.exe' `
    -Files @{
        Name = $setupName
        Path = $setupPath
        Role = 'setup'
        Scope = 'user'
        Silent = '/SP- /VERYSILENT /SUPPRESSMSGBOXES /NORESTART'
    } -Out $hubManifest
if ($LASTEXITCODE -ne 0) { throw 'The Hub release manifest was not written.' }

$lines = Get-Content -LiteralPath $hubManifest
$sha = (Get-FileHash -LiteralPath $setupPath -Algorithm SHA256).Hash.ToLowerInvariant()
$size = (Get-Item -LiteralPath $setupPath).Length
if ($lines -cnotcontains "windows-x86_64.setup.sha256: $sha" -or
    $lines -cnotcontains "windows-x86_64.setup.size: $size") {
    throw 'The Hub release manifest does not match the installer.'
}
