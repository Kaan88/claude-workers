[CmdletBinding(PositionalBinding = $false)]
param(
    [switch]$Bundled,
    [switch]$UpdateBridge,
    [switch]$ProbePrerequisites,
    [switch]$SelectPrerequisites,
    [switch]$PrerequisitesOnly,
    [switch]$InstallNode,
    [switch]$InstallClaude,
    [switch]$InstallOpenCode,
    [switch]$InstallCodex,
    [switch]$InstallGit,
    [switch]$RegisterOnly,
    [switch]$Rust,
    [switch]$Node
)

# One-step setup and update of Claude Workers (the bridge) on Windows:
#   irm https://raw.githubusercontent.com/Kaan88/claude-workers/main/setup.ps1 | iex
# Installs only what is missing: Node.js, Git, Claude Code, OpenCode, the Codex CLI and this bridge. A bridge already installed
# is used where it is (the copy Claude is registered with, else ~/.claude/mcp-servers/workers; a git clone
# is updated). Signs OpenCode in to DeepSeek if it has no key yet (the key is typed into OpenCode's own prompt and
# never passes through this script), then runs install.mjs.
# An installation from before 4.0.0 (in ~/.claude/mcp-servers/opencode-agent, registered as "opencode") is moved to
# the new names by install.mjs: the bridge is installed into the new folder, and the old one is removed there
# unless something still runs from it.
# Safe to run again: everything already present is left alone.
# $env:WORKERS_UPGRADE = "1" also upgrades OpenCode to its latest release.

# Continue, not Stop: Windows PowerShell 5.1 turns a native tool's stderr into a terminating error under Stop.
# Failures are checked explicitly below; throw ends the script without closing the window (no exit under iex).
$ErrorActionPreference = "Continue"
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
$Repo = "https://github.com/Kaan88/claude-workers"
$Dir = Join-Path $HOME ".claude\mcp-servers\workers"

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
        $extra += @((Join-Path $programs 'nodejs'), (Join-Path $programs 'Git\cmd'))
    }
    $env:Path = (@($env:Path, $machine, $user) + $extra | ForEach-Object { ([string]$_) -split ';' } |
        Where-Object { $_ } | Select-Object -Unique) -join ';'
}
function Winget-Install($id, $what) {
    if (-not (Have winget)) { throw "$what is missing and winget is not available; install $what by hand and run this again." }
    Say "Installing $what"
    winget install -e --id $id --accept-source-agreements --accept-package-agreements --silent | Out-Host
    Refresh-Path
}

