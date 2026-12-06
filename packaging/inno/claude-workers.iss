; Per-user Windows x64 installer for the Claude Workers app and its bridge bundle.
#ifndef AppVersion
  #define AppVersion "0.0.0-dev"
#endif
#ifndef AppExe
  #define AppExe "..\..\desktop\target\release\model-gateway-desktop.exe"
#endif
#define AppName "Claude Workers"
#define AppExeName "claude-workers.exe"

[Setup]
AppId={{a95ad41d-45dc-4d47-a6bc-67ba26bd9cd9}
AppName={#AppName}
AppVersion={#AppVersion}
AppPublisher=Kaan88
VersionInfoProductName={#AppName}
VersionInfoDescription={#AppName} setup
DefaultDirName={localappdata}\Programs\{#AppName}
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.17763
SetupIconFile=..\icons\model-gateway.ico
UninstallDisplayIcon={app}\{#AppExeName}
CloseApplications=yes
CloseApplicationsFilter={#AppExeName}
RestartApplications=no
ChangesEnvironment=yes
SetupMutex=ClaudeWorkersSetup
OutputDir=..\..\dist
OutputBaseFilename=claude-workers-setup-{#AppVersion}
Compression=lzma2
SolidCompression=yes
WizardStyle=modern

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "Create a desktop shortcut"; GroupDescription: "Shortcuts:"; Flags: unchecked

[Files]
Source: "{#AppExe}"; DestDir: "{app}"; DestName: "{#AppExeName}"; Flags: ignoreversion
Source: "..\..\desktop\LICENSE"; DestDir: "{app}"; DestName: "desktop-LICENSE.txt"; Flags: ignoreversion
Source: "..\..\*.mjs"; DestDir: "{app}\bridge"; Flags: ignoreversion
Source: "..\..\setup.ps1"; DestDir: "{app}\bridge"; Flags: ignoreversion
Source: "..\..\setup.sh"; DestDir: "{app}\bridge"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExeName}"; WorkingDir: "{app}"; AppUserModelID: "ClaudeWorkers.Desktop"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExeName}"; WorkingDir: "{app}"; AppUserModelID: "ClaudeWorkers.Desktop"; Tasks: desktopicon

[Run]
Filename: "{app}\{#AppExeName}"; Description: "Start {#AppName}"; Flags: nowait postinstall skipifsilent

[Code]
procedure CurStepChanged(CurStep: TSetupStep);
var
  ResultCode: Integer;
begin
  if CurStep <> ssPostInstall then
    Exit;
  WizardForm.StatusLabel.Caption := 'Setting up the Claude Workers bridge...';
  ResultCode := 0;
  if not ExecAndLogOutput(
    ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe'),
    '-NoProfile -NonInteractive -ExecutionPolicy Bypass -File "' + ExpandConstant('{app}\bridge\setup.ps1') + '" -Bundled',
    ExpandConstant('{app}'), SW_HIDE, ewWaitUntilTerminated, ResultCode, nil) or (ResultCode <> 0) then
  begin
    Log(Format('Bridge setup exited with status %d.', [ResultCode]));
    SuppressibleMsgBox('The app was installed. Open Claude Workers and use the Bridge page to finish setup.',
      mbInformation, MB_OK, IDOK);
  end;
end;
