const
  LastPrerequisite = 3;

var
  PrerequisitePage: TWizardPage;
  SetupProgress: TOutputProgressWizardPage;
  SetupSummary: TOutputMsgMemoWizardPage;
  SetupLog: TNewMemo;
  SetupLinks: TNewLinkLabel;
  PrerequisiteChoice: array[0..LastPrerequisite] of TNewCheckBox;
  PrerequisiteState: array[0..LastPrerequisite] of TNewStaticText;
  PrerequisiteId, PrerequisiteName, PrerequisiteUse, PrerequisiteFlag: array[0..LastPrerequisite] of String;
  ProbeComplete: Boolean;
  SummaryText, FailedLinks: String;
  ResultsReceived, SetupFailureCode: Integer;
  ProgressLogIssue: String;
  UnregisterDetail: String;

procedure SetPrerequisite(Index: Integer; Id, Name, Purpose, Flag: String);
begin
  PrerequisiteId[Index] := Id;
  PrerequisiteName[Index] := Name;
  PrerequisiteUse[Index] := Purpose;
  PrerequisiteFlag[Index] := Flag;
end;

procedure OpenOfficialDownload(Sender: TObject; const Link: String; LinkType: TSysLinkType);
var
  ExitCode: Integer;
begin
  if (LinkType = sltURL) and (Copy(Link, 1, 8) = 'https://') then
    if not ShellExec('open', Link, '', '', SW_SHOWNORMAL, ewNoWait, ExitCode) then
      SuppressibleMsgBox('Could not open the official download. Copy its URL from the results.',
        mbInformation, MB_OK, IDOK);
end;

procedure InitializeWizard;
var
  I, Y: Integer;
  Purpose: TNewStaticText;
begin
  SetPrerequisite(0, 'claude', 'Claude Code', 'Hosts the workers bridge and runs Claude workers.', '-InstallClaude');
  SetPrerequisite(1, 'opencode', 'OpenCode', 'Runs workers that use OpenCode agents.', '-InstallOpenCode');
  SetPrerequisite(2, 'codex', 'Codex CLI', 'Runs GPT workers through Codex.', '-InstallCodex');
  SetPrerequisite(3, 'git', 'Git', 'Enables Git updates and Claude Code Bash tools on Windows.', '-InstallGit');

  PrerequisitePage := CreateCustomPage(wpSelectDir, 'What to install',
    'Choose the tools to install with Claude Workers.');
  for I := 0 to LastPrerequisite do
  begin
    Y := ScaleY(4 + I * 37);
    PrerequisiteChoice[I] := TNewCheckBox.Create(PrerequisitePage);
    PrerequisiteChoice[I].Parent := PrerequisitePage.Surface;
    PrerequisiteChoice[I].SetBounds(0, Y, ScaleX(205), ScaleY(18));
    PrerequisiteChoice[I].Caption := PrerequisiteName[I];
    PrerequisiteChoice[I].Checked := I = 0;
    PrerequisiteChoice[I].Enabled := I > 0;
    if I = 0 then
      PrerequisiteChoice[I].Caption := PrerequisiteChoice[I].Caption + ' (required)';

    PrerequisiteState[I] := TNewStaticText.Create(PrerequisitePage);
    PrerequisiteState[I].Parent := PrerequisitePage.Surface;
    PrerequisiteState[I].SetBounds(ScaleX(207), Y + ScaleY(2), ScaleX(190), ScaleY(17));
    PrerequisiteState[I].Caption := 'Checking...';

    Purpose := TNewStaticText.Create(PrerequisitePage);
    Purpose.Parent := PrerequisitePage.Surface;
    Purpose.SetBounds(ScaleX(20), Y + ScaleY(20), PrerequisitePage.SurfaceWidth - ScaleX(20), ScaleY(15));
    Purpose.Caption := PrerequisiteUse[I];
  end;
  SetupProgress := CreateOutputProgressPage('Setting up Claude Workers',
    'Installing selected tools and registering the workers bridge.');
  SetupLog := TNewMemo.Create(SetupProgress);
  SetupLog.Parent := SetupProgress.Surface;
  SetupLog.SetBounds(0, ScaleY(62), SetupProgress.SurfaceWidth, SetupProgress.SurfaceHeight - ScaleY(62));
  SetupLog.ReadOnly := True;
  SetupLog.ScrollBars := ssVertical;

  SetupSummary := CreateOutputMsgMemoPage(wpInstalling, 'Setup results',
    'Review the tools and bridge registration.',
    'Next, open Claude Workers and add a worker, or run workers-bridge.exe cli add from the bridge folder.', '');
  SetupLinks := TNewLinkLabel.Create(SetupSummary);
  SetupLinks.Parent := SetupSummary.Surface;
  SetupLinks.SetBounds(0, SetupSummary.SurfaceHeight - ScaleY(18), SetupSummary.SurfaceWidth, ScaleY(18));
  SetupLinks.OnLinkClick := @OpenOfficialDownload;
  SetupLinks.Visible := False;
