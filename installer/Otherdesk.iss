; Otherdesk's setup: the app (otherdesk-app.exe) and the command line and
; service (otherdesk.exe) in Program Files, and, each a box on the Tasks
; page, the Otherdesk service, the virtual display driver (x64), WinFsp for
; other computers' files in Explorer, starting with Windows and a desktop
; icon. Built by
; scripts\installer.ps1, which passes the version, the architecture (one
; setup each for x64 and ARM64) and the WinFsp installer.
;
; Saved as UTF-8 with a byte-order mark: without one ISCC reads it as ANSI
; and the Portuguese messages arrive garbled.

; WizardStyle=modern dynamic and the scaled wizard images need 6.6.
#if Ver < EncodeVer(6, 6, 0)
  #error Inno Setup 6.6 or later is needed; this is Inno Setup {#DecodeVer(Ver)}.
#endif

; The version has one home: [workspace.package] version in the root
; Cargo.toml, which scripts\installer.ps1 passes as /DMyAppVersion=X.Y.Z.
#ifndef MyAppVersion
  #error MyAppVersion is not defined. Build with scripts\installer.ps1.
#endif

; One setup per architecture, carrying only that build: x64 for Intel and
; AMD processors, arm64 for ARM ones (Snapdragon).
#ifndef MyArch
  #error MyArch is not defined. Build with scripts\installer.ps1, which passes x64 or arm64.
#endif
#if MyArch == "x64"
  #define MyTriple "x86_64-pc-windows-msvc"
#elif MyArch == "arm64"
  #define MyTriple "aarch64-pc-windows-msvc"
#else
  #error MyArch must be x64 or arm64.
#endif

#define MyAppName "Otherdesk"
#define MyAppExe "otherdesk-app.exe"
#define MyCliExe "otherdesk.exe"
#define MyBuild SourcePath + "\..\target\" + MyTriple + "\release"
#define MyArt SourcePath + "\art"
; The service's name (crates\otherdesk-platform\src\win32\service.rs).
#define MyService "Otherdesk"
#define MyAppGuid "{D6F102F8-410D-4585-A327-D218022FA4A8}"

