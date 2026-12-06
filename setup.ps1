param(
    [switch]$Bundled,
    [switch]$UpdateBridge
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
    $machine = [Environment]::GetEnvironmentVariable("Path", "Machine")
    $user = [Environment]::GetEnvironmentVariable("Path", "User")
    $extra = @((Join-Path $HOME ".local\bin"), (Join-Path $HOME ".claude\local"), (Join-Path $env:APPDATA "npm"))
    $env:Path = (@($env:Path, $machine, $user) + $extra | Where-Object { $_ }) -join ";"
}
function Winget-Install($id, $what) {
    if (-not (Have winget)) { throw "$what is missing and winget is not available; install $what by hand and run this again." }
    Say "Installing $what"
    winget install -e --id $id --accept-source-agreements --accept-package-agreements --silent | Out-Host
    Refresh-Path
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
      const server = ((s && s.args) || []).find((a) => /server\.mjs$/.test(a));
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
    if ((Test-Path -LiteralPath $path -PathType Leaf) -and
        ((Get-Content -LiteralPath $path -Raw) -match 'const VERSION = "(\d+\.\d+\.\d+)"')) {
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
    if (Have node) {
        $registered = $findRegistered | node -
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
        if ($UpdateBridge -and !$hasBridge) {
            throw 'Install the bundled bridge before checking for an online update.'
        }

        $required = @(
            'bridge-auth.mjs', 'install.mjs', 'job-service.mjs', 'migrate.mjs',
            'process-identity.mjs', 'server.mjs', 'supervisor.mjs', 'worker-config.mjs', 'workers.mjs', 'setup.ps1', 'setup.sh'
        )
        $bundledVersion = Bridge-Version (Join-Path $source 'server.mjs')
        if (!$bundledVersion) { throw 'The bundled bridge has no readable version.' }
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
                if (!$candidate -or ($installed -and $candidate -lt $installed)) {
                    throw 'The online bridge is older than the installed copy or has no readable version.'
                }
            } else {
                $names = @(Get-ChildItem -LiteralPath $source -File -Filter '*.mjs' | Select-Object -ExpandProperty Name) +
                    @('setup.ps1', 'setup.sh')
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

        if (!(Get-Command claude -CommandType Application -ErrorAction SilentlyContinue)) {
            Warn 'Claude Code was not found. Registration was skipped. Install Claude Code, then run Bridge setup in Claude Workers.'
            return
        }
        if (!(Have node)) { Winget-Install 'OpenJS.NodeJS.LTS' 'Node.js' }
        if (!(Have node)) { throw 'Node.js 18 or newer is needed. Install it, then run Bridge setup again.' }
        $major = node -p "process.versions.node.split('.')[0]"
        if ($LASTEXITCODE -ne 0 -or [int]$major -lt 18) { throw 'Node.js 18 or newer is needed.' }
        node (Join-Path $source 'install.mjs') --skip-smoke --bridge-dir $target
        if ($LASTEXITCODE -ne 0) { throw "Bridge registration failed ($LASTEXITCODE)." }
    } finally {
        $lock.Dispose()
        if (!$keepStage -and (Test-Path -LiteralPath $stage)) {
            # GUID-based staging directory with only flat bundle files.
            Get-ChildItem -LiteralPath $stage -File | Remove-Item -Force
            Remove-Item -LiteralPath $stage
        }
    }
}

if ($Bundled -or $UpdateBridge) {
    Install-BundledBridge
    return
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
Say "Registering the bridge"
if (-not (Test-Path (Join-Path $Dir "install.mjs"))) { throw "$Dir has no install.mjs (an old copy?); register it by hand or delete the folder and run this again." }
$interactive = [Environment]::UserInteractive -and
    -not [Console]::IsInputRedirected -and -not [Console]::IsOutputRedirected -and
    -not ([Environment]::GetCommandLineArgs() -match '^[-/]non')
Push-Location $Dir
try {
    if ($interactive) { node install.mjs --signin } else { node install.mjs }
    if ($LASTEXITCODE -eq 0 -and $interactive -and (Test-Path -LiteralPath 'workers.mjs' -PathType Leaf)) {
        node workers.mjs add --offer
        if ($LASTEXITCODE -ne 0) { Warn 'Worker setup did not finish. Run node workers.mjs add from the bridge folder to try again.' }
    }
} finally { Pop-Location }