end;

function TakeResultField(var Line: String): String;
var
  Stop: Integer;
begin
  Stop := Pos('|', Line);
  if Stop = 0 then
  begin
    Result := Line;
    Line := '';
  end
  else
  begin
    Result := Copy(Line, 1, Stop - 1);
    Delete(Line, 1, Stop);
  end;
end;

function PrerequisiteIndex(const Id: String): Integer;
var
  I: Integer;
begin
  Result := -1;
  for I := 0 to LastPrerequisite do
    if PrerequisiteId[I] = Id then
    begin
      Result := I;
      Exit;
    end;
end;

function VersionLabel(const Version: String): String;
begin
  Result := '';
  if Version <> '' then
    Result := ' (' + Version + ')';
end;

procedure ProbeOutput(const S: String; const Error, FirstLine: Boolean);
var
  Line, Id, State, Version: String;
  I: Integer;
begin
  if Error or (Copy(S, 1, 3) <> 'CW|') then
  begin
    Log(S);
    Exit;
  end;
  Line := Copy(S, 4, Length(S));
  Id := TakeResultField(Line);
  State := TakeResultField(Line);
  Version := TakeResultField(Line);
  I := PrerequisiteIndex(Id);
  if I < 0 then
    Exit;
  if State = 'found' then
    PrerequisiteState[I].Caption := 'Already installed' + VersionLabel(Version)
  else if TakeResultField(Line) <> '' then
    PrerequisiteState[I].Caption := 'Needs an update'
  else
    PrerequisiteState[I].Caption := 'Missing';
end;

function PowerShellParameters(const Script: String): String;
begin
  Result := '-NoProfile -NonInteractive -ExecutionPolicy Bypass -File "' + Script + '" ';
end;

procedure CurPageChanged(CurPageID: Integer);
var
  I, ExitCode: Integer;
begin
  if (CurPageID <> PrerequisitePage.ID) or ProbeComplete then
    Exit;
  ProbeComplete := True;
  try
    ExtractTemporaryFile('probe-prerequisites.ps1');
    if not ExecAndLogOutput(
      ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe'),
      PowerShellParameters(ExpandConstant('{tmp}\probe-prerequisites.ps1')) + '-ProbePrerequisites',
      ExpandConstant('{tmp}'), SW_SHOWNORMAL, ewWaitUntilTerminated, ExitCode, @ProbeOutput) then
      Log('Cannot launch PowerShell for prerequisite detection: ' + SysErrorMessage(ExitCode));
  except
    Log(GetExceptionMessage);
  end;
  for I := 0 to LastPrerequisite do
    if PrerequisiteState[I].Caption = 'Checking...' then
      PrerequisiteState[I].Caption := 'Could not check';
end;

procedure SetupOutput(const S: String; const Error, FirstLine: Boolean);
var
  Line, Id, Name, State, Version, Detail, Url, Description: String;
  I: Integer;
