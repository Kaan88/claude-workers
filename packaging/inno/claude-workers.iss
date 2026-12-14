; Per-user Windows x64 installer for the Claude Workers app and its bridge bundle.
#ifndef AppVersion
  #define AppVersion "0.0.0-dev"
#endif
#ifndef AppExe
  #define AppExe "..\..\desktop\target\release\model-gateway-desktop.exe"
#endif
#ifndef BridgeExe
  #define BridgeExe "..\..\bridge\target\release\workers-bridge.exe"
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

[InstallDelete]
Type: files; Name: "{app}\bridge\*.mjs"
Type: files; Name: "{app}\bridge\setup.sh"

[Files]
Source: "..\..\setup.ps1"; DestName: "probe-prerequisites.ps1"; Flags: dontcopy
Source: "{#AppExe}"; DestDir: "{app}"; DestName: "{#AppExeName}"; Flags: ignoreversion
Source: "..\..\desktop\LICENSE"; DestDir: "{app}"; DestName: "desktop-LICENSE.txt"; Flags: ignoreversion
Source: "{#BridgeExe}"; DestDir: "{app}\bridge"; DestName: "workers-bridge.exe"; Flags: ignoreversion
Source: "..\..\setup.ps1"; DestDir: "{app}\bridge"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExeName}"; WorkingDir: "{app}"; AppUserModelID: "ClaudeWorkers.Desktop"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExeName}"; WorkingDir: "{app}"; AppUserModelID: "ClaudeWorkers.Desktop"; Tasks: desktopicon

[Run]
Filename: "{app}\{#AppExeName}"; Description: "Start {#AppName}"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "{app}\bridge\workers-bridge.exe"; Parameters: "uninstall"; Flags: runhidden waituntilterminated; RunOnceId: "UnregisterWorkersBridge"

[Code]
#include "prerequisites.iss"
