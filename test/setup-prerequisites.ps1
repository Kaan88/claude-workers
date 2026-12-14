# Run with Windows PowerShell or pwsh. All subprocesses run against temporary CLI shims.
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
$repo = Split-Path -Parent $PSScriptRoot
$source = [IO.File]::ReadAllText((Join-Path $repo 'setup.ps1'))
$standalone = $source.IndexOf('# Standalone terminal setup')
if ($standalone -lt 0) { throw 'Could not guard the standalone setup entry point.' }
$source = $source.Substring(0, $standalone) + "Write-Host 'standalone setup selected'" + [char]10
$source = $source.Replace('$ErrorActionPreference = "Continue"', @'
if (!$env:CW_SETUP_TEST_ROOT -or !(Test-Path -LiteralPath (Join-Path $env:CW_SETUP_TEST_ROOT '.fixture'))) {
    throw 'Missing fixture guard.'
}
function Get-Process {
    if (Test-Path -LiteralPath (Join-Path $env:CW_SETUP_TEST_ROOT 'busy')) { [pscustomobject]@{ ProcessName = 'Claude' } }
}
Set-Variable HOME -Value $env:CW_SETUP_TEST_ROOT -Force
$env:USERPROFILE = $HOME
$env:APPDATA = $HOME
$env:LOCALAPPDATA = $HOME
$env:ProgramFiles = $HOME
$env:ProgramW6432 = $HOME
$env:Path = (Join-Path $HOME 'bin') + ';' + (Join-Path $env:SystemRoot 'System32')
$env:CLAUDE_EXE = ''
$env:OPENCODE_EXE = ''
$env:CODEX_EXE = ''
$ErrorActionPreference = "Continue"
'@)
$source = $source.Replace("[Environment]::GetEnvironmentVariable('Path', 'Machine')", "''")
$source = $source.Replace("[Environment]::GetEnvironmentVariable('Path', 'User')",
    '(Get-Content -LiteralPath (Join-Path $HOME "registry-path.txt") -ErrorAction SilentlyContinue)')
foreach ($id in 'opencode', 'codex', 'git') {
    $source = $source.Replace("Command = '$id.exe'", "Command = '$id.cmd'")
}
$source = $source.Replace("'workers-bridge.exe'", "'workers-bridge.cmd'")

$powerShell = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
$root = Join-Path ([IO.Path]::GetTempPath()) ('claude-workers-prereqs-' + [Guid]::NewGuid())
New-Item -ItemType Directory -Path $root | Out-Null

function New-Case($name) {
    $dir = Join-Path $root $name
    New-Item -ItemType Directory -Path $dir | Out-Null
    foreach ($sub in 'bin', 'fresh', 'bundle') { New-Item -ItemType Directory -Path (Join-Path $dir $sub) | Out-Null }
    [IO.File]::WriteAllText((Join-Path $dir '.fixture'), '')
    [IO.File]::WriteAllText((Join-Path $dir 'bundle\setup.ps1'), $source)
    Set-Content -LiteralPath (Join-Path $dir 'bundle\workers-bridge.cmd') -Encoding ascii -Value @(
        '@echo off',
        'echo %*>>"%CW_SETUP_TEST_ROOT%\registration.txt"',
        'exit /b 0'
    )
    return $dir
}

function Fake-Version($dir, $sub, $name, $version) {
    Set-Content -LiteralPath (Join-Path $dir "$sub\$name.cmd") -Value ('@echo ' + $version) -Encoding ascii
}

function Fake-Manager($dir, $name, $body) {
    $script = @('@echo off', 'echo %*>>"%CW_SETUP_TEST_ROOT%\calls.txt"') + $body
    Set-Content -LiteralPath (Join-Path $dir "bin\$name.cmd") -Value $script -Encoding ascii
}

function Run-Setup($dir, [string[]]$flags) {
    $env:CW_SETUP_TEST_ROOT = $dir
    $script = Join-Path $dir 'bundle\setup.ps1'
    if ($flags -contains '-InstallGit:$false') {
        # Windows PowerShell's -File argument converter cannot pass a false switch.
        $wrapper = Join-Path $dir 'false-switch.ps1'
        [IO.File]::WriteAllText($wrapper, '& (Join-Path $env:CW_SETUP_TEST_ROOT "bundle/setup.ps1") -InstallGit:$false')
        $lines = & $powerShell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $wrapper 2>&1
    } else {
        $lines = & $powerShell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $script @flags 2>&1
    }
    return @{ Exit = $LASTEXITCODE; Text = $lines -join [char]10 }
}

function Assert-Result($run, $code, $pattern) {
    if ($run.Exit -ne $code -or $run.Text -notmatch $pattern) {
        throw "Expected exit $code and /$pattern/. Got $($run.Exit): $($run.Text)"
    }
}

try {
    $dir = New-Case 'probe'
    Fake-Version $dir 'bin' 'claude' '2.1.336 (Claude Code)'
    $run = Run-Setup $dir @('-ProbePrerequisites')
    Assert-Result $run 0 'CW\|claude\|found\|2\.1\.336\|'
    Assert-Result $run 0 'CW\|codex\|missing\|\|'
    if ($run.Text -match 'CW\|node\|') { throw 'Node.js should not be probed.' }
    if (Test-Path -LiteralPath (Join-Path $dir '.claude')) { throw 'Probe made an installation directory.' }
    Assert-Result (Run-Setup $dir @()) 0 'standalone setup selected'
    Write-Host 'PASS: version probe (no Node) and standalone dispatch'

    $dir = New-Case 'selected'
    Fake-Version $dir 'fresh' 'claude' '2.1.340 (Claude Code)'
    Fake-Manager $dir 'winget' @('echo %CW_SETUP_TEST_ROOT%\fresh>"%CW_SETUP_TEST_ROOT%\registry-path.txt"', 'echo MOCK winget progress', 'exit /b 0')
    $run = Run-Setup $dir @('-InstallClaude')
    Assert-Result $run 0 'CW\|claude\|installed\|2\.1\.340\|'
    Assert-Result $run 0 'CW\|git\|skipped\|'
    Assert-Result $run 0 'MOCK winget progress'
    $calls = @(Get-Content -LiteralPath (Join-Path $dir 'calls.txt'))
    if ($calls.Count -ne 1 -or $calls[0] -notmatch '--id Anthropic.ClaudeCode') { throw "Wrong selections: $calls" }
    Assert-Result (Run-Setup $dir @('-PrerequisitesOnly', '-InstallClaude')) 0 'CW\|claude\|already\|2\.1\.340\|'
    if (@(Get-Content -LiteralPath (Join-Path $dir 'calls.txt')).Count -ne 1) { throw 'Already installed tool was installed again.' }
    Write-Host 'PASS: explicit selection, streamed output, refreshed registry PATH, and idempotence'

    $dir = New-Case 'npm'
    Fake-Version $dir 'fresh' 'opencode' '2.4.4'
    Fake-Manager $dir 'npm' @('echo %CW_SETUP_TEST_ROOT%\fresh>"%CW_SETUP_TEST_ROOT%\registry-path.txt"', 'exit /b 0')
    Assert-Result (Run-Setup $dir @('-PrerequisitesOnly', '-InstallOpenCode')) 0 'CW\|opencode\|installed\|2\.4\.4\|'
    $calls = @(Get-Content -LiteralPath (Join-Path $dir 'calls.txt'))
    if ($calls.Count -ne 1 -or $calls[0].Trim() -ne 'install -g @opencode/cli') { throw "Wrong OpenCode command: $calls" }
    Write-Host 'PASS: OpenCode is installed when npm is present'

    $dir = New-Case 'winget-missing'
    Assert-Result (Run-Setup $dir @('-PrerequisitesOnly', '-InstallGit')) 1 'CW\|git\|failed\|\|WinGet was not found.*https://git-scm\.com/install/windows'
    Assert-Result (Run-Setup $dir @('-PrerequisitesOnly', '-InstallOpenCode')) 1 'CW\|opencode\|failed\|\|Install the standalone OpenCode CLI'
    Write-Host 'PASS: missing package manager reports the official download without requiring Node'

    foreach ($case in @(
        @{ Name = 'admin'; Code = 740; Pattern = '0x000002E4.*Administrator permission' },
        @{ Name = 'winget-code'; Code = 42; Pattern = '0x0000002A.*winget install --id Git.Git' },
        @{ Name = 'path'; Code = 0; Pattern = 'refreshed PATH.*new terminal or sign out and in' }
    )) {
        $dir = New-Case $case.Name
        Fake-Manager $dir 'winget' @("exit /b $($case.Code)")
        Assert-Result (Run-Setup $dir @('-PrerequisitesOnly', '-InstallGit')) 1 $case.Pattern
    }
    Write-Host 'PASS: elevation, WinGet error code, and stale PATH fixes'

    $dir = New-Case 'bundled'
    $run = Run-Setup $dir @('-Bundled', '-SelectPrerequisites')
    Assert-Result $run 1 'CW\|bridge\|skipped\|\|Bridge is in place\. Finish Claude Code above'
    if (Test-Path -LiteralPath (Join-Path $dir 'calls.txt')) { throw 'Unselected tools must stay untouched.' }
    Write-Host 'PASS: bundled setup skips bridge cleanly when Claude Code is missing'

    $dir = New-Case 'desktop-only'
    New-Item -ItemType Directory -Path (Join-Path $dir 'Claude') | Out-Null
    New-Item -ItemType File -Path (Join-Path $dir 'busy') | Out-Null
    Assert-Result (Run-Setup $dir @('-Bundled','-SelectPrerequisites','-RegisterOnly')) 1 'Close Claude Code'
    if (Test-Path -LiteralPath (Join-Path $dir 'registration.txt')) { throw 'Registration ran while Claude was busy.' }
    Remove-Item -LiteralPath (Join-Path $dir 'busy')
    Assert-Result (Run-Setup $dir @('-Bundled','-SelectPrerequisites','-RegisterOnly')) 0 'CW\|bridge\|installed'
    Write-Host 'PASS: desktop-only registration waits for Claude to exit'

    $dir = New-Case 'register-selected'
    Fake-Version $dir 'fresh' 'claude' '2.1.336'
    Fake-Manager $dir 'winget' @('echo %CW_SETUP_TEST_ROOT%\fresh>"%CW_SETUP_TEST_ROOT%\registry-path.txt"', 'exit /b 0')
    $run = Run-Setup $dir @('-Bundled', '-SelectPrerequisites', '-InstallClaude', '-RegisterOnly')
    Assert-Result $run 0 'CW\|claude\|installed\|2\.1\.336\|'
    Assert-Result $run 0 'CW\|bridge\|installed\|\|Registered as workers'
    if ((Get-Content -LiteralPath (Join-Path $dir 'registration.txt') -Raw) -notmatch 'install --register-only') {
        throw 'Bridge registration did not invoke workers-bridge install --register-only.'
    }
    Write-Host 'PASS: selected Claude Code enables workers-bridge registration in the same run without Node'

    $dir = New-Case 'strict-flags'
    foreach ($flags in @(
        @{ Args = @('-InstallGit:$false'); Exit = 0; Pattern = 'CW\|git\|skipped' },
        @{ Args = @('-Bundled'); Exit = 1; Pattern = 'CW\|bridge\|skipped' }
    )) {
        Assert-Result (Run-Setup $dir $flags.Args) $flags.Exit $flags.Pattern
    }
    $run = Run-Setup $dir @('-InstallNode')
    if ($run.Exit -eq 0 -or $run.Text -match 'standalone setup selected') { throw 'Removed -InstallNode flag was accepted.' }
    $run = Run-Setup $dir @('-InstallGti')
    if ($run.Exit -eq 0 -or $run.Text -match 'standalone setup selected') { throw 'Unknown flag reached standalone setup.' }
    Write-Host 'PASS: strict flags reject removed -InstallNode and unknown flags'

    $dir = New-Case 'version-errors'
    Set-Content -LiteralPath (Join-Path $dir 'bin\git.cmd') -Encoding ascii -Value @('@echo 2.55.0', '@exit /b 9')
    Fake-Version $dir 'bin' 'claude' 'version unavailable'
    $run = Run-Setup $dir @('-ProbePrerequisites')
    Assert-Result $run 0 'CW\|git\|missing\|\|.*exit code 9'
    Assert-Result $run 0 'CW\|claude\|missing\|\|.*could not confirm it'
    Write-Host 'PASS: failed or unreadable versions are not ready'
} finally {
    Remove-Item Env:CW_SETUP_TEST_ROOT -ErrorAction SilentlyContinue
    $resolved = [IO.Path]::GetFullPath($root)
    $tempBase = [IO.Path]::GetFullPath([IO.Path]::GetTempPath()).TrimEnd('\') + '\'
    if ($resolved.StartsWith($tempBase, [StringComparison]::OrdinalIgnoreCase) -and
        (Split-Path -Leaf $resolved).StartsWith('claude-workers-prereqs-')) {
        Remove-Item -LiteralPath $resolved -Recurse -Force
    }
}