[Setup]
AppId={{#MyAppGuid}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppPublisher=Otherdesk
AppPublisherURL=https://github.com/rodrigo2019/otherdesk
VersionInfoVersion={#MyAppVersion}
; The service runs as SYSTEM, so the program lives where only
; administrators can change it -- and exactly there: the service looks for
; itself in %ProgramFiles%\Otherdesk (installed_exe in service.rs).
PrivilegesRequired=admin
DefaultDirName={autopf}\{#MyAppName}
DisableDirPage=yes
DisableProgramGroupPage=yes
UninstallDisplayName={#MyAppName}
UninstallDisplayIcon={app}\{#MyAppExe}
; Each only on its own kind of processor: the service, screen capture and
; input would otherwise run emulated, or not at all.
#if MyArch == "arm64"
ArchitecturesAllowed=arm64
ArchitecturesInstallIn64BitMode=arm64
#else
ArchitecturesAllowed=x64os
ArchitecturesInstallIn64BitMode=x64os
#endif
MinVersion=10.0.17763
OutputDir={#SourcePath}\..\dist\installer
OutputBaseFilename=Otherdesk-{#MyAppVersion}-{#MyArch}-setup
Compression=lzma2/ultra64
SolidCompression=yes
; An update closes the running app (the tray icon) to replace it; the
; finish page starts it again.
CloseApplications=force
RestartApplications=no
; One setup at a time, whoever started it: the person, the app or, for a
; paired computer, the service.
SetupMutex=OtherdeskSetup,Global\OtherdeskSetup
; The folder with otherdesk.exe goes on PATH: `otherdesk wake NAME` in any
; new terminal.
ChangesEnvironment=yes
; The look: Windows 11's wizard, light or dark with the system, with
; Otherdesk's panel and mark at every display scale (installer\art, drawn
; by generate.py).
WizardStyle=modern dynamic
DisableWelcomePage=no
WizardImageFile={#MyArt}\side-100.bmp,{#MyArt}\side-150.bmp,{#MyArt}\side-200.bmp,{#MyArt}\side-250.bmp
WizardSmallImageFile={#MyArt}\small-100.bmp,{#MyArt}\small-150.bmp,{#MyArt}\small-200.bmp,{#MyArt}\small-250.bmp
WizardImageFileDynamicDark={#MyArt}\side-100.bmp,{#MyArt}\side-150.bmp,{#MyArt}\side-200.bmp,{#MyArt}\side-250.bmp
WizardSmallImageFileDynamicDark={#MyArt}\small-100.bmp,{#MyArt}\small-150.bmp,{#MyArt}\small-200.bmp,{#MyArt}\small-250.bmp
WizardImageAlphaFormat=defined
WizardImageStretch=no
SetupIconFile={#SourcePath}\..\assets\brand\otherdesk.ico

; Setup speaks the Windows display language when it is one of these.
[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"
Name: "brazilianportuguese"; MessagesFile: "compiler:Languages\BrazilianPortuguese.isl"

[Messages]
english.WelcomeLabel1=Welcome to Otherdesk
english.WelcomeLabel2=This installs [name/ver] on your computer.%n%nOtherdesk turns a virtual desktop into another computer: its screen, mouse and keyboard, a shared clipboard and its files in Explorer.
brazilianportuguese.WelcomeLabel1=Bem-vindo ao Otherdesk
brazilianportuguese.WelcomeLabel2=Isto instala o [name/ver] no seu computador.%n%nO Otherdesk transforma uma área de trabalho virtual em outro computador: a tela, o mouse e o teclado dele, uma área de transferência compartilhada e os arquivos dele no Explorer.
english.FinishedHeadingLabel=Otherdesk is ready
brazilianportuguese.FinishedHeadingLabel=O Otherdesk está pronto

[CustomMessages]
english.GroupThisComputer=This computer:
brazilianportuguese.GroupThisComputer=Este computador:
english.TaskService=Let paired computers use it locked, on the sign-in screen and on administrator prompts (Otherdesk service)
brazilianportuguese.TaskService=Deixar computadores pareados usá-lo bloqueado, na tela de entrada e nos avisos de administrador (serviço do Otherdesk)
english.TaskVirtualDisplay=Let it be shown at the exact size of the screen it is watched on (installs a virtual display driver; needs the service)
brazilianportuguese.TaskVirtualDisplay=Deixar mostrá-lo no tamanho exato da tela de quem assiste (instala um driver de tela virtual; precisa do serviço)
english.TaskStartup=Start Otherdesk with Windows
brazilianportuguese.TaskStartup=Iniciar o Otherdesk com o Windows
english.GroupOtherComputers=Other computers:
brazilianportuguese.GroupOtherComputers=Outros computadores:
english.TaskWinFsp=Show their files in Explorer, next to This PC (installs WinFsp)
brazilianportuguese.TaskWinFsp=Mostrar os arquivos deles no Explorer, ao lado de Este Computador (instala o WinFsp)
english.InstallingWinFsp=Installing WinFsp...
brazilianportuguese.InstallingWinFsp=Instalando o WinFsp...
english.InstallingVirtualDisplay=Installing the virtual display driver... The screen may flicker.
brazilianportuguese.InstallingVirtualDisplay=Instalando o driver de tela virtual... A tela pode piscar.
english.VirtualDisplayFailed=The virtual display driver could not be installed (%1). Otherdesk works without it: other computers show this one at its own resolution. To try again, run setup again.
brazilianportuguese.VirtualDisplayFailed=Não foi possível instalar o driver de tela virtual (%1). O Otherdesk funciona sem ele: os outros computadores mostram este na resolução dele. Para tentar de novo, execute o instalador outra vez.
english.StartingService=Starting the Otherdesk service...
brazilianportuguese.StartingService=Iniciando o serviço do Otherdesk...
english.RemovingService=Removing the Otherdesk service...
brazilianportuguese.RemovingService=Removendo o serviço do Otherdesk...
english.WinFspFailed=WinFsp could not be installed (%1). Otherdesk works without it, but other computers' files won't show in Explorer. Install it later from winfsp.dev.
brazilianportuguese.WinFspFailed=Não foi possível instalar o WinFsp (%1). O Otherdesk funciona sem ele, mas os arquivos dos outros computadores não aparecerão no Explorer. Instale-o depois em winfsp.dev.
english.ServiceFailed=The Otherdesk service could not be started (%1). Otherdesk works without it, but not on the lock screen. What happened is in C:\ProgramData\Otherdesk\service.log.
brazilianportuguese.ServiceFailed=Não foi possível iniciar o serviço do Otherdesk (%1). O Otherdesk funciona sem ele, mas não na tela de bloqueio. O que aconteceu está em C:\ProgramData\Otherdesk\service.log.

[Tasks]
Name: "service"; Description: "{cm:TaskService}"; GroupDescription: "{cm:GroupThisComputer}"
#ifdef VirtualDisplayDir
; A driver, so only for who asks: unticked, and an update that asks nothing
; never adds it. Offered only where it isn't installed yet.
Name: "virtualdisplay"; Description: "{cm:TaskVirtualDisplay}"; GroupDescription: "{cm:GroupThisComputer}"; Flags: unchecked; Check: VirtualDisplayMissing
#endif
Name: "startup"; Description: "{cm:TaskStartup}"; GroupDescription: "{cm:GroupThisComputer}"
#ifdef WinFspMsi
; Offered only where WinFsp isn't installed yet.
Name: "winfsp"; Description: "{cm:TaskWinFsp}"; GroupDescription: "{cm:GroupOtherComputers}"; Check: WinFspMissing
#endif
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

; Both are self-contained (the C runtime is built in) and carry the
; version in their resources. ignoreversion: always replaced, so a local
; build with the same version number still goes in.
[Files]
Source: "{#MyBuild}\{#MyAppExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#MyBuild}\{#MyCliExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourcePath}\..\LICENSE-MIT"; DestDir: "{app}\licenses"; DestName: "LICENSE-MIT.txt"; Flags: ignoreversion
Source: "{#SourcePath}\..\LICENSE-APACHE"; DestDir: "{app}\licenses"; DestName: "LICENSE-APACHE.txt"; Flags: ignoreversion
#ifdef WinFspMsi
; WinFsp's own unmodified installer (GPLv3 with the FLOSS exception),
; run once and deleted.
Source: "{#WinFspMsi}"; DestDir: "{tmp}"; DestName: "winfsp.msi"; Flags: deleteafterinstall; Tasks: winfsp
#endif

#ifdef VirtualDisplayDir
; The signed driver, unmodified (MIT). Windows keeps its own copy.
Source: "{#VirtualDisplayDir}\MttVDD.*"; DestDir: "{tmp}\virtual-display"; Flags: deleteafterinstall; Tasks: virtualdisplay
Source: "{#SourcePath}\licenses\VirtualDisplayDriver.txt"; DestDir: "{app}\licenses"; DestName: "LICENSE-VirtualDisplayDriver.txt"; Flags: ignoreversion
#endif

; A folder in Start with the app and its uninstaller (which Settings, Apps
; also lists).
[Icons]
Name: "{autoprograms}\{#MyAppName}\{#MyAppName}"; Filename: "{app}\{#MyAppExe}"
Name: "{autoprograms}\{#MyAppName}\{cm:UninstallProgram,{#MyAppName}}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExe}"; Tasks: desktopicon
; In the tray, no window: it opens from the icon, or when someone asks to pair.
Name: "{autostartup}\{#MyAppName}"; Filename: "{app}\{#MyAppExe}"; Parameters: "--tray"; Tasks: startup

; The first setups put the app's shortcut straight in Start.
[InstallDelete]
Type: files; Name: "{autoprograms}\{#MyAppName}.lnk"

[Run]
; Without these Windows asks, the first time each one listens, whether to
; let it through the firewall -- or silently blocks the computers looking
; for it. The service adds the screen host's own rule (port 47481).
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""Otherdesk"""; Flags: runhidden
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall add rule name=""Otherdesk"" dir=in action=allow program=""{app}\{#MyAppExe}"" enable=yes"; Flags: runhidden
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""Otherdesk (command line)"""; Flags: runhidden
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall add rule name=""Otherdesk (command line)"" dir=in action=allow program=""{app}\{#MyCliExe}"" enable=yes"; Flags: runhidden
; As the person who started setup, not as administrator.
Filename: "{app}\{#MyAppExe}"; Description: "{cm:LaunchProgram,{#MyAppName}}"; Flags: nowait postinstall skipifsilent runasoriginaluser
; "Restart to update" in the app runs this setup with /SILENT /RELAUNCH=1
; (crates\otherdesk-update): the app quit for it, so it comes back.
Filename: "{app}\{#MyAppExe}"; Flags: nowait runasoriginaluser; Check: RelaunchAfterUpdate

[UninstallRun]
Filename: "{sys}\taskkill.exe"; Parameters: "/IM {#MyAppExe} /F"; Flags: runhidden; RunOnceId: "CloseApp"
; Stops and removes the service and its firewall rule, and puts back the
; Ctrl+Alt+Del policy if installing it changed that.
Filename: "{app}\{#MyCliExe}"; Parameters: "service uninstall"; Flags: runhidden waituntilterminated; RunOnceId: "Service"
; Only the one Otherdesk installed.
Filename: "{app}\{#MyCliExe}"; Parameters: "virtual-display uninstall"; Flags: runhidden waituntilterminated; RunOnceId: "VirtualDisplay"
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""Otherdesk"""; Flags: runhidden; RunOnceId: "FirewallApp"
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""Otherdesk (command line)"""; Flags: runhidden; RunOnceId: "FirewallCli"

; The setups the service downloaded to update itself.
[UninstallDelete]
Type: filesandordirs; Name: "{app}\updates"

; Each person's identity and paired computers (%APPDATA%\Otherdesk) stay:
; installing again finds them.

[Code]
const
  EnvironmentKey = 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment';
  ServiceKey = 'SYSTEM\CurrentControlSet\Services\{#MyService}';
  AppKey = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\{#MyAppGuid}_is1';

var
  // How setup found this computer, before changing anything.
  AppWasInstalled, ServiceWasInstalled: Boolean;
  // The Otherdesk folder the service used.
  ServiceHome: String;
  // Setup stopped the service, and hasn't started it again.
  ServiceStopped: Boolean;
  // Setup went all the way.
  Finished: Boolean;

function WinFspMissing(): Boolean;
var
  Dir: String;
begin
  // WinFsp writes its folder in the 32-bit registry view.
  Result := not (RegQueryStringValue(HKLM32, 'SOFTWARE\WinFsp', 'InstallDir', Dir) and DirExists(Dir));
end;

// Where any Virtual Display Driver, Otherdesk's or someone else's, looks up
// its settings (DRIVER_KEY in win32\virtual_display.rs).
function VirtualDisplayMissing(): Boolean;
begin
  Result := not RegValueExists(HKLM64, 'SOFTWARE\MikeTheTech\VirtualDisplayDriver', 'VDDPATH');
end;

function RelaunchAfterUpdate(): Boolean;
begin
  Result := WizardSilent() and (ExpandConstant('{param:RELAUNCH|0}') = '1');
end;

function ServiceInstalled(): Boolean;
begin
  Result := RegKeyExists(HKLM, ServiceKey);
end;

// The folder in the service's command line, which ends in --home "<folder>"
// (try_install in crates\otherdesk-platform\src\win32\service.rs).
function HomeOfService(): String;
var
  Command: String;
  P: Integer;
begin
  Result := '';
  if not RegQueryStringValue(HKLM, ServiceKey, 'ImagePath', Command) then
    exit;
  P := Pos('--home "', Command);
  if P = 0 then
    exit;
  Delete(Command, 1, P + Length('--home "') - 1);
  P := Pos('"', Command);
  if P > 0 then
    Result := Copy(Command, 1, P - 1);
end;

function InitializeSetup(): Boolean;
begin
  AppWasInstalled := RegKeyExists(HKLM, AppKey);
  ServiceWasInstalled := ServiceInstalled();
  ServiceHome := HomeOfService();
  Result := True;
end;

// An update replaces otherdesk.exe, which the service and its screen host
// run: stop them first (net stop waits until it has). The service starts
// again once the new files are in, or when setup gives up
// (DeinitializeSetup).
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Code: Integer;
begin
  if ServiceInstalled() then
  begin
    ServiceStopped := True;
    Exec(ExpandConstant('{sys}\net.exe'), 'stop {#MyService}', '', SW_HIDE, ewWaitUntilTerminated, Code);
  end;
  Result := '';
end;

// Always called as setup ends, however it ends. When it failed or was
// cancelled, what it stopped starts again: the service, or the computer
// couldn't be reached from away; and the app, if it quit for this update.
procedure DeinitializeSetup();
var
  Code: Integer;
  App: String;
begin
  if ServiceStopped then
    Exec(ExpandConstant('{sys}\net.exe'), 'start {#MyService}', '', SW_HIDE, ewWaitUntilTerminated, Code);
  // {app} isn't known yet when setup gives up early.
  App := ExpandConstant('{autopf}\{#MyAppName}\{#MyAppExe}');
  if not Finished and RelaunchAfterUpdate() and FileExists(App) then
  try
    ExecAsOriginalUser(App, '', '', SW_SHOWNORMAL, ewNoWait, Code);
  except
    Log('Otherdesk could not be started again: ' + GetExceptionMessage);
  end;
end;

procedure SetStatus(const Message: String);
begin
  WizardForm.StatusLabel.Caption := CustomMessage(Message);
  WizardForm.FilenameLabel.Caption := '';
end;

// What went wrong, for a message: the program's exit code, or why Windows
// couldn't start it at all.
function Why(Started: Boolean; Code: Integer): String;
begin
  if Started then
    Result := 'code ' + IntToStr(Code)
  else
    Result := SysErrorMessage(Code);
end;

procedure InstallWinFsp();
var
  Code: Integer;
  Started: Boolean;
begin
  SetStatus('InstallingWinFsp');
  Started := Exec(ExpandConstant('{sys}\msiexec.exe'), ExpandConstant('/i "{tmp}\winfsp.msi" /qn /norestart'), '',
    SW_HIDE, ewWaitUntilTerminated, Code);
  // 3010 and 1641: installed, and wants a restart Windows will get to.
  if not Started or ((Code <> 0) and (Code <> 3010) and (Code <> 1641)) then
    SuppressibleMsgBox(FmtMessage(CustomMessage('WinFspFailed'), [Why(Started, Code)]), mbError, MB_OK, IDOK);
end;

// `otherdesk virtual-display install` with the driver unpacked. Windows asks
// the person whether they trust who signed it.
procedure InstallVirtualDisplay();
var
  Code: Integer;
  Started: Boolean;
begin
  SetStatus('InstallingVirtualDisplay');
  Started := Exec(ExpandConstant('{app}\{#MyCliExe}'),
    ExpandConstant('virtual-display install "{tmp}\virtual-display\MttVDD.inf"'), '', SW_HIDE, ewWaitUntilTerminated, Code);
  if not Started or (Code <> 0) then
    SuppressibleMsgBox(FmtMessage(CustomMessage('VirtualDisplayFailed'), [Why(Started, Code)]), mbError, MB_OK, IDOK);
end;

// `otherdesk service install` from Program Files. The service uses one
// person's Otherdesk folder (their identity and paired computers): the one
// given (/HOME, which the service passes when it runs setup itself, as
// SYSTEM); else the one it already uses, since whoever runs setup may have
// needed another account's password to; else, the first time, the folder of
// whoever runs setup.
procedure InstallService();
var
  Code: Integer;
  Started: Boolean;
  Params, Home: String;
begin
  SetStatus('StartingService');
  Params := 'service install';
  Home := ExpandConstant('{param:HOME|}');
  if Home = '' then
    Home := ServiceHome;
  if Home <> '' then
    Params := Params + ' --home "' + Home + '"';
  Started := Exec(ExpandConstant('{app}\{#MyCliExe}'), Params, '', SW_HIDE, ewWaitUntilTerminated, Code);
  if not Started or (Code <> 0) then
    SuppressibleMsgBox(FmtMessage(CustomMessage('ServiceFailed'), [Why(Started, Code)]), mbError, MB_OK, IDOK)
  else
    ServiceStopped := False;
end;

procedure RemoveService();
var
  Code: Integer;
begin
  SetStatus('RemovingService');
  Exec(ExpandConstant('{app}\{#MyCliExe}'), 'service uninstall', '', SW_HIDE, ewWaitUntilTerminated, Code);
  ServiceStopped := False;
end;

// Whether the service is to be there once setup is done. A quiet update
// asks nothing, and the box ticked the last time says nothing about what
// was done from the app since: it leaves the service as it found it. The
// box counts when someone saw it, on a first install, and when the command
// line names the boxes.
function WantService(): Boolean;
begin
  if WizardSilent() and AppWasInstalled and (ExpandConstant('{param:TASKS|}') = '')
    and (ExpandConstant('{param:MERGETASKS|}') = '') then
    Result := ServiceWasInstalled
  else
    Result := WizardIsTaskSelected('service');
end;

function PathHas(const Path, Dir: String): Boolean;
begin
  Result := Pos(';' + Uppercase(Dir) + ';', ';' + Uppercase(Path) + ';') > 0;
end;

procedure AddToPath(const Dir: String);
var
  Path: String;
begin
  if not RegQueryStringValue(HKLM, EnvironmentKey, 'Path', Path) then
    exit;
  if PathHas(Path, Dir) then
    exit;
  if (Path <> '') and (Copy(Path, Length(Path), 1) <> ';') then
    Path := Path + ';';
  RegWriteExpandStringValue(HKLM, EnvironmentKey, 'Path', Path + Dir);
end;

procedure RemoveFromPath(const Dir: String);
var
  Path: String;
  P: Integer;
begin
  if not RegQueryStringValue(HKLM, EnvironmentKey, 'Path', Path) then
    exit;
  Path := ';' + Path + ';';
  P := Pos(';' + Uppercase(Dir) + ';', Uppercase(Path));
  if P = 0 then
    exit;
  Delete(Path, P, Length(Dir) + 1);
  Path := Copy(Path, 2, Length(Path) - 2);
  RegWriteExpandStringValue(HKLM, EnvironmentKey, 'Path', Path);
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then
  begin
    AddToPath(ExpandConstant('{app}'));
#ifdef WinFspMsi
    if WizardIsTaskSelected('winfsp') then
      InstallWinFsp();
#endif
#ifdef VirtualDisplayDir
    // Before the service, whose screen host uses it.
    if WizardIsTaskSelected('virtualdisplay') then
      InstallVirtualDisplay();
#endif
    if WantService() then
      InstallService()
    else if ServiceInstalled() then
      // Unticked on an update: it goes.
      RemoveService();
  end
  else if CurStep = ssDone then
    Finished := True;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then
    RemoveFromPath(ExpandConstant('{app}'));
end;