begin
  Log(S);
  if Error then
  begin
    ProgressLogIssue := S;
    Exit;
  end;
  if Copy(S, 1, 3) = 'CW|' then
  begin
    Line := Copy(S, 4, Length(S));
    Id := TakeResultField(Line);
    State := TakeResultField(Line);
    Version := TakeResultField(Line);
    Detail := TakeResultField(Line);
    Url := Line;
    I := PrerequisiteIndex(Id);
    if Id = 'bridge' then Name := 'Bridge'
    else if I >= 0 then Name := PrerequisiteName[I]
    else Exit;
    if State = 'installed' then Description := 'Installed'
    else if State = 'already' then Description := 'Already installed'
    else if State = 'failed' then Description := 'Failed'
    else if Id = 'bridge' then Description := 'Registration skipped'
    else Description := 'Not selected';

    Line := Name + ': ' + Description + VersionLabel(Version);
    SummaryText := SummaryText + Line + #13#10;
    if Detail <> '' then
      SummaryText := SummaryText + '  ' + Detail + #13#10;
    if (State = 'failed') and (Copy(Url, 1, 8) = 'https://') then
    begin
      SummaryText := SummaryText + '  ' + Url + #13#10;
      FailedLinks := FailedLinks + '  <a href="' + Url + '">' + Name + '</a>';
    end;
    if (Detail <> '') or (State = 'failed') then
      SummaryText := SummaryText + #13#10;
    ResultsReceived := ResultsReceived + 1;
    SetupProgress.SetProgress(ResultsReceived, LastPrerequisite + 2);
  end else
  begin
    Line := Trim(S);
    if Line = '' then
      Exit;
    if Copy(Line, 1, 4) = '==> ' then
      SetupProgress.SetText(Copy(Line, 5, Length(Line)), '');
  end;
  SetupLog.Lines.Add(Line);
  if SetupLog.Lines.Count > 150 then
    SetupLog.Lines.Delete(0);
  SetupLog.SelStart := Length(SetupLog.Text);
  SendMessage(SetupLog.Handle, $00B7, 0, 0); { EM_SCROLLCARET }
  SetupLog.Update;
end;

function MaintenanceSilent: Boolean;
begin
  if IsUninstaller then Result := UninstallSilent
  else Result := WizardSilent;
end;

{ Claude Code and Desktop both ship Claude.exe. Include the Desktop aliases.
  Treat an unavailable process inventory as unsafe to proceed. }
function ClaudeClosed: Boolean;
var
  Code: Integer;
  MessageText: String;
begin
  Result := False;
  repeat
    Code := -1;
    if Exec(ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe'),
      '-NoProfile -NonInteractive -Command "if (Get-Process -ErrorAction Stop | Where-Object { $_.ProcessName -in ''claude'',''Claude Desktop'',''ClaudeDesktop'',''claude-desktop'' }) { exit 42 }; exit 0"',
      '', SW_HIDE, ewWaitUntilTerminated, Code) and (Code = 0) then
    begin
      Result := True;
      Exit;
    end;
    if Code = 42 then
      MessageText := 'Close all Claude Code sessions and quit Claude Desktop, including its tray icon. Then choose Retry.'
    else
      MessageText := 'Setup could not check running Claude processes. Check Windows PowerShell and retry.';
    Log(MessageText);
    if MaintenanceSilent then Exit;
  until MsgBox(MessageText, mbError, MB_RETRYCANCEL) <> IDRETRY;
end;

{ Run in the selected bridge directory so no user path is interpolated into
  PowerShell source. Pin each process handle before checking its image. Never
  kill a tree, opencode.exe, or a bridge from a different installation. }
function StopInstalledBridge: Boolean;
var
  Dir, Command: String;
  Code: Integer;
