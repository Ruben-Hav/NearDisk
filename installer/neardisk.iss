; Built by installer/build.ps1.
#define Version GetVersionNumbersString("..\target\release\neardisk.exe")

[Setup]
AppId={{6B0B5C52-7C0C-4C0B-9C57-2D1E7E7A4C11}
AppName=NearDisk
AppVersion={#Copy(Version, 1, RPos(".", Version) - 1)}
AppPublisher=NearDisk
AppPublisherURL=https://github.com/Ruben-Hav/NearDisk
AppMutex=Local\NearDisk-Settings
ArchitecturesAllowed=x64os
ArchitecturesInstallIn64BitMode=x64os
MinVersion=10.0.17763
PrivilegesRequired=admin
DefaultDirName={commonpf64}\NearDisk
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableReadyPage=yes
OutputDir=..\dist
OutputBaseFilename=NearDisk-Setup
SetupIconFile=..\assets\neardisk.ico
UninstallDisplayIcon={app}\neardisk-settings.exe
WizardStyle=modern dynamic
SolidCompression=yes
UsedUserAreasWarning=no

[Files]
Source: "..\target\release\neardisk.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\target\release\neardisk-settings.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"
Source: "..\dist\THIRD-PARTY.txt"; DestDir: "{app}"
Source: "task.xml"; DestDir: "{tmp}"; Flags: deleteafterinstall
Source: "..\dist\winfsp.msi"; Flags: dontcopy

[Icons]
Name: "{commonprograms}\NearDisk"; Filename: "{app}\neardisk-settings.exe"

[Run]
Filename: "{sys}\schtasks.exe"; Parameters: "/create /tn NearDisk /xml ""{tmp}\task.xml"" /f"; Flags: runhidden
Filename: "{sys}\schtasks.exe"; Parameters: "/run /tn NearDisk"; Flags: runhidden
Filename: "{app}\neardisk-settings.exe"; Description: "Connect your NAS"; Flags: postinstall nowait skipifsilent runasoriginaluser

[UninstallRun]
Filename: "{app}\neardisk.exe"; Parameters: "stop"; RunOnceId: "Stop"
Filename: "{sys}\schtasks.exe"; Parameters: "/delete /tn NearDisk /f"; Flags: runhidden; RunOnceId: "Task"

[UninstallDelete]
Type: filesandordirs; Name: "{localappdata}\NearDisk"

[Code]
function HasWinFsp: Boolean;
var
  Folder: String;
  High, Low: Cardinal;
begin
  Result := RegQueryStringValue(HKLM32, 'SOFTWARE\WinFsp', 'InstallDir', Folder)
    and GetVersionNumbers(AddBackslash(Folder) + 'bin\winfsp-x64.dll', High, Low)
    and (High >= $20001); { 2.1 }
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Code: Integer;
begin
  { Stop a running copy first, so that its files can be replaced. }
  if FileExists(ExpandConstant('{app}\neardisk.exe')) then
    Exec(ExpandConstant('{app}\neardisk.exe'), 'stop', '', SW_HIDE, ewWaitUntilTerminated, Code);
  if HasWinFsp then
    exit;
  ExtractTemporaryFile('winfsp.msi');
  if not Exec(ExpandConstant('{sys}\msiexec.exe'), '/i "' + ExpandConstant('{tmp}\winfsp.msi') + '" /qn /norestart',
    '', SW_HIDE, ewWaitUntilTerminated, Code) then
    Code := -1;
  NeedsRestart := (Code = 3010) or (Code = 1641);
  if (Code <> 0) and not NeedsRestart then
    Result := 'WinFsp, which NearDisk needs, could not be installed (error ' + IntToStr(Code) + ').';
end;
