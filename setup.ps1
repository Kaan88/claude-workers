[CmdletBinding(PositionalBinding = $false)]
param(
    [switch]$Bundled,
    [switch]$ProbePrerequisites,
    [switch]$SelectPrerequisites,
    [switch]$PrerequisitesOnly,
    [switch]$InstallClaude,
    [switch]$InstallOpenCode,
    [switch]$InstallCodex,
    [switch]$InstallGit,
    [switch]$RegisterOnly
)

# Setup helper for Claude Workers on Windows.
# Bundled mode (used by the Inno Setup installer and the Claude Workers app):
#   probes/installs selected prerequisites and registers the bundled workers-bridge.exe.
# Standalone mode:
#   registers an installed workers-bridge.exe (or points to the Windows installer if not installed).
# Safe to run again: everything already present is left alone.

# Continue, not Stop: Windows PowerShell 5.1 turns a native tool's stderr into a terminating error under Stop.
# Failures are checked explicitly below; throw ends the script without closing the window (no exit under iex).
$ErrorActionPreference = "Continue"
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
$ReleasesUrl = "https://github.com/Kaan88/claude-workers/releases"

function Say($m) { Write-Host "==> $m" -ForegroundColor Cyan }
function Warn($m) { Write-Host "WARN  $m" -ForegroundColor Yellow }
function Have($c) { [bool](Get-Command $c -ErrorAction SilentlyContinue) }
function Refresh-Path {
    $machine = [Environment]::GetEnvironmentVariable('Path', 'Machine')
    $user = [Environment]::GetEnvironmentVariable('Path', 'User')
    $env:WORKERS_SETUP_PERSISTENT_PATH = @($machine, $user) -join ';'
    $extra = @(
        (Join-Path $HOME '.local\bin'), (Join-Path $HOME '.claude\local'), (Join-Path $HOME '.opencode\bin'),
        (Join-Path $env:APPDATA 'npm'), (Join-Path $env:APPDATA 'npm\node_modules\@opencode\cli\bin'),
        (Join-Path $env:LOCALAPPDATA 'Programs\OpenAI\Codex\bin'),
        (Join-Path $env:LOCALAPPDATA 'Microsoft\WinGet\Links'), (Join-Path $env:LOCALAPPDATA 'Microsoft\WindowsApps')
    )
    foreach ($programs in @($env:ProgramFiles, $env:ProgramW6432) | Where-Object { $_ }) {
        $extra += @(Join-Path $programs 'Git\cmd')
    }
    $env:Path = (@($env:Path, $machine, $user) + $extra | ForEach-Object { ([string]$_) -split ';' } |
        Where-Object { $_ } | Select-Object -Unique) -join ';'
}

# Keep the setup protocol plain text so the wizard and the app can use the same results.
$prerequisites = @(
    @{ Id = 'claude'; Name = 'Claude Code'; Command = 'claude'; Package = 'Anthropic.ClaudeCode'; Url = 'https://code.claude.com/docs/en/setup#install-on-native-windows' },
    @{ Id = 'opencode'; Name = 'OpenCode'; Command = 'opencode.exe'; Package = '@opencode/cli'; Url = 'https://opencode.ai/docs/' },
    @{ Id = 'codex'; Name = 'Codex CLI'; Command = 'codex.exe'; Package = 'OpenAI.Codex'; Url = 'https://developers.openai.com/codex/cli' },
    @{ Id = 'git'; Name = 'Git'; Command = 'git.exe'; Package = 'Git.Git'; Url = 'https://git-scm.com/install/windows' }
)
$prereqById = @{}
foreach ($item in $prerequisites) { $prereqById[$item.Id] = $item }

function Emit-SetupResult($id, $state, $version, $detail, $url = '') {
    $fields = @($id, $state, $version, $detail, $url) | ForEach-Object { ([string]$_) -replace '[|\r\n\t]', ' ' }
    Write-Host ('CW|' + ($fields -join '|'))
}

function Find-PrerequisiteApplications($item) {
    if ($item.Id -in @('claude', 'opencode', 'codex')) {
        $override = [Environment]::GetEnvironmentVariable($item.Id.ToUpperInvariant() + '_EXE')
        if ($override -and (Test-Path -LiteralPath $override -PathType Leaf)) { $override }
    }
    if ($item.Id -eq 'opencode') {
        foreach ($folder in $env:Path -split ';' | Where-Object { $_ }) {
            $native = Join-Path $folder.Trim('"') 'node_modules\@opencode\cli\bin\opencode.exe' -ErrorAction SilentlyContinue
            if ($native -and (Test-Path -LiteralPath $native -PathType Leaf)) { $native }
        }
    }
    Get-Command $item.Command -CommandType Application -All -ErrorAction SilentlyContinue |
        Select-Object -ExpandProperty Source
}