# Keep the setup protocol plain text so the wizard and the app can use the same results.
$prerequisites = @(
    @{ Id = 'node'; Name = 'Node.js'; Command = 'node.exe'; Package = 'OpenJS.NodeJS.LTS'; Url = 'https://nodejs.org/en/download' },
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
        } elseif ($item.Id -eq 'node' -and [int]($version.Split('.')[0]) -lt 18) {
            $found = "Found Node.js $version. Version 18 or newer is required. Update Node.js and open a new terminal."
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
        $detail = if ($manager -eq 'npm') {
            'npm was not found. Install Node.js with npm, then retry, or download the standalone OpenCode CLI.'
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
    if ($item.Id -eq 'node' -and $current.Detail) { $details += ' ' + $current.Detail }
    Emit-SetupResult $item.Id 'failed' '' $details $item.Url
    return $false
}

$findRegistered = @'
const fs = require("fs"), os = require("os"), p = require("path");
const desktop = process.platform === "win32" ? p.join(process.env.APPDATA || "", "Claude", "claude_desktop_config.json")
  : process.platform === "darwin" ? p.join(os.homedir(), "Library", "Application Support", "Claude", "claude_desktop_config.json")
  : p.join(os.homedir(), ".config", "Claude", "claude_desktop_config.json");
const same = (a, b) => process.platform === "win32" ? p.resolve(a).toLowerCase() === p.resolve(b).toLowerCase() : p.resolve(a) === p.resolve(b);
const before = p.join(os.homedir(), ".claude", "mcp-servers", "opencode-agent");
const found = [];
for (const f of [p.join(os.homedir(), ".claude.json"), desktop]) {
  try {
    const m = JSON.parse(fs.readFileSync(f, "utf8")).mcpServers || {};
    for (const s of [m.workers, m.opencode, m["deepseek-flash"]]) {
      const server = ((s && s.args) || []).find((a) => /server\.mjs$/.test(a))
        || (s && !(s.args && s.args.length) && /workers-bridge(?:\.exe)?$/i.test(s.command || "") ? s.command : null);
      if (server && fs.existsSync(server) && !same(p.dirname(server), before)) found.push([s === m.workers ? 0 : 1, p.dirname(server)]);
    }
  } catch {}
}
found.sort((a, b) => a[0] - b[0]);
if (found.length) console.log(Buffer.from(found[0][1], "utf8").toString("base64"));
'@

# The installer and Windows app use the copy of this script beside the bundled Node files.
# This path can run unattended. The terminal setup below also installs and signs in backends.
function Bridge-Version($path) {
    if (!(Test-Path -LiteralPath $path -PathType Leaf)) { return $null }
    $text = Get-Content -LiteralPath $path -Raw
    if ($text -match '\bconst\s+VERSION\s*=\s*["''](\d+\.\d+\.\d+)["'']' -or
        $text -match '\bserverInfo["'']?\s*:\s*\{[^}]*?\bversion["'']?\s*:\s*["''](\d+\.\d+\.\d+)["'']') {
        return [version]$Matches[1]
    }
    return $null
}

function Install-BundledBridge {
    $ErrorActionPreference = 'Stop'
    Refresh-Path
    $source = $PSScriptRoot
    if (!$source -or !(Test-Path -LiteralPath (Join-Path $source 'server.mjs') -PathType Leaf)) {
        throw 'Run the copy of setup.ps1 that came with the Claude Workers app.'
    }

    # Reuse the terminal setup's registration lookup when Node is already available.
    $target = $Dir
    $nodePrereq = Read-Prerequisite $prereqById.node
    if ($nodePrereq.Ready) {
        $registered = $findRegistered | & $nodePrereq.Exe -
        if ($LASTEXITCODE -ne 0) { throw 'Could not check the existing bridge registration.' }
        if ($registered) { $target = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($registered.Trim())) }
    }
    New-Item -ItemType Directory -Path $target -Force | Out-Null
    $lock = [IO.File]::Open((Join-Path $target '.claude-workers-setup.lock'), 'OpenOrCreate', 'ReadWrite', 'None')
    $stage = Join-Path $target ('.claude-workers-setup-' + [Guid]::NewGuid())
    $keepStage = $false
    try {
        $server = Join-Path $target 'server.mjs'
        $hasBridge = Test-Path -LiteralPath $server -PathType Leaf
        $installed = Bridge-Version $server
        $checkout = Test-Path -LiteralPath (Join-Path $target '.git')
        if ($checkout -and $UpdateBridge) {
            throw "This bridge is a Git checkout. To update it, run git -C ""$target"" pull --ff-only in a terminal."
        }
        if ($hasBridge -and (!$installed -or ($checkout -and $installed -lt [version]'4.0.0'))) {
            $how = if ($checkout) {
                "Update the Git checkout at $target to Claude Workers 4.0.0 or newer, then run Bridge setup again."
            } else {
                "The bridge version in $target could not be confirmed. Back up that copy and reinstall a current bridge before registering it."
            }
            throw $how
        }
        if ($UpdateBridge -and !$hasBridge) {
            throw 'Install the bundled bridge before checking for an online update.'
        }

        $required = @(
            'bridge-auth.mjs', 'install.mjs', 'job-service.mjs', 'migrate.mjs',
            'process-identity.mjs', 'quota.mjs', 'server.mjs', 'supervisor.mjs', 'worker-config.mjs', 'worker-config-edit.mjs', 'workers.mjs', 'setup.ps1', 'setup.sh'
        )
        $bundledVersion = Bridge-Version (Join-Path $source 'server.mjs')
        if (!$bundledVersion -or $bundledVersion -lt [version]'4.0.0') { throw 'The bundled bridge must be Claude Workers 4.0.0 or newer.' }
        $replace = !$checkout -and (!$hasBridge -or ($installed -and $bundledVersion -gt $installed) -or $UpdateBridge)

        if ($replace) {
            New-Item -ItemType Directory -Path $stage | Out-Null
            if ($UpdateBridge) {
                $api = 'https://api.github.com/repos/Kaan88/claude-workers'
                $commit = (Invoke-RestMethod "$api/commits/main" -TimeoutSec 30).sha
                if ($commit -notmatch '^[0-9a-f]{40}$') { throw 'Could not resolve the Claude Workers main branch.' }
                $tree = Invoke-RestMethod "$api/git/trees/$commit" -TimeoutSec 30
                $names = @($tree.tree | Where-Object {
                    $_.type -eq 'blob' -and ($_.path -match '^[a-zA-Z0-9][a-zA-Z0-9._-]*\.mjs$' -or
                        $_.path -in @('setup.ps1', 'setup.sh'))
                } | Select-Object -ExpandProperty path)
                foreach ($name in $names) {
                    $url = "https://raw.githubusercontent.com/Kaan88/claude-workers/$commit/$name"
                    Invoke-WebRequest $url -OutFile (Join-Path $stage $name) -UseBasicParsing -TimeoutSec 30
                }
                $candidate = Bridge-Version (Join-Path $stage 'server.mjs')
                if (!$candidate -or $candidate -lt [version]'4.0.0' -or ($installed -and $candidate -lt $installed)) {
                    throw 'The online bridge is older than the installed copy or has no readable version.'
                }
            } else {
                $names = @(Get-ChildItem -LiteralPath $source -File -Filter '*.mjs' | Select-Object -ExpandProperty Name) +
                    @('setup.ps1', 'setup.sh')
                if (Test-Path -LiteralPath (Join-Path $source 'workers-bridge.exe') -PathType Leaf) {
                    $names += 'workers-bridge.exe'
                }
                foreach ($name in $names) { Copy-Item -LiteralPath (Join-Path $source $name) -Destination $stage }
            }
            foreach ($name in $required) {
                if (!(Test-Path -LiteralPath (Join-Path $stage $name) -PathType Leaf)) {
                    throw "The bridge bundle is missing $name."
                }
            }

            # Use same-volume replacements. Keep the previous files until the whole copy succeeds.
            $changed = [System.Collections.Generic.List[string]]::new()
            try {
                foreach ($name in ($names | Sort-Object { $_ -eq 'server.mjs' })) {
                    $file = Join-Path $target $name
                    $next = Join-Path $stage $name
                    if (Test-Path -LiteralPath $file -PathType Leaf) {
                        [IO.File]::Replace($next, $file, (Join-Path $stage "$name.previous"))
                    } else {
                        [IO.File]::Move($next, $file)
                    }
                    $changed.Add($name)
                }
            } catch {
                $keepStage = $true
                foreach ($name in $changed) {
                    $file = Join-Path $target $name
                    $previous = Join-Path $stage "$name.previous"
                    if (Test-Path -LiteralPath $previous) {
                        [IO.File]::Replace($previous, $file, (Join-Path $stage "$name.failed"))
                    } else {
                        [IO.File]::Delete($file)
                    }
                }
                $keepStage = $false
                throw
            }
            Say "Bridge files installed in $target"
        } else {
            Say "Using the existing bridge in $target"
        }

        $claudePrereq = Read-Prerequisite $prereqById.claude
        if (!$nodePrereq.Ready -or !$claudePrereq.Ready) { return $false }
        $env:CLAUDE_EXE = $claudePrereq.Exe
        $env:Path = (Split-Path -Parent $claudePrereq.Exe) + ';' + $env:Path
        $flags = @('--skip-smoke', '--bridge-dir', $target)
        if ($RegisterOnly) { $flags += '--register-only' }
        if ($Rust) { $flags += '--rust' }
        if ($Node) { $flags += '--node' }
        & $nodePrereq.Exe (Join-Path $source 'install.mjs') @flags | Out-Host
        if ($LASTEXITCODE -ne 0) { throw "Bridge registration failed with exit code $LASTEXITCODE." }
        return $true
    } finally {
        $lock.Dispose()
        if (!$keepStage -and (Test-Path -LiteralPath $stage)) {
            # GUID-based staging directory with only flat bundle files.
            Get-ChildItem -LiteralPath $stage -File | Remove-Item -Force
            Remove-Item -LiteralPath $stage
        }
    }
}

