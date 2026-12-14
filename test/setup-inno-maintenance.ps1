# Disposable Inno installation. No shortcuts, registry entry or real Claude profiles.
param(
    [string]$Iscc = (Join-Path ${env:ProgramFiles(x86)} 'Inno Setup 6\ISCC.exe'),
    [string]$Bridge = $env:WORKERS_BRIDGE_BIN
)
$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
if (!$Bridge) { $Bridge = Join-Path $repo 'bridge\target\release\workers-bridge.exe' }
$root = Join-Path ([IO.Path]::GetTempPath()) ('cw-maintenance-' + [Guid]::NewGuid())
$app = Join-Path $root 'test app'
$exe = Join-Path $app 'bridge\workers-bridge.exe'
$profileDir = Join-Path $root 'home'
$fake = Join-Path $root 'opencode.exe'
$children = @()
$saved = @{}
function Set-FixtureVariable($Name, $Value) {
    if (!$saved.ContainsKey($Name)) { $saved[$Name] = [Environment]::GetEnvironmentVariable($Name) }
    [Environment]::SetEnvironmentVariable($Name, $Value)
}
function Invoke-Fixture($File, $Label, $Expected = 0) {
    $log = Join-Path $root "$Label.log"
    $flags = @('/VERYSILENT','/SUPPRESSMSGBOXES','/NORESTART',('/LOG="' + $log + '"'))
    if ($File -eq $setup) { $flags += '/DIR="' + $app + '"' }
    $p = Start-Process -FilePath $File -ArgumentList $flags -WindowStyle Hidden -Wait -PassThru
    if ($p.ExitCode -ne $Expected) {
        Get-Content -LiteralPath $log -Tail 35 | Out-Host
        throw "$Label returned $($p.ExitCode), expected $Expected"
    }
    Write-Host "PASS: $Label returned $Expected"
}
function Start-FixtureBridge($File, $Arguments = '') {
    $info = [Diagnostics.ProcessStartInfo]::new($File, $Arguments)
    $info.WorkingDirectory = $profileDir
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardInput = $true
    $p = [Diagnostics.Process]::Start($info)
    $script:children += $p
    return $p
}
try {
    New-Item -ItemType Directory -Path $profileDir | Out-Null
    foreach ($name in 'USERPROFILE','HOME','APPDATA','LOCALAPPDATA','WORKERS_HOME','WORKERS_STATE_DIR','CODEX_HOME') {
        Set-FixtureVariable $name $profileDir
    }
    Set-FixtureVariable WORKERS_FILE (Join-Path $profileDir 'workers.json')
    Set-FixtureVariable CW_TEST_BUSY ''
    $code = [IO.File]::ReadAllText((Join-Path $repo 'packaging\inno\prerequisites.iss'))
    # Simulate Claude independently of real sessions. Keep the bridge path check intact.
    $code = $code.Replace('$_.ProcessName -in', '$env:CW_TEST_BUSY -in')
    [IO.File]::WriteAllText((Join-Path $root 'fixture.inc'), $code)
    Copy-Item -LiteralPath $Bridge -Destination (Join-Path $root 'workers-bridge.exe')
    $mock = @'
param([switch]$Bundled,[switch]$SelectPrerequisites,[switch]$RegisterOnly,
      [switch]$InstallClaude,[switch]$ProbePrerequisites)
foreach ($item in 'claude','opencode','codex','git') { Write-Host "CW|$item|already|1.2.3||" }
Write-Host 'CW|bridge|installed||Fixture ready.|'
'@
    [IO.File]::WriteAllText((Join-Path $root 'mock.ps1'), $mock)
    $fixture = @'
[Setup]
AppName=Claude Workers maintenance fixture
AppVersion=1.0
DefaultDirName={tmp}\cw-maintenance
PrivilegesRequired=lowest
ArchitecturesInstallIn64BitMode=x64compatible
CreateUninstallRegKey=no
CloseApplicationsFilter=claude-workers.exe
RestartApplications=no
OutputBaseFilename=fixture
OutputDir={#SourcePath}
[Files]
Source: "mock.ps1"; DestName: "probe-prerequisites.ps1"; Flags: dontcopy
Source: "mock.ps1"; DestDir: "{app}\bridge"; DestName: "setup.ps1"
Source: "workers-bridge.exe"; DestDir: "{app}\bridge"; Flags: ignoreversion
[Code]
#include "fixture.inc"
'@
    $source = Join-Path $root 'fixture.iss'
    [IO.File]::WriteAllText($source, $fixture)
    & $Iscc /Q $source
    if ($LASTEXITCODE) { throw 'Fixture compilation failed.' }
    $setup = Join-Path $root 'fixture.exe'
    Invoke-Fixture $setup 'install'
    $other = Start-FixtureBridge (Join-Path $root 'workers-bridge.exe')
    $installed = Start-FixtureBridge $exe
    # Launch a real supervisor with a fake service bound only to loopback.
    $service = Join-Path $profileDir 'job-service'
    New-Item -ItemType Directory -Path $service -Force | Out-Null
    Copy-Item -LiteralPath (Get-Command node.exe).Source -Destination $fake
    Set-FixtureVariable OPENCODE_EXE $fake
    Set-FixtureVariable FAKE_DIR $service
    Set-FixtureVariable FAKE_NO_SERVICE ''
    Set-FixtureVariable NODE_OPTIONS ('--import ' + ([uri](Join-Path $PSScriptRoot 'fake-opencode.mjs')).AbsoluteUri)
    $listener = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, 0)
    $listener.Start()
    $port = $listener.LocalEndpoint.Port
    $listener.Stop()
    $manifest = Join-Path $service 'generation.json'
    $registration = Join-Path $service 'state\opencode\service.json'
    [IO.File]::WriteAllText($manifest, (@{hash='fixture';launch='fixture';port=$port} | ConvertTo-Json))
    $supervisor = Start-FixtureBridge $exe 'supervise fixture'
    for ($i = 0; $i -lt 100 -and !(Test-Path -LiteralPath $registration); $i++) { Start-Sleep -Milliseconds 100 }
    if (!(Test-Path -LiteralPath $registration)) { throw 'Fixture service did not start.' }
    Invoke-Fixture $setup 'upgrade'
    if (!$installed.HasExited -or $installed.ExitCode -ne 0 -or $other.HasExited) {
        throw 'Expected a graceful shutdown of only the installed executable.'
    }
    $generation = Get-Content -Raw -LiteralPath $manifest | ConvertFrom-Json
    if (!$supervisor.HasExited -or $supervisor.ExitCode -ne 0 -or (Test-Path -LiteralPath $registration) -or
        $generation.pid -or $generation.stopping -or $generation.hash -ne 'fixture') {
        throw 'Expected clean supervisor retirement and an idle manifest.'
    }
    Write-Host 'PASS: other installation untouched, bridge and supervisor exited gracefully'
    $uninstaller = Join-Path $app 'unins000.exe'
    $account = Join-Path $profileDir 'second'
    New-Item -ItemType Directory -Path $account | Out-Null
    $second = Join-Path $account '.claude.json'
    $primary = Join-Path $profileDir '.claude.json'
    [IO.File]::WriteAllText($env:WORKERS_FILE, (@{claudeAccounts=@($account)} | ConvertTo-Json))
    & $exe install --register-only
    if ($LASTEXITCODE -or !(Test-Path -LiteralPath $second)) { throw 'Temporary account registration failed.' }
    $original = [IO.File]::ReadAllText($primary)
    $registered = [IO.File]::ReadAllText($second)
    $leftover = Start-FixtureBridge $exe
    Set-FixtureVariable CW_TEST_BUSY 'claude'
    Invoke-Fixture $uninstaller 'claude-open' 1
    if ($leftover.HasExited -or [IO.File]::ReadAllText($primary) -ne $original) {
        throw 'Uninstall changed a running installation.'
    }
    Set-FixtureVariable CW_TEST_BUSY ''
    [IO.File]::WriteAllText($second, '{')
    Invoke-Fixture $uninstaller 'bad-account' 1
    if (!(Test-Path -LiteralPath $exe) -or !$leftover.HasExited -or
        [IO.File]::ReadAllText($primary) -ne $original -or
        !(Select-String -LiteralPath (Join-Path $root 'bad-account.log') -SimpleMatch $second -Quiet)) {
        throw 'Expected checked unregister failure with filename and intact installation.'
    }
    $edited = $registered | ConvertFrom-Json -AsHashtable
    $edited.mcpServers.workers.env.WORKERS_TASKS = '1'
    [IO.File]::WriteAllText($second, ($edited | ConvertTo-Json -Depth 8))
    Invoke-Fixture $uninstaller 'modified-account' 1
    if (!(Test-Path -LiteralPath $exe) -or [IO.File]::ReadAllText($primary) -ne $original -or
        !(Select-String -LiteralPath (Join-Path $root 'modified-account.log') -SimpleMatch $second -Quiet)) {
        throw 'Uninstall would strand a modified registration.'
    }
    [IO.File]::WriteAllText($second, $registered)
    Invoke-Fixture $uninstaller 'uninstall'
    if ((Test-Path -LiteralPath $exe) -or (Get-Content -Raw -LiteralPath $primary | ConvertFrom-Json).mcpServers.workers -or
        (Get-Content -Raw -LiteralPath $second | ConvertFrom-Json).mcpServers.workers) {
        throw 'Installation or registrations still present.'
    }
} finally {
    if ($fake -and (Test-Path -LiteralPath $fake)) {
        Get-Process -Name opencode -ErrorAction SilentlyContinue | Where-Object Path -eq $fake |
            ForEach-Object { $_.Kill(); $_.WaitForExit() }
    }
    foreach ($child in $children) {
        $child.StandardInput.Close()
        if (!$child.WaitForExit(3000)) { $child.Kill(); $child.WaitForExit() }
        $child.Dispose()
    }
    foreach ($name in $saved.Keys) { [Environment]::SetEnvironmentVariable($name, $saved[$name]) }
    $full = [IO.Path]::GetFullPath($root)
    $temp = [IO.Path]::GetFullPath([IO.Path]::GetTempPath()).TrimEnd('\') + '\'
    if ($full.StartsWith($temp, [StringComparison]::OrdinalIgnoreCase) -and (Split-Path -Leaf $full).StartsWith('cw-maintenance-')) {
        Remove-Item -LiteralPath $full -Recurse -Force
    }
}