function Read-Prerequisite($item) {
    $found = $null
    foreach ($exe in (Find-PrerequisiteApplications $item | Select-Object -Unique)) {
        $reply = & $exe --version 2>$null
        $code = $LASTEXITCODE
        $version = if (($reply -join ' ') -match '\d+\.\d+(?:\.\d+)?(?:[-+][a-zA-Z0-9.-]+)?') { $Matches[0] } else { '' }
        if ($code -ne 0 -or !$version) {
            $found = "$($item.Name) was found, but --version could not confirm it (exit code $code). Repair it using the official download, then check again."
        } else {
            return @{ Ready = $true; Version = $version; Exe = $exe; Detail = '' }
        }
    }
    return @{ Ready = $false; Version = ''; Exe = ''; Detail = [string]$found }
}

function Invoke-PrerequisiteInstaller($manager, $arguments) {
    # PowerShell 5.1 wraps stderr records. Stream both channels while retaining the exit code.
    $ErrorActionPreference = 'Continue'
    $nativeLines = [System.Collections.Generic.List[string]]::new()
    & $manager @arguments 2>&1 | ForEach-Object {
        $line = ([string]$_).Trim()
        if ($line) {
            Write-Host $line
            $nativeLines.Add($line)
        }
    }
    return @{ Code = $LASTEXITCODE; Text = $nativeLines -join ' ' }
}

function Install-SelectedPrerequisite($item) {
    $current = Read-Prerequisite $item
    if ($current.Ready) {
        Emit-SetupResult $item.Id 'already' $current.Version '' $item.Url
        return $true
    }

    $manager = 'winget'
    $arguments = @('install', '-e', '--id', $item.Package, '--source', 'winget',
        '--accept-source-agreements', '--accept-package-agreements', '--silent', '--disable-interactivity')
    if ($item.Id -eq 'opencode') {
        $manager = 'npm'
        $arguments = @('install', '-g', $item.Package)
    }
    $application = Get-Command $manager -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if (!$application) {
        $detail = if ($item.Id -eq 'opencode') {
            'Install the standalone OpenCode CLI from the official download below.'
        } else {
            'WinGet was not found. Use the official download below, or install Microsoft App Installer and retry.'
        }
        Emit-SetupResult $item.Id 'failed' '' $detail $item.Url
        return $false
    }

    Say "Installing $($item.Name) with $manager"
    $run = Invoke-PrerequisiteInstaller $application.Source $arguments
    Refresh-Path
    $current = Read-Prerequisite $item
    if ($current.Ready) {
        Emit-SetupResult $item.Id 'installed' $current.Version '' $item.Url
        return $true
    }

    $code = [int]$run.Code
    $codeLabel = if ($manager -eq 'winget') { "WinGet exit code $('0x{0:X8}' -f $code)" } else { "npm exit code $code" }
    $details = if ($code -in @(5, 740, 1223, -2147024891, -2147024156, -2147023673, -1978335207) -or
        $run.Text -match 'requires? (administrator|elevation)|access is denied|elevation required|access denied') {
        "$codeLabel. Administrator permission is needed or the elevation prompt was declined. Run the vendor installer as administrator, then retry here."
    } elseif ($code -in @(1641, 3010)) {
        "$codeLabel. Restart Windows to finish installing $($item.Name), then open Claude Workers and check again."
    } elseif ($code -in @(0, -1978335189)) {
        "$codeLabel. $($item.Name) could not be found on the refreshed PATH. Open a new terminal or sign out and in, then check again. If it is still missing, use the official download."
    } else {
        $manual = if ($manager -eq 'winget') { "winget install --id $($item.Package) -e" } else { "npm install -g $($item.Package)" }
        "$codeLabel. Run $manual in a terminal for details, or use the official download."
    }
    Emit-SetupResult $item.Id 'failed' '' $details $item.Url
    return $false
}

# The installer and Windows app run the copy of this script beside the bundled workers-bridge.exe.
function Install-BundledBridge {
    $ErrorActionPreference = 'Stop'
    Refresh-Path
    $source = $PSScriptRoot
    $bridgeExe = if ($source) { Join-Path $source 'workers-bridge.exe' } else { '' }
    if (!$bridgeExe -or !(Test-Path -LiteralPath $bridgeExe -PathType Leaf)) {
        throw 'Run the copy of setup.ps1 that came with the Claude Workers app.'
    }

    $claudePrereq = Read-Prerequisite $prereqById.claude
    if (!$claudePrereq.Ready -and !($env:APPDATA -and (Test-Path -LiteralPath (Join-Path $env:APPDATA 'Claude') -PathType Container))) { return $false }
    # Check again after prerequisite installation. This also protects desktop repair.
    if (Get-Process -ErrorAction Stop | Where-Object { $_.ProcessName -in 'claude','Claude Desktop','ClaudeDesktop','claude-desktop' }) {
        throw 'Close Claude Code and quit Claude Desktop from the tray before registering.'
    }
    $flags = @('install')
    if ($RegisterOnly) { $flags += '--register-only' }
    & $bridgeExe @flags | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "Bridge registration failed with exit code $LASTEXITCODE." }
    return $true
}

