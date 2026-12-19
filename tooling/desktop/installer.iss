; Inno Setup 6 script for DSH Go Windows Desktop one-click installer.
; Built by tooling/build-desktop.ps1 with:
;   ISCC.exe /DAppVersion=... /DStageDir=... /DArtDir=... /DOutputDir=... /DOutputBaseFilename=... installer.iss

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef StageDir
  #error "StageDir must be defined"
#endif
#ifndef ArtDir
  #error "ArtDir must be defined"
#endif
#ifndef OutputDir
  #define OutputDir "..\..\dist"
#endif
#ifndef OutputBaseFilename
  #define OutputBaseFilename "dsh-go-windows-x64-" + AppVersion + "-setup"
#endif

[Setup]
; Fixed GUID so upgrades cleanly replace previous installations in place.
AppId={{B4E73E3A-7F1B-4D4B-9C1E-6D49A7C9D3A1}
AppName=DSH Go
AppVersion={#AppVersion}
AppVerName=DSH Go {#AppVersion}
AppPublisher=DSH Go
AppPublisherURL=https://github.com/ccch1mneyyy/dsh-Go
AppSupportURL=https://github.com/ccch1mneyyy/dsh-Go/issues
AppUpdatesURL=https://github.com/ccch1mneyyy/dsh-Go/releases
DefaultDirName={localappdata}\Programs\DSH Go
DefaultGroupName=DSH Go
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern dynamic
WizardImageFile={#ArtDir}\wizard-banner.bmp,{#ArtDir}\wizard-banner-200.bmp
WizardSmallImageFile={#ArtDir}\wizard-small.bmp,{#ArtDir}\wizard-small-200.bmp
SetupIconFile=..\..\app\windows\runner\resources\app_icon.ico
UninstallDisplayIcon={app}\dsh_go.exe
UninstallDisplayName=DSH Go
OutputDir={#OutputDir}
OutputBaseFilename={#OutputBaseFilename}
CloseApplications=yes
RestartApplications=no
CloseApplicationsFilter=dsh_go.exe,dsh_go_tray.exe
ShowLanguageDialog=auto
UsePreviousLanguage=yes
UsePreviousAppDir=yes
UsePreviousTasks=yes
MinVersion=10.0.17763

[Languages]
Name: "zh"; MessagesFile: "compiler:Default.isl,ChineseSimplified.isl"
Name: "en"; MessagesFile: "compiler:Default.isl"
Name: "ja"; MessagesFile: "compiler:Languages\Japanese.isl"
Name: "ko"; MessagesFile: "compiler:Languages\Korean.isl"
Name: "ru"; MessagesFile: "compiler:Languages\Russian.isl"
Name: "es"; MessagesFile: "compiler:Languages\Spanish.isl"

[CustomMessages]
zh.TaskDesktopIcon=创建桌面快捷方式
zh.TaskAutoStart=开机自动启动并最小化到托盘
zh.LaunchApp=立即启动 DSH Go
en.TaskDesktopIcon=Create a desktop shortcut
en.TaskAutoStart=Start automatically minimized to system tray
en.LaunchApp=Launch DSH Go now
ja.TaskDesktopIcon=デスクトップにショートカットを作成
ja.TaskAutoStart=Windows 起動時にトレイへ最小化して自動起動
ja.LaunchApp=今すぐ DSH Go を起動
ko.TaskDesktopIcon=바탕 화면에 바로 가기 만들기
ko.TaskAutoStart=Windows 시작 시 트레이로 최소화하여 자동 실행
ko.LaunchApp=지금 DSH Go 실행
ru.TaskDesktopIcon=Создать ярлык на рабочем столе
ru.TaskAutoStart=Запускать автоматически свёрнутым в трей
ru.LaunchApp=Запустить DSH Go сейчас
es.TaskDesktopIcon=Crear un acceso directo en el escritorio
es.TaskAutoStart=Iniciar automáticamente minimizado en la bandeja
es.LaunchApp=Iniciar DSH Go ahora

[Tasks]
Name: "desktopicon"; Description: "{cm:TaskDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"
Name: "autostart"; Description: "{cm:TaskAutoStart}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#StageDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{autoprograms}\DSH Go"; Filename: "{app}\dsh_go.exe"
Name: "{autodesktop}\DSH Go"; Filename: "{app}\dsh_go.exe"; Tasks: desktopicon

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "DSHGo"; ValueData: """{app}\dsh_go.exe"" --minimized"; Tasks: autostart; Check: CanSetRunner

[Run]
Filename: "{app}\dsh_go.exe"; Description: "{cm:LaunchApp}"; Flags: nowait postinstall skipifsilent
Filename: "{app}\dsh_go.exe"; Flags: nowait skipifnotsilent; Check: WantsSilentRelaunch

[Code]
const
  SYNCHRONIZE = $00100000;
  RunKey = 'Software\Microsoft\Windows\CurrentVersion\Run';
  RunnerName = 'DSHGo';
  StringFlags = $10000006; // RRF_NOEXPAND | RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ
var
  SavedRunner: String;
  SavedRunnerType: DWORD;
  RestoreRunner: Boolean;

function RegGetValueType(Key: THandle; Subkey, Name: String; Flags: DWORD;
  var ValueType: DWORD; Data, Size: THandle): Longint;
  external 'RegGetValueW@advapi32.dll stdcall';
function OpenProcess(dwDesiredAccess: DWORD; bInheritHandle: BOOL; dwProcessId: DWORD): THandle;
  external 'OpenProcess@kernel32.dll stdcall';
function WaitForSingleObject(hHandle: THandle; dwMilliseconds: DWORD): DWORD;
  external 'WaitForSingleObject@kernel32.dll stdcall';
function CloseHandle(hObject: THandle): BOOL;
  external 'CloseHandle@kernel32.dll stdcall';

function OwnRunner(Value: String): Boolean;
var
  AppExe: String;
begin
  AppExe := ExpandConstant('{app}\dsh_go.exe');
  Value := Trim(Value);
  Result := (CompareText(Value, '"' + AppExe + '" --minimized') = 0) or
            (CompareText(Value, '"' + AppExe + '"') = 0) or
            ((Pos(' ', AppExe) = 0) and ((CompareText(Value, AppExe) = 0) or
              (CompareText(Value, AppExe + ' --minimized') = 0)));
end;

function CanSetRunner: Boolean;
var
  Value: String;
begin
  Result := not RegValueExists(HKCU, RunKey, RunnerName) or
            (RegQueryStringValue(HKCU, RunKey, RunnerName, Value) and OwnRunner(Value));
end;

function WantsSilentRelaunch: Boolean;
begin
  Result := ExpandConstant('{param:relaunch|0}') = '1';
end;

function InitializeSetup: Boolean;
var
  WaitPidStr: String;
  WaitPid: Longint;
  ProcHandle: THandle;
begin
  Result := True;
  WaitPidStr := ExpandConstant('{param:waitpid|0}');
  WaitPid := StrToIntDef(WaitPidStr, 0);
  if WaitPid > 0 then
  begin
    ProcHandle := OpenProcess(SYNCHRONIZE, False, WaitPid);
    if ProcHandle <> 0 then
    begin
      Result := WaitForSingleObject(ProcHandle, 85000) = 0;
      CloseHandle(ProcHandle);
    end;
  end;
end;

function QuotePs(const Value: String): String;
begin
  Result := Value;
  StringChangeEx(Result, '''', '''''', True);
  Result := '''' + Result + '''';
end;

procedure StopBundledHost(const AppDir: String);
var
  PsExe, Script: String;
  ResultCode: Integer;
begin
  PsExe := ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe');
  // Pin the process handle before rechecking its path and CIM creation time.
  // Never kill by PID or allow Restart Manager to restart the background pair.
  // tray_ipc.h: 82s UI + 35s CLI + 8s helper overhead + 5s process exit.
  Script :=
    '$root = [IO.Path]::GetFullPath(' + QuotePs(AppDir) + '); ' +
    '$ErrorActionPreference = ''Stop''; ' +
    '$tray = Join-Path $root ''dsh_go_tray.exe''; $ui = Join-Path $root ''dsh_go.exe''; ' +
    '$node = Join-Path $root ''data\node\node.exe''; ' +
    'function Owned($path) { ' +
    '  $filter = ''Name='''''' + [IO.Path]::GetFileName($path) + ''''''''; ' +
    '  foreach ($row in Get-CimInstance Win32_Process -Filter $filter) { ' +
    '    if ($row.ExecutablePath -ine $path) { continue }; ' +
    '    $p = Get-Process -Id $row.ProcessId -ErrorAction SilentlyContinue; ' +
    '    if (!$p) { continue }; ' +
    '    try { ' +
    '      $null = $p.Handle; ' +
    '      if ($p.Path -ieq $path -and [math]::Abs(($p.StartTime - $row.CreationDate).Ticks) -lt 10) { $p } ' +
    '    } catch [InvalidOperationException] { if (!$p.HasExited) { throw } } ' +
    '  } ' +
    '}; ' +
    'function Graceful($p, $ms) { ' +
    '  if (!$p.WaitForExit($ms)) { $p.Kill(); $null = $p.WaitForExit(5000); throw ''Stop timed out'' }; ' +
    '  if ($p.ExitCode -ne 0) { throw (''Stop exit code '' + $p.ExitCode) } ' +
    '}; ' +
    'function Finish($p, $ms) { ' +
    '  if (!$p.WaitForExit($ms)) { $p.Kill(); if (!$p.WaitForExit(5000)) { throw ''Process still running'' } } ' +
    '}; ' +
    '$trays = @(Owned $tray); ' +
    'if ($trays.Count) { ' +
    '  $helper = Start-Process -FilePath $tray -ArgumentList ''--stop-tray'' -WindowStyle Hidden -PassThru; ' +
    '  Graceful $helper 130000 ' +
    '}; ' +
    'foreach ($p in @(Owned $ui) + @(Owned $tray)) { Finish $p 85000 }; ' +
    '$nodes = @(Owned $node); ' +
    'if ($nodes.Count) { ' +
    '  $base = Join-Path $env:USERPROFILE ''.dsh-go''; ' +
    '  $state = Join-Path $base ''host\state.json''; $live = Join-Path $base ''agents\host.json''; ' +
    '  if ((Test-Path -LiteralPath $state) -and (Test-Path -LiteralPath $live) -and ' +
    '      (Get-Content -LiteralPath $live -Raw -Encoding UTF8 | ConvertFrom-Json).program -ieq $node) { ' +
    '    $hash = (Get-Content -LiteralPath $state -Raw -Encoding UTF8 | ConvertFrom-Json).current.hash; ' +
    '    if ($hash -match ''^[0-9a-f]{16}$'') { ' +
    '      $entry = Join-Path $base (''host\versions\'' + $hash + ''\bin\dsh-go-agents.js''); ' +
    '      $argsLine = [string][char]34 + $entry + [char]34 + '' stop''; ' +
    '      Graceful (Start-Process -FilePath $node -ArgumentList $argsLine -WindowStyle Hidden -PassThru) 40000 ' +
    '    } ' +
    '  }; ' +
    '}; ' +
    'foreach ($path in @($ui, $tray, $node)) { foreach ($p in @(Owned $path)) { Finish $p 5000 } }; ' +
    'foreach ($path in @($ui, $tray, $node)) { if (@(Owned $path).Count) { throw (''Still running: '' + $path) } } ';
  if not Exec(PsExe, '-NoProfile -NonInteractive -Command "' + Script + '"', '', SW_HIDE, ewWaitUntilTerminated, ResultCode)
     or (ResultCode <> 0) then
    RaiseException('Cannot stop DSH Go: ' + IntToStr(ResultCode));
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  StopBundledHost(ExpandConstant('{app}'));
  Result := '';
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  MarkerPath: String;
begin
  if CurStep = ssPostInstall then
  begin
    MarkerPath := ExpandConstant('{app}\.installed');
    SaveStringToFile(MarkerPath, '{#AppVersion}', False);
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  MarkerPath, RunValue: String;
  Restored: Boolean;
begin
  if CurUninstallStep = usUninstall then
  begin
    StopBundledHost(ExpandConstant('{app}'));

    MarkerPath := ExpandConstant('{app}\.installed');
    if FileExists(MarkerPath) then
      DeleteFile(MarkerPath);

    // An upgrade appends to older logs that still contain uninsdeletevalue.
    if RegQueryStringValue(HKCU, RunKey, RunnerName, RunValue) then
    begin
      if OwnRunner(RunValue) then
        RegDeleteValue(HKCU, RunKey, RunnerName)
      else
      begin
        if RegGetValueType(HKCU, RunKey, RunnerName, StringFlags, SavedRunnerType, 0, 0) <> 0 then
          RaiseException('Cannot query ' + RunnerName);
        SavedRunner := RunValue;
        RestoreRunner := True;
      end;
    end;
  end
  else if CurUninstallStep = usPostUninstall then
  begin
    if RestoreRunner and not RegValueExists(HKCU, RunKey, RunnerName) then
    begin
      if SavedRunnerType = 2 then
        Restored := RegWriteExpandStringValue(HKCU, RunKey, RunnerName, SavedRunner)
      else
        Restored := RegWriteStringValue(HKCU, RunKey, RunnerName, SavedRunner);
      if not Restored then RaiseException('Cannot restore ' + RunnerName);
    end;
  end;
end;