$selection = @{
    node = $InstallNode; claude = $InstallClaude; opencode = $InstallOpenCode; codex = $InstallCodex; git = $InstallGit
}
$setupFlags = @('SelectPrerequisites', 'PrerequisitesOnly', 'ProbePrerequisites', 'Bundled', 'UpdateBridge',
    'RegisterOnly', 'InstallNode', 'InstallClaude', 'InstallOpenCode', 'InstallCodex', 'InstallGit')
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
    if (!$PrerequisitesOnly -and ($Bundled -or $UpdateBridge)) {
        try {
            if (Install-BundledBridge) {
                Emit-SetupResult 'bridge' 'installed' '' 'Registered as workers in Claude Code.'
            } else {
                $failed = $true
                Emit-SetupResult 'bridge' 'skipped' '' 'Bridge files are in place. Finish Node.js and Claude Code above, then run Bridge setup in the app.'
            }
        } catch {
            $failed = $true
            Emit-SetupResult 'bridge' 'failed' '' "$($_.Exception.Message) Open the Bridge page to retry registration."
        }
    }
    if ($failed) { exit 1 }
    exit 0
}

# 1. Node.js (runs the bridge and installs OpenCode)
if (-not (Have node)) { Winget-Install "OpenJS.NodeJS.LTS" "Node.js" }
if (-not (Have node)) { throw "Node.js still not found after installing; open a new terminal and run this again." }
$nodeMajor = [int]((node -p "process.versions.node.split('.')[0]").Trim())
if ($nodeMajor -lt 18) { throw "Node.js 18 or newer is needed (found $(node -v))." }
Say "Node.js $(node -v)"

