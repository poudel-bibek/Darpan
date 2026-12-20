; Darpan for Windows — Inno Setup 6 per-user installer (optional Windows Service elevates once).
; Parameterized for both release editions sharing a single AppId so Host-Only upgrades
; seamlessly in-place to the Full App while preserving Tailscale sign-in, password, and autostart:
;
;   Full App  (/DMyEdition=full): Darpan-Windows-Full-{x64,arm64}.exe
;   Host Only (/DMyEdition=host): Darpan-Windows-Host-{x64,arm64}.exe
;
; Installs to %LOCALAPPDATA%\Programs\Darpan and supports silent in-place updates:
;   Darpan-Windows-Full-x64.exe /VERYSILENT /CLOSEAPPLICATIONS /RESTARTAPPLICATIONS
;   Darpan-Windows-Host-x64.exe /VERYSILENT /CLOSEAPPLICATIONS /RESTARTAPPLICATIONS
;
; Build via windows/build.ps1 or directly:
;   iscc /DMyEdition=full /DMyAppVersion=2.1.0 /DMyArch=x64 /DStageDir=..\..\dist\Darpan-x64 /DOutDir=..\..\dist windows\packaging\darpan.iss
;   iscc /DMyEdition=host /DMyAppVersion=2.1.0 /DMyArch=x64 /DStageDir=..\..\dist\Darpan-Host-x64 /DOutDir=..\..\dist windows\packaging\darpan.iss

#ifndef MyEdition
  #define MyEdition "full"
#endif
#if MyEdition != "full" && MyEdition != "host"
  #error "MyEdition must be 'full' or 'host'"
#endif
#ifndef MyAppVersion
  #define MyAppVersion "2.2.4"
#endif
#ifndef MyArch
  #define MyArch "x64"
#endif
#if MyArch != "x64" && MyArch != "arm64"
  #error "MyArch must be 'x64' or 'arm64'"
#endif
#ifndef StageDir
  #if MyEdition == "host"
    #define StageDir "..\..\dist\Darpan-Host-" + MyArch
  #else
    #define StageDir "..\..\dist\Darpan-" + MyArch
  #endif
#endif
#ifndef OutDir
  #define OutDir "..\..\dist"
#endif
#ifndef OutBaseName
  #if MyEdition == "host"
    #define OutBaseName "Darpan-Windows-Host-" + MyArch
  #else
    #define OutBaseName "Darpan-Windows-Full-" + MyArch
  #endif
#endif

