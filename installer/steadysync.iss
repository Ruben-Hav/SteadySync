; Built by installer/build.ps1.
#define Version GetVersionNumbersString("..\rust\target\release\steadysync-background.exe")

[Setup]
AppId={{A0E3B1C6-5B0D-4B55-9E0B-3C6B1F0D7E52}
AppName=SteadySync
AppVersion={#Copy(Version, 1, RPos(".", Version) - 1)}
AppPublisher=SteadySync
AppPublisherURL=https://github.com/Ruben-Hav/SteadySync
ArchitecturesAllowed=x64os
ArchitecturesInstallIn64BitMode=x64os
MinVersion=10.0.17763
PrivilegesRequired=admin
DefaultDirName={commonpf64}\SteadySync
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableReadyPage=yes
DisableFinishedPage=yes
CloseApplications=no
OutputDir=..\dist
OutputBaseFilename=SteadySync-Setup
SetupIconFile=..\assets\steadysync.ico
UninstallDisplayIcon={app}\SteadySync.exe
WizardStyle=modern dynamic
SolidCompression=yes
UsedUserAreasWarning=no

[Files]
Source: "..\rust\target\release\steadysync-background.exe"; DestDir: "{app}"; DestName: "SteadySync.exe"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"
Source: "..\dist\THIRD-PARTY.txt"; DestDir: "{app}"
Source: "task.ps1"; Flags: dontcopy

[Icons]
Name: "{commonprograms}\SteadySync settings"; Filename: "{app}\SteadySync.exe"; Parameters: "--settings"

[Run]
; Waits until the settings are closed. The backup starts after that.
Filename: "{app}\SteadySync.exe"; Parameters: "--settings"; StatusMsg: "Choose what to back up in the settings..."; Check: not HasSettings; Flags: skipifsilent

[Code]
var
  Stopped: Boolean;

function Run(const Name, Params: String): Integer;
begin
  if not Exec(ExpandConstant(Name), ExpandConstant(Params), '', SW_HIDE, ewWaitUntilTerminated, Result) then
    Result := -1;
end;

function HasSettings: Boolean;
begin
  Result := FileExists(ExpandConstant('{userappdata}\SteadySync\config.toml'));
end;

{ Safe at any moment: what was being copied is picked up again at the next start. }
procedure StopProgram;
var
  Tries: Integer;
begin
  Run('{sys}\schtasks.exe', '/end /tn SteadySync');
  { 128 means that none is running anymore. }
  for Tries := 1 to 50 do
  begin
    if Run('{sys}\taskkill.exe', '/f /im SteadySync.exe') = 128 then
      break;
    Sleep(100);
  end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Stopped := True;
  StopProgram;
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep <> ssPostInstall then
    exit;
  ExtractTemporaryFile('task.ps1');
  if Run('{sys}\WindowsPowerShell\v1.0\powershell.exe',
    '-NoProfile -ExecutionPolicy Bypass -File "{tmp}\task.ps1" "{app}\SteadySync.exe"') <> 0 then
    SuppressibleMsgBox('SteadySync is installed, but Windows did not let it start when you sign in.', mbError, MB_OK, IDOK);
end;

{ Also when installing failed, so that a backup that was running goes on. }
procedure DeinitializeSetup;
begin
  if Stopped and HasSettings then
    Run('{sys}\schtasks.exe', '/run /tn SteadySync');
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep <> usUninstall then
    exit;
  StopProgram;
  Run('{sys}\schtasks.exe', '/delete /tn SteadySync /f');
end;