begin
  Dir := ExpandConstant('{app}\bridge');
  Result := True;
  if not DirExists(Dir) then Exit;
  Command :=
    '$ErrorActionPreference=''Stop''; ' +
    '$image=[IO.Path]::Combine([Environment]::CurrentDirectory,''workers-bridge.exe''); ' +
    '$oc=[IO.Path]::Combine([Environment]::CurrentDirectory,''opencode-v1'',''workers-bridge.exe''); ' +
    'function Get-InstalledBridge { ' +
    '  foreach ($p in (Get-Process | Where-Object ProcessName -eq ''workers-bridge'')) { ' +
    '    try { $null=$p.Handle; if ($p.MainModule.FileName -in @($image,$oc)) { $p } } ' +
    '    catch { if (!$p.HasExited) { throw } } ' +
    '  } ' +
    '}; ' +
    '$targets=@(Get-InstalledBridge); $clock=[Diagnostics.Stopwatch]::StartNew(); ' +
    '$limit=3000; ' +
    'foreach ($p in $targets) { ' +
    '  try { $event=[Threading.EventWaitHandle]::OpenExisting(''Local\ClaudeWorkersShutdown-''+$p.Id); ' +
    '        $null=$event.Set(); $event.Dispose(); $limit=30000 } ' +
    '  catch [Threading.WaitHandleCannotBeOpenedException] { } ' +
    '}; ' +
    'foreach ($p in $targets) { ' +
    '  if (!$p.WaitForExit([Math]::Max(0,$limit-[int]$clock.ElapsedMilliseconds))) { ' +
    '    try { $p.Kill() } catch { if (!$p.HasExited) { throw } } ' +
    '  } ' +
    '}; ' +
    'foreach ($p in $targets) { if (!$p.WaitForExit(2000)) { exit 43 } }; ' +
    'if (Get-InstalledBridge) { exit 43 }; exit 0';
  Code := -1;
  Result := Exec(ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe'),
    '-NoProfile -NonInteractive -Command "' + Command + '"',
    Dir, SW_HIDE, ewWaitUntilTerminated, Code) and (Code = 0);
  if not Result then
    Log(Format('Could not stop the bridge in %s (PowerShell status %d).', [Dir, Code]));
end;

function ReadyForMaintenance: Boolean;
var
  MessageText: String;
begin
  Result := False;
  repeat
    if not ClaudeClosed then Exit;
    if StopInstalledBridge then
    begin
      Result := True;
      Exit;
    end;
    MessageText := 'Could not stop workers-bridge.exe in ' + ExpandConstant('{app}\bridge') +
      '. Finish any remaining worker jobs and choose Retry, or Cancel to keep the installation.';
    Log(MessageText);
    if MaintenanceSilent then Exit;
  until MsgBox(MessageText, mbError, MB_RETRYCANCEL) <> IDRETRY;
end;

procedure UnregisterOutput(const S: String; const Error, FirstLine: Boolean);
begin
  Log(S);
  if (S <> '') and (Copy(S, 1, 4) <> 'ok  ') and (Copy(S, 1, 4) <> 'skip') then
    UnregisterDetail := UnregisterDetail + S + #13#10;
end;

function UnregisterBridge: Boolean;
var
  Exe, Detail: String;
  Code: Integer;
begin
  Result := False;
  Exe := ExpandConstant('{app}\bridge\workers-bridge.exe');
  repeat
    if not ReadyForMaintenance then Exit;
    { Claude could have reopened during the shutdown wait. }
    if not ClaudeClosed then Exit;
    UnregisterDetail := '';
    Code := -1;
    try
      if not ExecAndLogOutput(Exe, 'uninstall --removing-exe', ExtractFileDir(Exe), SW_HIDE,
        ewWaitUntilTerminated, Code, @UnregisterOutput) then
        UnregisterDetail := Exe + #13#10 + SysErrorMessage(Code)
      else if Code = 0 then
      begin
        Result := True;
        Exit;
      end;
    except
      UnregisterDetail := Exe + #13#10 + GetExceptionMessage;
    end;
    Detail := Format('Could not unregister the workers bridge (exit %d).', [Code]) + #13#10 +
      Trim(UnregisterDetail) + #13#10#13#10 +
      'Correct the problem and choose Retry, or Cancel to keep the installation.';
    Log(Detail);
    if UninstallSilent then Exit;
  until MsgBox(Detail, mbError, MB_RETRYCANCEL) <> IDRETRY;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then
    if not UnregisterBridge then
    begin
      Log('Stopping uninstall before removing application files.');
      Abort;
    end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := '';
  if not ReadyForMaintenance then
  begin
    Result := 'Stopping silent setup or cancelled upgrade before changing files. Close Claude and any remaining worker jobs and retry.';
    Log(Result);
  end;