[Setup]
; Shared AppId across Host-Only and Full editions for seamless in-place upgrades
AppId={{8C9E5A14-4F7D-4D62-9D1C-5E4A9F2D7B61}
#if MyEdition == "host"
AppName=Darpan Host
AppVerName=Darpan Host {#MyAppVersion}
UninstallDisplayName=Darpan Host
#else
AppName=Darpan
AppVerName=Darpan {#MyAppVersion}
UninstallDisplayName=Darpan
#endif
AppVersion={#MyAppVersion}
AppPublisher=Darpan
AppPublisherURL=https://github.com/poudel-bibek/Darpan
AppSupportURL=https://github.com/poudel-bibek/Darpan/issues
AppUpdatesURL=https://github.com/poudel-bibek/Darpan/releases
; Per-user install under %LOCALAPPDATA%\Programs\Darpan (optional Windows Service elevates once)
PrivilegesRequired=lowest
DefaultDirName={autopf}\Darpan
UsePreviousAppDir=yes
DisableProgramGroupPage=yes
DisableWelcomePage=no
WizardStyle=modern
SetupIconFile=Darpan.ico
UninstallDisplayIcon={uninstallexe}
OutputDir={#OutDir}
OutputBaseFilename={#OutBaseName}
Compression=lzma2/ultra64
SolidCompression=yes
MinVersion=10.0.19041
#if MyArch == "arm64"
ArchitecturesAllowed=arm64
ArchitecturesInstallIn64BitMode=arm64
#else
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
#endif
; Clean self-update and uninstall while running
CloseApplications=force
CloseApplicationsFilter=Darpan.exe,darpan-host.exe,darpan-net.exe
RestartApplications=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

#if MyEdition == "host"

[Tasks]
Name: "service"; Description: "Enable Admin, UAC & Lock Screen access (recommended — installs Windows Service)"; GroupDescription: "Remote control:"
Name: "autostart"; Description: "Start Darpan Host automatically when I sign in"; GroupDescription: "Startup:"

[Files]
Source: "{#StageDir}\darpan-host.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\darpan-net.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\LICENSE*"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist

[Icons]
Name: "{autoprograms}\Darpan Host"; Filename: "{app}\darpan-host.exe"; Parameters: "--tray"

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "DarpanHost"; ValueData: """{app}\darpan-host.exe"" --tray --background"; Tasks: autostart; Flags: uninsdeletevalue

[Run]
Filename: "{app}\darpan-host.exe"; Parameters: "--tray"; Description: "Open Darpan Host"; Flags: nowait postinstall skipifsilent

#else

[Types]
Name: "full"; Description: "Full App (Connect & Share)"
Name: "viewer"; Description: "Viewer Only (Connect to other computers)"
Name: "host"; Description: "Host Only (Share this PC)"

[Components]
Name: "viewer"; Description: "Darpan Viewer (connect to Linux, Mac, or Windows computers)"; Types: full viewer
Name: "host"; Description: "Darpan Host (share this PC privately over Tailscale)"; Types: full host
Name: "tailnet"; Description: "Built-in Tailscale networking"; Types: full viewer host; Flags: fixed

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Components: viewer; Flags: unchecked
Name: "service"; Description: "Enable Admin, UAC & Lock Screen access (installs Windows Service)"; GroupDescription: "Remote control:"; Components: host; Flags: unchecked
Name: "autostart"; Description: "Start Darpan Host automatically when I sign in"; GroupDescription: "Startup:"; Components: host; Flags: unchecked

[Files]
Source: "{#StageDir}\Darpan.exe"; DestDir: "{app}"; Components: viewer; Flags: ignoreversion
Source: "{#StageDir}\WebView2Loader.dll"; DestDir: "{app}"; Components: viewer; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#StageDir}\darpan-host.exe"; DestDir: "{app}"; Components: host; Flags: ignoreversion
Source: "{#StageDir}\darpan-net.exe"; DestDir: "{app}"; Components: tailnet; Flags: ignoreversion
Source: "{#StageDir}\LICENSE*"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist

[Icons]
Name: "{autoprograms}\Darpan"; Filename: "{app}\Darpan.exe"; Components: viewer
Name: "{autodesktop}\Darpan"; Filename: "{app}\Darpan.exe"; Components: viewer; Tasks: desktopicon
Name: "{autoprograms}\Darpan Host"; Filename: "{app}\darpan-host.exe"; Parameters: "--tray"; Components: host and not viewer

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "DarpanHost"; ValueData: """{app}\darpan-host.exe"" --tray --background"; Components: host; Tasks: autostart; Flags: uninsdeletevalue

[Run]
Filename: "{app}\Darpan.exe"; Description: "{cm:LaunchProgram,Darpan}"; Components: viewer; Flags: nowait postinstall skipifsilent
Filename: "{app}\darpan-host.exe"; Parameters: "--tray"; Description: "Open Darpan Host"; Components: host and not viewer; Flags: nowait postinstall skipifsilent

#endif

[Code]
#if MyEdition != "host"
const
  WebView2ClientGuid = '{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}';
  WebView2DownloadUrl = 'https://go.microsoft.com/fwlink/p/?LinkId=2124703';

var
  WebView2Prompted: Boolean;
  HostOnlyAutostartApplied: Boolean;
#endif

function IsDarpanServiceInstalled(): Boolean;
begin
  Result := RegKeyExists(HKEY_LOCAL_MACHINE, 'SYSTEM\CurrentControlSet\Services\DarpanHost');
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  HostExe: string;
  Params: string;
  Verb: string;
  ErrCode: Integer;
  ShouldInstallService: Boolean;
begin
  if CurStep = ssPostInstall then
  begin
    HostExe := ExpandConstant('{app}\darpan-host.exe');
    if FileExists(HostExe)
#if MyEdition != "host"
       and WizardIsComponentSelected('host')
#endif
    then
    begin
      if WizardSilent() then
        ShouldInstallService := IsDarpanServiceInstalled()
          and (IsAdmin() or (ExpandConstant('{param:UPDATESERVICE|0}') = '1'))
      else
        ShouldInstallService := IsDarpanServiceInstalled()
          or WizardIsTaskSelected('service');
      if ShouldInstallService then
      begin
        Params := ExpandConstant('--install-service --migrate-from "{localappdata}\Darpan"');
        if IsAdmin() then
          Verb := ''
        else
          Verb := 'runas';
        // Elevate once to install/upgrade the LocalSystem Windows Service (Admin/UAC/Lock Screen).
        // If the user cancels UAC, fall back cleanly to per-user tray mode with no error dialog.
        ShellExec(Verb, HostExe, Params, '', SW_HIDE, ewWaitUntilTerminated, ErrCode);
      end;
    end;
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  SvcExe: string;
  Verb: string;
  ErrCode: Integer;
begin
  if (CurUninstallStep = usUninstall) and IsDarpanServiceInstalled() then
  begin
    if (not UninstallSilent()) or IsAdmin() then
    begin
      SvcExe := ExpandConstant('{commonpf}\Darpan\service\darpan-host.exe');
      if not FileExists(SvcExe) then
        SvcExe := ExpandConstant('{app}\darpan-host.exe');
      if FileExists(SvcExe) then
      begin
        if IsAdmin() then
          Verb := ''
        else
          Verb := 'runas';
        ShellExec(Verb, SvcExe, '--uninstall-service', '', SW_HIDE, ewWaitUntilTerminated, ErrCode);
      end;
    end;
  end;
end;

#if MyEdition != "host"
function HasWebView2At(RootKey: Integer; const SubKey: string): Boolean;
var
  Ver: string;
begin
  Result := RegQueryStringValue(RootKey, SubKey, 'pv', Ver)
    and (Ver <> '') and (Ver <> '0.0.0.0');
end;

function IsWebView2Installed(): Boolean;
begin
  Result :=
    HasWebView2At(HKEY_LOCAL_MACHINE, 'SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\' + WebView2ClientGuid) or
    HasWebView2At(HKEY_LOCAL_MACHINE, 'SOFTWARE\Microsoft\EdgeUpdate\Clients\' + WebView2ClientGuid) or
    HasWebView2At(HKEY_CURRENT_USER,  'Software\Microsoft\EdgeUpdate\Clients\' + WebView2ClientGuid);
end;

function NextButtonClick(CurPageID: Integer): Boolean;
var
  ErrCode: Integer;
begin
  Result := True;
  if (CurPageID = wpSelectComponents) and (not WizardSilent()) and (not WebView2Prompted)
     and WizardIsComponentSelected('viewer') and (not IsWebView2Installed()) then
  begin
    WebView2Prompted := True;
    if MsgBox(
      'Darpan Viewer uses Microsoft Edge WebView2 Runtime for its Connect and Files dialogs, ' +
      'which was not found on this PC.' + #13#10 + #13#10 +
      'Would you like to open the Microsoft WebView2 Runtime download page now? ' +
      '(Installation will continue either way.)',
      mbInformation, MB_YESNO) = IDYES then
    begin
      ShellExec('open', WebView2DownloadUrl, '', '', SW_SHOWNORMAL, ewNoWait, ErrCode);
    end;
  end;
end;

procedure CurPageChanged(CurPageID: Integer);
var
  I: Integer;
begin
  if (CurPageID = wpSelectTasks) and (not HostOnlyAutostartApplied)
     and WizardIsComponentSelected('host') and (not WizardIsComponentSelected('viewer')) then
  begin
    for I := 0 to WizardForm.TasksList.Items.Count - 1 do
    begin
      if (Pos('Start Darpan Host', WizardForm.TasksList.ItemCaption[I]) > 0)
         or (Pos('Enable Admin, UAC', WizardForm.TasksList.ItemCaption[I]) > 0) then
      begin
        WizardForm.TasksList.Checked[I] := True;
        HostOnlyAutostartApplied := True;
      end;
    end;
  end;
end;
#endif