$selection = @{
    claude = $InstallClaude; opencode = $InstallOpenCode; codex = $InstallCodex; git = $InstallGit
}
$setupFlags = @('SelectPrerequisites', 'PrerequisitesOnly', 'ProbePrerequisites', 'Bundled',
    'RegisterOnly', 'InstallClaude', 'InstallOpenCode', 'InstallCodex', 'InstallGit')
$explicit = @($PSBoundParameters.Keys | Where-Object { $_ -in $setupFlags }).Count -gt 0
if ($ProbePrerequisites -or $explicit) {
    [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
    Refresh-Path
    if ($ProbePrerequisites) {
        foreach ($item in $prerequisites) {
            $current = Read-Prerequisite $item
            $state = if ($current.Ready) { 'found' } else { 'missing' }
            Emit-SetupResult $item.Id $state $current.Version $current.Detail $item.Url
        }
        exit 0
    }
    $failed = $false
    foreach ($item in $prerequisites) {
        if ($selection[$item.Id]) {
            if (!(Install-SelectedPrerequisite $item)) { $failed = $true }
        } elseif (!$PrerequisitesOnly) {
            $current = Read-Prerequisite $item
            $state = if ($current.Ready) { 'already' } else { 'skipped' }
            Emit-SetupResult $item.Id $state $current.Version $current.Detail $item.Url
        }
    }
    if (!$PrerequisitesOnly -and $Bundled) {
        try {
            if (Install-BundledBridge) {
                Emit-SetupResult 'bridge' 'installed' '' 'Registered as workers in the available Claude profiles.'
            } else {
                $failed = $true
                Emit-SetupResult 'bridge' 'skipped' '' 'Bridge is in place. Finish Claude Code above, then run Bridge setup in the app.'
            }
        } catch {
            $failed = $true
            Emit-SetupResult 'bridge' 'failed' '' "$($_.Exception.Message) Open the Bridge page to retry registration."
        }
    }
    if ($failed) { exit 1 }
    exit 0
}

# Standalone terminal setup (Rust bridge only).
Refresh-Path

# 1. Claude Code
if (-not (Have claude)) {
    Say "Installing Claude Code"
    Invoke-RestMethod https://claude.ai/install.ps1 | Invoke-Expression
    Refresh-Path
}
if (Have claude) { Say "Claude Code $((claude --version) -join ' ')" } else { Warn "Claude Code not found on PATH; the bridge is still added to Claude Desktop if installed." }

# 2. Locate workers-bridge.exe
$candidates = @()
if ($PSScriptRoot) { $candidates += (Join-Path $PSScriptRoot 'workers-bridge.exe') }
if ($env:LOCALAPPDATA) { $candidates += (Join-Path $env:LOCALAPPDATA 'Programs\Claude Workers\bridge\workers-bridge.exe') }
$candidates += (Join-Path $HOME '.claude\mcp-servers\workers\workers-bridge.exe')
$BridgeExe = $candidates | Where-Object { $_ -and (Test-Path -LiteralPath $_ -PathType Leaf) } | Select-Object -First 1

if (-not $BridgeExe) {
    throw "workers-bridge.exe was not found. Download and run claude-workers-setup-<version>.exe from $ReleasesUrl, or build bridge\Cargo.toml with Cargo."
}

# 3. Register the Rust bridge and optionally add a worker.
Say "Registering $BridgeExe"
$interactive = [Environment]::UserInteractive -and
    -not [Console]::IsInputRedirected -and
    -not ([Environment]::GetCommandLineArgs() -match '^[-/]non')
if (Get-Process -ErrorAction Stop | Where-Object { $_.ProcessName -in 'claude','Claude Desktop','ClaudeDesktop','claude-desktop' }) {
    throw 'Close Claude Code and quit Claude Desktop before registering.'
}
& $BridgeExe install
if ($LASTEXITCODE -ne 0) { throw "Bridge registration failed with exit code $LASTEXITCODE." }
if ($LASTEXITCODE -eq 0 -and $interactive) {
    & $BridgeExe cli add --offer
    if ($LASTEXITCODE -ne 0) { Warn "Worker setup did not finish. Run `"$BridgeExe`" cli add to try again." }
}