# 2. Git (clone and update; without it the repo is downloaded as a zip)
if (-not (Have git)) {
    try { Winget-Install "Git.Git" "Git" } catch { Warn "Git not installed ($($_.Exception.Message)); falling back to a zip download." }
}

# 3. Claude Code
if (-not (Have claude)) {
    Say "Installing Claude Code"
    Invoke-RestMethod https://claude.ai/install.ps1 | Invoke-Expression
    Refresh-Path
}
if (Have claude) { Say "Claude Code $((claude --version) -join ' ')" } else { Warn "Claude Code not found on PATH; the bridge is still added to Claude Desktop." }

# 4. OpenCode
if (-not (Have opencode)) {
    Say "Installing OpenCode"
    npm install -g @opencode/cli | Out-Host
    Refresh-Path
} elseif ($env:WORKERS_UPGRADE -eq "1") {
    Say "Upgrading OpenCode"
    npm install -g @opencode/cli@latest | Out-Host
}
if (-not (Have opencode)) { throw "OpenCode still not found after installing; open a new terminal and run this again." }
Say "OpenCode $((opencode --version) -join ' ')"

# 4b. Codex CLI (for workers that run Codex; optional, so a failure here does not stop the setup).
# OpenAI's installer puts codex.exe in this folder, which is not always on PATH; the bridge looks there too.
$CodexExe = Join-Path $env:LOCALAPPDATA "Programs\OpenAI\Codex\bin\codex.exe"
if (-not (Have codex) -and -not (Test-Path $CodexExe)) {
    try { Winget-Install "OpenAI.Codex" "the Codex CLI" } catch { Warn "Codex CLI not installed ($($_.Exception.Message)); only workers that run Codex need it." }
}
if ((Have codex) -or (Test-Path $CodexExe)) {
    $cx = if (Test-Path $CodexExe) { $CodexExe } else { "codex" }
    Say "Codex CLI $((& $cx --version) -join ' ') (sign it in once with: codex login)"
} else { Warn "Codex CLI not found; workers that run Codex stay unavailable until it is installed." }

# 5. The bridge itself: an installed copy is used as it is; only a missing one is installed.
# A copy registered in Claude Code or Claude Desktop is found wherever it lives, not only in $Dir: as "workers"
# first, else under a name of before 4.0.0, unless that is the old install folder, whose place $Dir takes.
$registered = ($findRegistered | node - 2>$null)
if ($registered) { $Dir = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($registered.Trim())) }

