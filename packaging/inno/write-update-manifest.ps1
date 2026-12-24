# Writes claude-workers-update.txt, the manifest the app reads to find a newer version, for a built setup.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidatePattern('^[0-9]+\.[0-9]+\.[0-9]+$')][string]$Version,
    [Parameter(Mandatory)][string]$Setup,
    [Parameter(Mandatory)][string]$Notes,
    [Parameter(Mandatory)][string]$Out
)

$ErrorActionPreference = 'Stop'
$file = Get-Item -LiteralPath $Setup
$asset = "claude-workers-setup-$Version.exe"
# The app refuses a larger setup and any other name.
if ($file.Name -cne $asset -or $file.Length -le 0 -or $file.Length -gt 128MB) {
    throw "Expected $asset, not empty and at most 128 MiB."
}
$Notes = $Notes.Trim()
if ($Notes -match '\p{Cc}' -or [Text.Encoding]::UTF8.GetByteCount($Notes) -gt 1024) {
    throw 'The summary for the update bar must be one line of at most 1024 bytes.'
}
$lines = @(
    'manifest: 1'
    "version: $Version"
    "notes: $Notes"
    "windows-x86_64.asset: $asset"
    "windows-x86_64.url: https://github.com/Kaan88/claude-workers/releases/download/v$Version/$asset"
    "windows-x86_64.sha256: $((Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256).Hash.ToLowerInvariant())"
    "windows-x86_64.size: $($file.Length)"
)
$path = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Out)
[IO.File]::WriteAllText($path, ($lines -join "`n") + "`n", [Text.UTF8Encoding]::new($false))
Write-Host "Manifest: $path"
