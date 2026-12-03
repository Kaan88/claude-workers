; Inno Setup script for Model Gateway on Windows x64: the desktop app (model-gateway-desktop.exe)
; and the command line (model-gateway.exe). Per user: no elevation, nothing outside
; %LOCALAPPDATA% and HKCU.
;
; Build it with build.ps1 beside this file, which builds both programs in release and passes the
; version from desktop\Cargo.toml. Straight with ISCC:
;   ISCC.exe /DAppVersion=0.1.0 [/DAppExe=...] [/DCliExe=...] [/O<output dir>] model-gateway.iss
;
; What it does not touch: the operator's settings and keys in %APPDATA%\model-gateway
; (operator.conf, cf-token, keys.json, Access backups) and a gateway's state in
; %LOCALAPPDATA%\model-gateway. The uninstaller removes only what setup installed, so those stay.

#ifndef AppVersion
  #define AppVersion "0.0.0-dev"
#endif
#define Dash Pos("-", AppVersion)
#if Dash > 0
  #define NumVer Copy(AppVersion, 1, Dash - 1)
#else
  #define NumVer AppVersion
#endif
#ifndef AppExe
  #define AppExe "..\..\target\release\model-gateway-desktop.exe"
#endif
#ifndef CliExe
  #define CliExe "..\..\target\release\model-gateway.exe"
#endif
#define AppName "Model Gateway"
#define AppExeName "model-gateway-desktop.exe"
#define CliExeName "model-gateway.exe"

[Setup]
; The uninstall key is {897D36C2-BD73-4919-BABF-B1BBC20AD0AA}_is1. Never change the AppId.
AppId={{897D36C2-BD73-4919-BABF-B1BBC20AD0AA}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher=Kaan88
VersionInfoVersion={#NumVer}.0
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
UninstallDisplayName={#AppName}
; The desktop app is asked to close before its files are replaced. The command line is left out
; on purpose: a model-gateway.exe that runs is a gateway serving clients, and setup never ends
; it; while it runs, setup says the file is in use and offers to try again.
CloseApplications=yes
CloseApplicationsFilter={#AppExeName}
RestartApplications=no
; Two setups at once would write the same files: the second waits for the first.
SetupMutex=ModelGatewaySetup
OutputDir=..\..\dist
OutputBaseFilename=model-gateway-setup-{#AppVersion}
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
LicenseFile=..\..\LICENSE

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "Create a desktop shortcut"; GroupDescription: "Shortcuts:"; Flags: unchecked
Name: "userpath"; Description: "Add the model-gateway command to my PATH (this user only)"; GroupDescription: "Command line:"; Flags: unchecked

[Files]
Source: "{#AppExe}"; DestDir: "{app}"; DestName: "{#AppExeName}"; Flags: ignoreversion
Source: "{#CliExe}"; DestDir: "{app}"; DestName: "{#CliExeName}"; Flags: ignoreversion
Source: "..\icons\model-gateway.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExeName}"; WorkingDir: "{app}"; Comment: "Operate model-gateway"; AppUserModelID: "ModelGateway.Desktop"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExeName}"; WorkingDir: "{app}"; AppUserModelID: "ModelGateway.Desktop"; Tasks: desktopicon

[Run]
Filename: "{app}\{#AppExeName}"; Description: "Start {#AppName}"; Flags: nowait postinstall skipifsilent

[Code]
#include "user-path.iss"

const
  UserEnvironment = 'Environment';
  PathOwnership = 'Software\Model Gateway\SetupPath';

procedure CurStepChanged(CurStep: TSetupStep);
var
  Changed: Boolean;
begin
  if (CurStep = ssPostInstall) and WizardIsTaskSelected('userpath') then begin
    if not AddUserPath(UserEnvironment, PathOwnership, ExpandConstant('{app}'), Changed) then
      SuppressibleMsgBox('Model Gateway was installed, but Setup could not finish adding it to your PATH.',
        mbInformation, MB_OK, IDOK);
    if Changed then NotifyEnvironmentChanged;
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Changed: Boolean;
begin
  if CurUninstallStep = usPostUninstall then begin
    if not RemoveUserPaths(UserEnvironment, PathOwnership, Changed) then
      SuppressibleMsgBox('Setup could not safely remove its PATH entry. Check your user PATH in Windows Environment Variables.',
        mbInformation, MB_OK, IDOK);
    if Changed then NotifyEnvironmentChanged;
  end;
end;
