# Run with Windows PowerShell or pwsh. All subprocesses run against temporary CLI shims.
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
$repo = Split-Path -Parent $PSScriptRoot
$source = [IO.File]::ReadAllText((Join-Path $repo 'setup.ps1'))
$legacy = $source.IndexOf('# 1. Node.js')
if ($legacy -lt 0) { throw 'Could not guard the legacy setup entry point.' }
$source = $source.Substring(0,$legacy) + "Write-Host 'legacy setup selected'" + [char]10
$source = $source.Replace('$ErrorActionPreference = "Continue"', @'
if (!$env:CW_SETUP_TEST_ROOT -or !(Test-Path -LiteralPath (Join-Path $env:CW_SETUP_TEST_ROOT '.fixture'))) {
    throw 'Missing fixture guard.'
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
foreach ($id in 'node','opencode','codex','git') {
    $source = $source.Replace("Command = '$id.exe'", "Command = '$id.cmd'")
}

$powerShell = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
$root = Join-Path ([IO.Path]::GetTempPath()) ('claude-workers-prereqs-' + [Guid]::NewGuid())
New-Item -ItemType Directory -Path $root | Out-Null

function New-Case($name) {
    $dir = Join-Path $root $name
    New-Item -ItemType Directory -Path $dir | Out-Null
    foreach ($sub in 'bin','fresh','bundle') { New-Item -ItemType Directory -Path (Join-Path $dir $sub) | Out-Null }
    [IO.File]::WriteAllText((Join-Path $dir '.fixture'), '')
    [IO.File]::WriteAllText((Join-Path $dir 'bundle\setup.ps1'), $source)
    Get-ChildItem -LiteralPath $repo -File -Filter '*.mjs' | Copy-Item -Destination (Join-Path $dir 'bundle')
    Copy-Item -LiteralPath (Join-Path $repo 'setup.sh') -Destination (Join-Path $dir 'bundle')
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
    $lines = & $powerShell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $script @flags
    return @{ Exit = $LASTEXITCODE; Text = $lines -join [char]10 }
}

function Assert-Result($run, $code, $pattern) {
    if ($run.Exit -ne $code -or $run.Text -notmatch $pattern) {
        throw "Expected exit $code and /$pattern/. Got $($run.Exit): $($run.Text)"
    }
}

try {
    $dir = New-Case 'probe'
    Fake-Version $dir 'bin' 'node' 'v22.16.0'
    Fake-Version $dir 'bin' 'claude' '2.1.336 (Claude Code)'
    $run = Run-Setup $dir @('-ProbePrerequisites')
    Assert-Result $run 0 'CW\|node\|found\|22\.16\.0\|'
    Assert-Result $run 0 'CW\|claude\|found\|2\.1\.336\|'
    Assert-Result $run 0 'CW\|codex\|missing\|\|'
    if (Test-Path -LiteralPath (Join-Path $dir '.claude')) { throw 'Probe made an installation directory.' }
    Assert-Result (Run-Setup $dir @()) 0 'legacy setup selected'
    Write-Host 'PASS: version probe and legacy dispatch'

    $dir = New-Case 'selected'
    Fake-Version $dir 'bin' 'node' 'v16.20.2'
    Fake-Version $dir 'fresh' 'node' 'v24.0.0'
    Fake-Manager $dir 'winget' @('echo %CW_SETUP_TEST_ROOT%\fresh>"%CW_SETUP_TEST_ROOT%\registry-path.txt"', 'echo MOCK winget progress', 'exit /b 0')
    $run = Run-Setup $dir @('-InstallNode')
    Assert-Result $run 0 'CW\|node\|installed\|24\.0\.0\|'
    Assert-Result $run 0 'CW\|claude\|skipped\|'
    Assert-Result $run 0 'MOCK winget progress'
    $calls = @(Get-Content -LiteralPath (Join-Path $dir 'calls.txt'))
    if ($calls.Count -ne 1 -or $calls[0] -notmatch '--id OpenJS.NodeJS.LTS') { throw "Wrong selections: $calls" }
    Assert-Result (Run-Setup $dir @('-PrerequisitesOnly','-InstallNode')) 0 'CW\|node\|already\|24\.0\.0\|'
    if (@(Get-Content -LiteralPath (Join-Path $dir 'calls.txt')).Count -ne 1) { throw 'Already installed tool was installed again.' }
    Write-Host 'PASS: explicit selection, streamed output, refreshed registry PATH, and idempotence'

    $dir = New-Case 'npm'
    Fake-Version $dir 'fresh' 'opencode' '2.4.4'
    Fake-Manager $dir 'npm' @('echo %CW_SETUP_TEST_ROOT%\fresh>"%CW_SETUP_TEST_ROOT%\registry-path.txt"', 'exit /b 0')
    Assert-Result (Run-Setup $dir @('-PrerequisitesOnly','-InstallOpenCode')) 0 'CW\|opencode\|installed\|2\.4\.4\|'
    $calls = @(Get-Content -LiteralPath (Join-Path $dir 'calls.txt'))
    if ($calls.Count -ne 1 -or $calls[0].Trim() -ne 'install -g @opencode/cli') { throw "Wrong OpenCode command: $calls" }
    Write-Host 'PASS: OpenCode is installed with the supported CLI package'

    $dir = New-Case 'winget-missing'
    Assert-Result (Run-Setup $dir @('-PrerequisitesOnly','-InstallGit')) 1 'CW\|git\|failed\|\|WinGet was not found.*https://git-scm\.com/install/windows'
    Assert-Result (Run-Setup $dir @('-PrerequisitesOnly','-InstallOpenCode')) 1 'CW\|opencode\|failed\|\|npm was not found'
    Write-Host 'PASS: missing package manager reports the official download'

    foreach ($case in @(
        @{ Name = 'admin'; Code = 740; Pattern = '0x000002E4.*Administrator permission' },
        @{ Name = 'winget-code'; Code = 42; Pattern = '0x0000002A.*winget install --id Git.Git' },
        @{ Name = 'path'; Code = 0; Pattern = 'refreshed PATH.*new terminal or sign out and in' }
    )) {
        $dir = New-Case $case.Name
        Fake-Manager $dir 'winget' @("exit /b $($case.Code)")
        Assert-Result (Run-Setup $dir @('-PrerequisitesOnly','-InstallGit')) 1 $case.Pattern
    }
    Write-Host 'PASS: elevation, WinGet error code, and stale PATH fixes'

    $dir = New-Case 'bundled'
    $run = Run-Setup $dir @('-Bundled','-SelectPrerequisites')
    Assert-Result $run 1 'CW\|bridge\|skipped\|\|Bridge files are in place'
    if (!(Test-Path -LiteralPath (Join-Path $dir '.claude\mcp-servers\workers\server.mjs'))) { throw 'Expected bundle files in the fixture.' }
    if (Test-Path -LiteralPath (Join-Path $dir 'calls.txt')) { throw 'Unselected tools must stay untouched.' }
    Write-Host 'PASS: bundled setup installs files without implicitly installing any tool'

    $dir = New-Case 'register-selected'
    Fake-Version $dir 'bin' 'claude' '2.1.336'
    Set-Content -LiteralPath (Join-Path $dir 'fresh\node.cmd') -Encoding ascii -Value @(
        '@echo off',
        'if "%~1"=="--version" (echo v24.0.0 & exit /b 0)',
        'echo %*>>"%CW_SETUP_TEST_ROOT%\registration.txt"',
        'exit /b 0'
    )
    Fake-Manager $dir 'winget' @('echo %CW_SETUP_TEST_ROOT%\fresh>"%CW_SETUP_TEST_ROOT%\registry-path.txt"', 'exit /b 0')
    $run = Run-Setup $dir @('-Bundled','-SelectPrerequisites','-InstallNode','-InstallClaude')
    Assert-Result $run 0 'CW\|node\|installed\|24\.0\.0\|'
    Assert-Result $run 0 'CW\|claude\|already\|2\.1\.336\|'
    Assert-Result $run 0 'CW\|bridge\|installed\|\|Registered as workers'
    if ((Get-Content -LiteralPath (Join-Path $dir 'registration.txt') -Raw) -notmatch 'install.mjs.*--skip-smoke --bridge-dir') {
        throw 'Bridge registration did not use the Node.js executable found after install.'
    }
    Write-Host 'PASS: selected prerequisites are available to registration in the same run'
} finally {
    Remove-Item Env:CW_SETUP_TEST_ROOT -ErrorAction SilentlyContinue
    $resolved = [IO.Path]::GetFullPath($root)
    $tempBase = [IO.Path]::GetFullPath([IO.Path]::GetTempPath()).TrimEnd('\') + '\'
    if ($resolved.StartsWith($tempBase, [StringComparison]::OrdinalIgnoreCase) -and
        (Split-Path -Leaf $resolved).StartsWith('claude-workers-prereqs-')) {
        Remove-Item -LiteralPath $resolved -Recurse -Force
    }
}
