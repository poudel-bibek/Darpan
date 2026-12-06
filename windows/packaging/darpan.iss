; Darpan for Windows — Inno Setup 6 per-user installer (no UAC prompt).
; Installs to %LOCALAPPDATA%\Programs\Darpan and supports silent in-place updates:
;   Darpan-Setup.exe /VERYSILENT /CLOSEAPPLICATIONS /RESTARTAPPLICATIONS
;
; Build via windows/build.ps1 or directly:
;   iscc /DMyAppVersion=1.5.0 /DMyArch=x64 /DStageDir=..\dist\Darpan-x64 /DOutDir=..\dist windows\packaging\darpan.iss

#ifndef MyAppVersion
  #define MyAppVersion "1.5.0"
#endif
#ifndef MyArch
  #define MyArch "x64"
#endif
#ifndef StageDir
  #define StageDir "..\..\dist\Darpan-" + MyArch
#endif
#ifndef OutDir
  #define OutDir "..\..\dist"
#endif
#ifndef OutBaseName
  #if MyArch == "arm64"
    #define OutBaseName "Darpan-Setup-arm64"
  #else
    #define OutBaseName "Darpan-Setup"
  #endif
#endif

[Setup]
AppId={{8C9E5A14-4F7D-4D62-9D1C-5E4A9F2D7B61}
AppName=Darpan
AppVersion={#MyAppVersion}
AppVerName=Darpan {#MyAppVersion}
AppPublisher=Darpan
AppPublisherURL=https://github.com/poudel-bibek/Darpan
AppSupportURL=https://github.com/poudel-bibek/Darpan/issues
AppUpdatesURL=https://github.com/poudel-bibek/Darpan/releases
; Per-user install under %LOCALAPPDATA%\Programs\Darpan — zero UAC prompt
PrivilegesRequired=lowest
DefaultDirName={autopf}\Darpan
UsePreviousAppDir=yes
DisableProgramGroupPage=yes
DisableWelcomePage=no
WizardStyle=modern
SetupIconFile=Darpan.ico
UninstallDisplayIcon={app}\Darpan.exe
UninstallDisplayName=Darpan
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
CloseApplicationsFilter=Darpan.exe,darpan-net.exe
RestartApplications=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#StageDir}\Darpan.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\darpan-net.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\WebView2Loader.dll"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#StageDir}\LICENSE*"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist

[Icons]
Name: "{autoprograms}\Darpan"; Filename: "{app}\Darpan.exe"
Name: "{autodesktop}\Darpan"; Filename: "{app}\Darpan.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\Darpan.exe"; Description: "{cm:LaunchProgram,Darpan}"; Flags: nowait postinstall skipifsilent

[Code]
const
  WebView2ClientGuid = '{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}';
  WebView2DownloadUrl = 'https://go.microsoft.com/fwlink/p/?LinkId=2124703';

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

function InitializeSetup(): Boolean;
var
  ErrCode: Integer;
begin
  Result := True;
  if (not WizardSilent()) and (not IsWebView2Installed()) then
  begin
    if MsgBox(
      'Darpan uses Microsoft Edge WebView2 Runtime for its Connect and Files dialogs, ' +
      'which was not found on this PC.' + #13#10 + #13#10 +
      'Would you like to open the Microsoft WebView2 Runtime download page now? ' +
      '(Installation will continue either way.)',
      mbInformation, MB_YESNO) = IDYES then
    begin
      ShellExec('open', WebView2DownloadUrl, '', '', SW_SHOWNORMAL, ewNoWait, ErrCode);
    end;
  end;
end;
