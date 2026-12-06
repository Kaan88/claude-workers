# Compiles only the wizard code and a mock script. There are no app files,
# package manager calls, installer registration, or shortcuts in the fixture.
param([string]$Iscc = "")
$ErrorActionPreference = 'Stop'
if (!$Iscc) { $Iscc = Join-Path ${env:ProgramFiles(x86)} 'Inno Setup 6\ISCC.exe' }
if (!(Test-Path -LiteralPath $Iscc)) { throw 'Specify -Iscc with the path to the Inno Setup compiler.' }
$root = Join-Path ([IO.Path]::GetTempPath()) ('cw-inno-exit-' + [Guid]::NewGuid())
New-Item -ItemType Directory -Path $root | Out-Null
$include = Join-Path (Split-Path -Parent $PSScriptRoot) 'packaging\inno\prerequisites.iss'
try {
    $mock = 'param([switch]$Bundled,[switch]$SelectPrerequisites,[switch]$RegisterOnly,
      [switch]$InstallNode,[switch]$InstallClaude,[switch]$ProbePrerequisites)
foreach ($item in (''node'',''claude'',''opencode'',''codex'',''git'')) {
    Write-Host "CW|$item|already|1.2.3||"
}
if ($env:CW_INNO_FIXTURE_FAIL -eq ''yes'') {
    Write-Host ''CW|bridge|failed||Fixture registration failed.|''
    exit 37
}
Write-Host ''CW|bridge|installed||Fixture registered.|''
exit 0'
    $fixture = '[Setup]
AppName=Claude Workers exit-code test
AppVersion=1.0
DefaultDirName={tmp}\cw-install-exit-test
PrivilegesRequired=lowest
Uninstallable=no
CreateUninstallRegKey=no
DisableDirPage=yes
OutputBaseFilename=fixture
OutputDir={#SourcePath}

[Files]
Source: "mock.ps1"; DestName: "probe-prerequisites.ps1"; Flags: dontcopy
Source: "mock.ps1"; DestDir: "{app}\bridge"; DestName: "setup.ps1"

[Code]
#include "CW_PREREQUISITE_SOURCE"'
    [IO.File]::WriteAllText((Join-Path $root 'mock.ps1'), $mock)
    [IO.File]::WriteAllText((Join-Path $root 'fixture.iss'), $fixture.Replace('CW_PREREQUISITE_SOURCE', $include))
    & $Iscc /Q (Join-Path $root 'fixture.iss')
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    foreach ($expected in 0,37) {
        $env:CW_INNO_FIXTURE_FAIL = if ($expected -eq 0) { 'no' } else { 'yes' }
        $app = Join-Path $root ('scratch-app-' + $expected)
        $log = Join-Path $root ('fixture-' + $expected + '.log')
        $args = @('/VERYSILENT','/SUPPRESSMSGBOXES','/NORESTART', ('/DIR="' + $app + '"'), ('/LOG="' + $log + '"'))
        $p = Start-Process -FilePath (Join-Path $root 'fixture.exe') -ArgumentList $args -WindowStyle Hidden -Wait -PassThru
        if ($p.ExitCode -ne $expected) {
            Get-Content -LiteralPath $log -Tail 30 | Out-Host
            throw "Silent installer returned $($p.ExitCode), expected $expected."
        }
        if ($expected -ne 0 -and !(Select-String -LiteralPath $log -Pattern 'Stopping silent setup' -Quiet)) {
            throw 'Silent setup did not log the early stop.'
        }
        Write-Host "PASS: silent wizard returned $expected"
    }
} finally {
    Remove-Item Env:CW_INNO_FIXTURE_FAIL -ErrorAction SilentlyContinue
    $full = [IO.Path]::GetFullPath($root)
    $temp = [IO.Path]::GetFullPath([IO.Path]::GetTempPath()).TrimEnd('\') + '\'
    if ($full.StartsWith($temp, [StringComparison]::OrdinalIgnoreCase) -and (Split-Path -Leaf $full).StartsWith('cw-inno-exit-')) {
        Remove-Item -LiteralPath $full -Recurse -Force
    }
}