if (Test-Path (Join-Path $Dir "server.mjs")) {
    if ((Test-Path (Join-Path $Dir ".git")) -and (Have git)) {
        Say "Bridge found in $Dir; updating it"
        git -C $Dir pull -q --ff-only 2>$null
        if ($LASTEXITCODE -ne 0) { Warn "Could not update it (local changes, or no network); using it as it is." }
    } else {
        # a copied folder (not a clone) was never updated, so an old install.mjs kept registering the old name:
        # turn it into a clone of the latest version, keeping a backup of what was there
        Say "Bridge found in $Dir (not a git clone); updating it to the latest version"
        $backup = "$Dir.old-$(Get-Date -Format yyyyMMdd-HHmmss)"
        Copy-Item $Dir $backup -Recurse -Force
        $tmp = Join-Path ([IO.Path]::GetTempPath()) "claude-workers-$PID"
        Remove-Item $tmp -Recurse -Force -ErrorAction SilentlyContinue
        if (Have git) {
            git clone -q $Repo $tmp
        } else {
            $zip = "$tmp.zip"
            Invoke-WebRequest "$Repo/archive/refs/heads/main.zip" -OutFile $zip -UseBasicParsing
            Expand-Archive $zip "$tmp-x" -Force; Remove-Item $zip
            Move-Item (Get-ChildItem "$tmp-x" -Directory | Select-Object -First 1).FullName $tmp; Remove-Item "$tmp-x" -Recurse -Force
        }
        if (-not (Test-Path (Join-Path $tmp "server.mjs"))) { throw "Could not download the bridge; the old copy is unchanged." }
        Copy-Item (Join-Path $tmp "*") $Dir -Recurse -Force
        Copy-Item (Join-Path $tmp ".git") $Dir -Recurse -Force -ErrorAction SilentlyContinue
        Remove-Item $tmp -Recurse -Force
        Say "Updated; the previous copy is in $backup"
    }
} elseif ((Have git) -and -not (Test-Path (Join-Path $Dir "*"))) {
    Say "Installing the bridge into $Dir"
    New-Item -ItemType Directory -Force (Split-Path $Dir) | Out-Null
    git clone -q $Repo $Dir
    if ($LASTEXITCODE -ne 0) { throw "git clone failed." }
} else {
    # no git, or a folder that holds other files but no bridge: add the bridge's files beside them
    Say "Installing the bridge into $Dir"
    $zip = Join-Path $env:TEMP "claude-workers.zip"
    $tmp = Join-Path $env:TEMP "claude-workers-unzip"
    Invoke-WebRequest "$Repo/archive/refs/heads/main.zip" -OutFile $zip -UseBasicParsing
    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
    Expand-Archive $zip $tmp
    New-Item -ItemType Directory -Force $Dir | Out-Null
    Copy-Item -Recurse -Force (Join-Path $tmp "claude-workers-main\*") $Dir
    Remove-Item -Recurse -Force $tmp, $zip
}

# 6. Registration, sign-in and smoke test against the worker's actual profile.
Refresh-Path
Say "Registering the bridge"
if (-not (Test-Path (Join-Path $Dir "install.mjs"))) { throw "$Dir has no install.mjs (an old copy?); register it by hand or delete the folder and run this again." }
$interactive = [Environment]::UserInteractive -and
    -not [Console]::IsInputRedirected -and
    -not ([Environment]::GetCommandLineArgs() -match '^[-/]non')
Push-Location $Dir
try {
    $installFlags = @()
    if ($interactive) { $installFlags += '--signin' }
    if ($Rust) { $installFlags += '--rust' }
    if ($Node) { $installFlags += '--node' }
    node install.mjs @installFlags
    if ($LASTEXITCODE -eq 0 -and $interactive -and (Test-Path -LiteralPath 'workers.mjs' -PathType Leaf)) {
        node workers.mjs add --offer
        if ($LASTEXITCODE -ne 0) { Warn 'Worker setup did not finish. Run node workers.mjs add from the bridge folder to try again.' }
    }
} finally { Pop-Location }
