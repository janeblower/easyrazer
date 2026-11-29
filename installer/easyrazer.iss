; Inno Setup 6. Build: iscc /DArch=x64|arm64 /DSrc=<dir with the exes and LICENSES.txt>
; [/DAppVersion=1.2.3] [/DOut=<dir>] installer\easyrazer.iss

#ifndef Arch
  #define Arch "x64"
#endif
#ifndef Src
  #error Src: the directory with easyrazer.exe, easyrazer-service.exe, easyrazer-tray.exe and LICENSES.txt
#endif
#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef Out
  #define Out "."
#endif
; Windows file version: numeric, so a nightly keeps the placeholder.
#ifndef FileVersion
  #define FileVersion "0.0.0.0"
#endif

#define ServiceName "EasyRazer"

[Setup]
AppId={{2D71F472-E36D-4781-AA36-D6979C688DFF}
AppName=EasyRazer
AppVersion={#AppVersion}
AppPublisher=janeblower
AppPublisherURL=https://github.com/janeblower/easyrazer
AppSupportURL=https://github.com/janeblower/easyrazer/issues
VersionInfoVersion={#FileVersion}
PrivilegesRequired=admin
#if Arch == "arm64"
ArchitecturesAllowed=arm64
ArchitecturesInstallIn64BitMode=arm64
#else
ArchitecturesAllowed=x64os
ArchitecturesInstallIn64BitMode=x64os
#endif
; The service runs from here as SYSTEM, so the path stays closed to the user's writes
; and is not a choice.
DefaultDirName={autopf}\EasyRazer
UsePreviousAppDir=no
DisableDirPage=yes
DisableProgramGroupPage=yes
; Stopping is done in PrepareToInstall: Restart Manager would stop the service on its own terms.
CloseApplications=no
RestartApplications=no
; The mutex of the portable EasyRazer, kept for upgrades from it: Setup asks to close it from
; the tray, which a kill would not do for the keyboard left in driver mode.
AppMutex=EasyRazer.Instance
OutputDir={#Out}
OutputBaseFilename=EasyRazer-setup-{#Arch}
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
UninstallDisplayIcon={app}\easyrazer.exe
UninstallDisplayName=EasyRazer

[Languages]
Name: "en"; MessagesFile: "compiler:Default.isl"
Name: "ru"; MessagesFile: "compiler:Languages\Russian.isl"

[CustomMessages]
en.ServiceFailed=The EasyRazer service could not be set up (%1). Nothing was installed.
en.DriversFailed=The hidshim drivers could not be installed (%1). Nothing was installed.
en.StartFailed=The EasyRazer service did not start (%1). Nothing was installed.
en.WrongDir=EasyRazer installs only into %1.
en.DeleteSettings=Delete the settings and profiles of EasyRazer as well?
ru.ServiceFailed=Не удалось настроить службу EasyRazer (%1). Ничего не установлено.
ru.DriversFailed=Не удалось установить драйверы hidshim (%1). Ничего не установлено.
ru.StartFailed=Служба EasyRazer не запустилась (%1). Ничего не установлено.
ru.WrongDir=EasyRazer устанавливается только в %1.
ru.DeleteSettings=Удалить также настройки и профили EasyRazer?

[Files]
Source: "{#Src}\easyrazer.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Src}\easyrazer-service.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Src}\easyrazer-tray.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Src}\LICENSES.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourcePath}\..\LICENSE"; DestName: "LICENSE.txt"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\EasyRazer"; Filename: "{app}\easyrazer.exe"

[Run]
Filename: "{app}\easyrazer.exe"; Description: "{cm:LaunchProgram,EasyRazer}"; Flags: postinstall nowait runasoriginaluser skipifsilent

[Code]
const
  ServiceName = '{#ServiceName}';

procedure ExitProcess(ExitCode: Cardinal); external 'ExitProcess@kernel32.dll stdcall';

var
  Fresh: Boolean;
  Stopped: Boolean;
  Registered: Boolean;

function Tool(const Exe, Params: String): Integer;
var
  Code: Integer;
begin
  if not Exec(Exe, Params, '', SW_HIDE, ewWaitUntilTerminated, Code) then
    Code := -1;
  Result := Code;
end;

function ServiceTool(const Params: String): Integer;
begin
  Result := Tool(ExpandConstant('{app}\easyrazer-service.exe'), Params);
end;

function ServiceExists: Boolean;
begin
  Result := Tool(ExpandConstant('{sys}\sc.exe'), 'query ' + ServiceName) <> 1060;
end;

function HidshimInstalled: Boolean;
begin
  Result := RegKeyExists(HKLM, 'SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\hidshim');
end;

{ The service's own stop sends the helpers Quit; the windows and a helper that outlived it
  hold the exes, and hold no keyboard once the service is gone. }
procedure StopEverything;
var
  I: Integer;
begin
  if ServiceExists then
  begin
    Stopped := True;
    Tool(ExpandConstant('{sys}\sc.exe'), 'stop ' + ServiceName);
    for I := 1 to 60 do
    begin
      if Tool(ExpandConstant('{cmd}'), '/c ""' + ExpandConstant('{sys}\sc.exe') + '" query ' + ServiceName + ' | find "STOPPED""') = 0 then
        Break;
      Sleep(500);
    end;
  end;
  Tool(ExpandConstant('{sys}\taskkill.exe'), '/F /IM easyrazer-tray.exe');
  Tool(ExpandConstant('{sys}\taskkill.exe'), '/F /IM easyrazer.exe');
end;

{ What an upgrade replaces, kept to put back if the new registration fails. }
procedure CopyExes(const From, To_: String);
var
  I: Integer;
  Names: array of String;
begin
  Names := ['easyrazer.exe', 'easyrazer-service.exe', 'easyrazer-tray.exe'];
  for I := 0 to GetArrayLength(Names) - 1 do
    FileCopy(AddBackslash(From) + Names[I], AddBackslash(To_) + Names[I], False);
end;

{ The service runs from here as SYSTEM: /DIR= must not move it somewhere a user can write. }
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Fixed: String;
begin
  Fixed := ExpandConstant('{autopf}\EasyRazer');
  if CompareText(RemoveBackslash(WizardDirValue), Fixed) <> 0 then
  begin
    Result := FmtMessage(CustomMessage('WrongDir'), [Fixed]);
    Exit;
  end;
  Fresh := not ServiceExists;
  if not Fresh then
  begin
    ForceDirectories(ExpandConstant('{tmp}\old'));
    CopyExes(ExpandConstant('{app}'), ExpandConstant('{tmp}\old'));
  end;
  StopEverything;
  Result := '';
end;

{ Setup swallows an error raised after the files are in place and still ends with success, so a
  failed registration ends the process itself, with an error code. A first install is taken out
  again by its own uninstaller; an upgrade gets its old executables back and its old service started. }
procedure Step(const Params, Message: String);
var
  Code: Integer;
begin
  Code := ServiceTool(Params);
  if Code = 0 then
    Exit;
  SuppressibleMsgBox(FmtMessage(CustomMessage(Message), [Params + ' ' + IntToStr(Code)]), mbError, MB_OK, IDOK);
  if Fresh then
  begin
    ServiceTool('uninstall');
    if not HidshimInstalled then
      ServiceTool('drivers uninstall');
    Tool(ExpandConstant('{uninstallexe}'), '/VERYSILENT /SUPPRESSMSGBOXES /NORESTART');
  end
  else
  begin
    CopyExes(ExpandConstant('{tmp}\old'), ExpandConstant('{app}'));
    Tool(ExpandConstant('{sys}\sc.exe'), 'start ' + ServiceName);
  end;
  ExitProcess(4);
end;

procedure Register;
begin
  Step('install', 'ServiceFailed');
  Step('drivers install', 'DriversFailed');
  Step('start', 'StartFailed');
  Registered := True;
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then
    Register;
end;

procedure DeinitializeSetup;
begin
  if Stopped and not Registered and ServiceExists then
    Tool(ExpandConstant('{sys}\sc.exe'), 'start ' + ServiceName);
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Found: TFindRec;
  Dir: String;
begin
  if CurUninstallStep = usUninstall then
  begin
    ServiceTool('uninstall');
    Tool(ExpandConstant('{sys}\taskkill.exe'), '/F /IM easyrazer-tray.exe');
    Tool(ExpandConstant('{sys}\taskkill.exe'), '/F /IM easyrazer.exe');
    { The hidshim program, if it is installed too, keeps its drivers. }
    if not HidshimInstalled then
      ServiceTool('drivers uninstall');
  end;
  if (CurUninstallStep = usPostUninstall) and not UninstallSilent then
    if SuppressibleMsgBox(CustomMessage('DeleteSettings'), mbConfirmation, MB_YESNO or MB_DEFBUTTON2, IDNO) = IDYES then
    begin
      { Only the service's own directory, and not through a link. The copies it sets aside
        as tampered with (EasyRazer.untrusted-*) stay: they are not ours to delete blindly. }
      Dir := ExpandConstant('{commonappdata}\EasyRazer');
      if FindFirst(Dir, Found) then
      try
        if Found.Attributes and FILE_ATTRIBUTE_REPARSE_POINT = 0 then
          DelTree(Dir, True, True, True);
      finally
        FindClose(Found);
      end;
    end;
end;