end;

procedure RetireLegacyFiles;
var
  Dir: String;
begin
  Dir := ExpandConstant('{app}\bridge\');
  { Only files packaged by 0.5.1, after verified registration. }
  DeleteFile(Dir + 'bridge-auth.mjs');
  DeleteFile(Dir + 'install.mjs');
  DeleteFile(Dir + 'job-service.mjs');
  DeleteFile(Dir + 'migrate.mjs');
  DeleteFile(Dir + 'process-identity.mjs');
  DeleteFile(Dir + 'quota.mjs');
  DeleteFile(Dir + 'server.mjs');
  DeleteFile(Dir + 'supervisor.mjs');
  DeleteFile(Dir + 'worker-config-edit.mjs');
  DeleteFile(Dir + 'worker-config.mjs');
  DeleteFile(Dir + 'workers.mjs');
  DeleteFile(Dir + 'setup.sh');
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  I, ExitCode: Integer;
  Flags, Detail: String;
begin
  if CurStep <> ssPostInstall then
    Exit;
  if not ClaudeClosed then
  begin
    SetupFailureCode := 42;
    Exit;
  end;
  Flags := '-Bundled -SelectPrerequisites -RegisterOnly';
  for I := 0 to LastPrerequisite do
    if PrerequisiteChoice[I].Checked then
      Flags := Flags + ' ' + PrerequisiteFlag[I];

  SetupProgress.SetText('Checking prerequisites...', '');
  SetupProgress.SetProgress(0, LastPrerequisite + 2);
  if not WizardSilent then
    SetupProgress.Show;
  try
    Detail := '';
    ExitCode := 0;
    try
      if not ExecAndLogOutput(
        ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe'),
        PowerShellParameters(ExpandConstant('{app}\bridge\setup.ps1')) + Flags,
        ExpandConstant('{app}'), SW_SHOWNORMAL, ewWaitUntilTerminated, ExitCode, @SetupOutput) then
        Detail := 'PowerShell could not start. Windows reported ' + SysErrorMessage(ExitCode) + '.'
      else if ResultsReceived < LastPrerequisite + 2 then
        Detail := Format('Setup stopped before reporting every result (PowerShell exit code %d).', [ExitCode]);
    except
      Detail := GetExceptionMessage;
    end;
    if ExitCode <> 0 then
      SetupFailureCode := ExitCode
    else if (Detail <> '') or (ProgressLogIssue <> '') then
      SetupFailureCode := 1;
    if SetupFailureCode = 0 then RetireLegacyFiles;
    if WizardSilent then
    begin
      if SetupFailureCode <> 0 then
        Log('Stopping silent setup after a failed prerequisite or registration.');
      Exit;
    end;
    if ProgressLogIssue <> '' then
      Detail := Detail + ' ' + ProgressLogIssue;
    if Detail <> '' then
      SummaryText := SummaryText + #13#10 + Trim(Detail) + #13#10 +
        'Open the Bridge page to check each tool and retry.';
    SetupSummary.RichEditViewer.Lines.Text := SummaryText;
    if FailedLinks <> '' then
    begin
      SetupSummary.RichEditViewer.Height := SetupLinks.Top - SetupSummary.RichEditViewer.Top - ScaleY(5);
      SetupLinks.Caption := 'Official downloads:' + FailedLinks;
      SetupLinks.Visible := True;
    end;
  finally
    if not WizardSilent then
      SetupProgress.Hide;
  end;
end;

function GetCustomSetupExitCode: Integer;
begin
  { CurStepChanged(ssPostInstall) cannot terminate Setup with Abort. Preserve
    its non-zero status through Inno's normal cleanup and process exit. }
  Result := SetupFailureCode;
end;
