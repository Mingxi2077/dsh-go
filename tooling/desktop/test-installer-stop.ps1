# Exercise the exact embedded command with synthetic CIM rows and no live processes.
$ErrorActionPreference = 'Stop'
$iss = Get-Content -LiteralPath (Join-Path $PSScriptRoot 'installer.iss') -Raw -Encoding UTF8
$deadlines = Get-Content -LiteralPath (Join-Path $PSScriptRoot '..\..\app\windows\runner\tray_ipc.h') -Raw -Encoding UTF8
$traySource = Get-Content -LiteralPath (Join-Path $PSScriptRoot '..\..\app\windows\runner\tray_main.cpp') -Raw -Encoding UTF8
function Budget($name) {
  if ($deadlines -notmatch "constexpr DWORD $name = (\d+);") { throw "Missing deadline: $name" }
  [int]$Matches[1]
}
$uiWait = Budget 'kUiQuitMs'
$coldWait = Budget 'kColdStopMs'
$helperWait = $uiWait + $coldWait + (Budget 'kHelperSlackMs')
if (!$deadlines.Contains('kStopTrayMs = kUiQuitMs + kColdStopMs + kHelperSlackMs;') -or
    !$traySource.Contains('GetTickCount64() + kStopTrayMs') -or
    !$traySource.Contains('GetTickCount64() + kUiQuitMs') -or !$traySource.Contains('kColdStopMs')) {
  throw 'Tray shutdown deadlines disconnected from the helper'
}
$body = [regex]::Match($iss, '(?s)Script :=\s*(.*?)\s*;\s*if not Exec\(PsExe,').Groups[1].Value
$root = "C:\Apps\O'Brien DSH"
$trayExe = "$root\dsh_go_tray.exe"
$uiExe = "$root\dsh_go.exe"
$nodeExe = "$root\data\node\node.exe"
function QuotePs($path) {
  $literal = "'" + $path.Replace("'", "''") + "'"
  "'" + $literal.Replace("'", "''") + "'"
}
$body = $body.Replace('QuotePs(AppDir)', (QuotePs $root))
if ($body -notmatch "^'(?:[^']|'')*'(?:\s*\+\s*'(?:[^']|'')*')*$") { throw 'Invalid Pascal string concatenation' }
$command = ([regex]::Matches($body, "'((?:[^']|'')*)'") | ForEach-Object { $_.Groups[1].Value.Replace("''", "'") }) -join ''
if ($command.Contains('"')) { throw 'Unescaped double quote in -Command' }
$errors = $null
[void][Management.Automation.Language.Parser]::ParseInput($command, [ref]$null, [ref]$errors)
if ($errors) { throw $errors[0] }
$now = [datetime]'2026-01-02'
$rows = @{}
$processes = @{}
$stops = [Collections.Generic.List[string]]::new()
$kills = [Collections.Generic.List[int]]::new()
$waits = [Collections.Generic.List[int]]::new()
function Add-Fake($id, $path, $alive) {
  $rows[$id] = [pscustomobject]@{ProcessId=$id; ExecutablePath=$path; CreationDate=$now}
  $p = [pscustomobject]@{Id=$id; Handle=$id; Path=$path; StartTime=$now; HasExited=!$alive; ExitCode=0}
  $p | Add-Member ScriptMethod WaitForExit { if ($args.Count) { $waits.Add($args[0]); $this.HasExited } }
  $p | Add-Member ScriptMethod Kill { $kills.Add($this.Id); $this.HasExited=$true }
  $processes[$id] = $p
}
function Get-CimInstance($class, $Filter) {
  $rows.Values | Where-Object { !$processes[$_.ProcessId].HasExited -and $Filter -eq "Name='$([IO.Path]::GetFileName($_.ExecutablePath))'" }
}
function Get-Process($Id) { $processes[$Id] }
function Start-Process($FilePath, $ArgumentList, $WindowStyle, [switch]$PassThru) {
  $stops.Add("$FilePath $ArgumentList")
  if ($FilePath -eq $trayExe -and !$cumulative) { $processes[11].HasExited=$true; $processes[12].HasExited=$true }
  if ($FilePath -eq $nodeExe) { $processes[13].HasExited=$true }
  if ($spawnDuring -eq $FilePath) {
    Add-Fake 21 $nodeExe $true
    Add-Fake 22 $uiExe $true
    Add-Fake 23 $trayExe $true
    Add-Fake 24 'C:\Other\node.exe' $true
  }
  $processes[99]
}
function Test-Path($LiteralPath) { $true }
function Get-Content($LiteralPath, [switch]$Raw, $Encoding) {
  @{program=$program;current=@{hash='0123456789abcdef'}} | ConvertTo-Json
}
$cumulative = $false
Add-Fake 11 $trayExe $true
Add-Fake 12 $uiExe.ToLowerInvariant() $true
Add-Fake 13 $nodeExe $true
Add-Fake 14 $nodeExe $true
Add-Fake 15 $trayExe $true
$processes[15].Path='C:\Other\dsh_go_tray.exe'
Add-Fake 16 $nodeExe $true
$processes[16].StartTime=$now.AddSeconds(1)
Add-Fake 17 'C:\Other\node.exe' $true
Add-Fake 18 'C:\Other\dsh_go.exe' $true
Add-Fake 19 'C:\Other\dsh_go_tray.exe' $true
Add-Fake 99 'helper' $false
$program=$nodeExe
& ([scriptblock]::Create($command))
$entry="$env:USERPROFILE\.dsh-go\host\versions\0123456789abcdef\bin\dsh-go-agents.js"
if (($stops -join '|') -ne "$trayExe --stop-tray|$nodeExe `"$entry`" stop") { throw "Wrong stop commands: $stops" }
if (($kills -join ',') -ne '14') { throw "Wrong forced exit: $kills" }
$stops.Clear(); $kills.Clear()
$rows.Remove(11); $rows.Remove(12); $program='C:\Other\node.exe'
& ([scriptblock]::Create($command))
if ($stops.Count -or $kills.Count) { throw 'Stopped another install or a reused PID' }
'PASS: embedded stop command, tray/UI/Node, other paths and reused PIDs, forced exit'

if (40000 -notin $waits) { throw "CLI deadline missing: $waits" }
# UI disappears on the last poll, so the cold CLI still needs its full budget.
$installerWait = $helperWait + 5000
if ($helperWait -lt 125000 -or $installerWait -notin $waits) { throw "Shutdown deadlines too short: $waits" }
Add-Fake 11 $trayExe $true
Add-Fake 12 $uiExe $true
Add-Fake 13 $nodeExe $true
Add-Fake 99 'helper' $true
$cumulative = $true
$processes[99] | Add-Member -Force ScriptMethod WaitForExit {
  if ($processes[12].HasExited -or $processes[11].HasExited) { throw 'Premature tray or UI exit' }
  $elapsed = $uiWait - 1
  $processes[12].HasExited = $true
  $elapsed += $coldWait + 250
  if ($elapsed -ge $helperWait -or $args[0] -lt $installerWait) { return $false }
  $processes[13].HasExited = $true
  $processes[11].HasExited = $true
  $this.HasExited = $true
  return $true
}
$stops.Clear(); $kills.Clear()
& ([scriptblock]::Create($command))
if ($kills.Count -or $stops.Count -ne 1 -or !$processes[13].HasExited) { throw 'Cumulative stop failed' }
$cumulative = $false
Add-Fake 99 'helper' $false
"PASS: UI disappears after $uiWait ms then cold CLI $coldWait ms; helper $helperWait ms, installer $installerWait ms"
$program=$nodeExe
foreach ($spawnDuring in @($trayExe, $nodeExe)) {
  $kills.Clear()
  Add-Fake 11 $trayExe $true
  Add-Fake 12 $uiExe $true
  Add-Fake 13 $nodeExe $true
  & ([scriptblock]::Create($command))
  if ((($kills | Sort-Object) -join ',') -ne '21,22,23') { throw "Late children missed: $kills" }
}
$spawnDuring=$null
'PASS: late tray/UI/Node after helper and after CLI, foreign child preserved'
foreach ($exe in @($trayExe, $nodeExe)) {
  foreach ($hang in @($true,$false)) {
    Add-Fake 99 'helper' $hang
    $processes[99].ExitCode=9
    Add-Fake 11 $trayExe ($exe -eq $trayExe)
    Add-Fake 13 $nodeExe $true
    $failed=$false
    try { & ([scriptblock]::Create($command)) } catch { $failed=$_.Exception.Message -match 'timed out|exit code 9' }
    if (!$failed) { throw "Ignored failed stop: $exe hang=$hang" }
  }
}
'PASS: helper and CLI timeout and nonzero exit abort replacement'

function Assert-Pascal([string]$source, [string]$fragment) {
  $expected = ($fragment -replace '\s+', ' ').Trim()
  if (-not ($source -replace '\s+', ' ').Contains($expected)) { throw "Missing Pascal: $expected" }
}
Assert-Pascal $iss 'var SavedRunner: String; SavedRunnerType: DWORD; RestoreRunner: Boolean;'
Assert-Pascal $iss @'
function OwnRunner(Value: String): Boolean;
var AppExe: String;
begin
  AppExe := ExpandConstant('{app}\dsh_go.exe');
  Value := Trim(Value);
  Result := (CompareText(Value, '"' + AppExe + '" --minimized') = 0) or
            (CompareText(Value, '"' + AppExe + '"') = 0) or
            ((Pos(' ', AppExe) = 0) and ((CompareText(Value, AppExe) = 0) or
              (CompareText(Value, AppExe + ' --minimized') = 0)));
end;
'@
$event = $iss.Substring($iss.IndexOf('procedure CurUninstallStepChanged('))
if ($iss -match '(?im)^Root:.*ValueName: "DSHGo".*uninsdeletevalue') { throw 'New unconditional Run deletion' }
Assert-Pascal $event 'if CurUninstallStep = usUninstall then begin StopBundledHost(ExpandConstant(''{app}''));'
Assert-Pascal $event @"
    if RegQueryStringValue(HKCU, RunKey, RunnerName, RunValue) then begin
      if OwnRunner(RunValue) then RegDeleteValue(HKCU, RunKey, RunnerName)
      else begin
        if RegGetValueType(HKCU, RunKey, RunnerName, StringFlags, SavedRunnerType, 0, 0) <> 0 then
          RaiseException('Cannot query ' + RunnerName);
        SavedRunner := RunValue; RestoreRunner := True;
      end;
    end;
  end else if CurUninstallStep = usPostUninstall then begin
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
"@
Assert-Pascal $iss 'StringFlags = $10000006;'
Assert-Pascal $iss "external 'RegGetValueW@advapi32.dll stdcall';"
$expand = '  "%LOCALAPPDATA%\Other\dsh_go.exe" --minimized  '
$appExe = 'C:\Apps\DSH\dsh_go.exe'
$own = '"' + $appExe + '" --minimized'
$ownCommands = @($own, ('"' + $appExe + '"'), $appExe, ($appExe + ' --minimized'))
$other = '  "D:\Other App\dsh_go.exe" --minimized  '
$replacement = '"E:\Node\dsh_go.exe"'
foreach ($case in @(
  @{ Before = $expand; Type = 2; Legacy = $true; Expected = $expand; ExpectedType = 2 },
  @{ Before = $expand; Type = 2; Legacy = $true; During = $replacement; Expected = $replacement; ExpectedType = 1 },
  @{ Before = $expand; Type = 1; Legacy = $true; Expected = $expand; ExpectedType = 1 },
  @{ Before = $other; Legacy = $true; Expected = $other },
  @{ Before = $other; Legacy = $false; Expected = $other },
  @{ Before = $other; Legacy = $true; During = $replacement; Expected = $replacement },
  @{ Before = $own; Legacy = $true; Expected = $null },
  @{ Before = $own; Legacy = $false; Expected = $null },
  @{ Before = $appExe.ToUpperInvariant(); Legacy = $false; Expected = $null },
  @{ Before = $replacement; Legacy = $true; Expected = $replacement },
  @{ Before = ''; Legacy = $true; Expected = '' },
  @{ Before = $null; Legacy = $true; Expected = $null }
)) {
  # Old installation, same-AppId upgrade, then a possible takeover.
  $run = @{ DSHGo = $own }
  if ($null -eq $case.Before) { $run.Remove('DSHGo') } else { $run.DSHGo = $case.Before }
  $save = $run.ContainsKey('DSHGo') -and $run.DSHGo.Trim() -notin $ownCommands
  $type = if ($case.Type) { $case.Type } else { 1 }
  if ($save) { $original = $run.DSHGo; $savedType = $type } else { $run.Remove('DSHGo') }
  if ($case.Legacy) { $run.Remove('DSHGo'); $type = 0 }
  if ($case.During) { $run.DSHGo = $case.During; $type = 1 }
  if ($save -and !$run.ContainsKey('DSHGo')) { $run.DSHGo = $original; $type = $savedType }
  if ($case.ExpectedType -and $type -ne $case.ExpectedType) { throw 'Wrong restored registry type' }
  if ($case.Expected -cne $run.DSHGo) { throw 'Wrong post-uninstall Run ownership' }
}
'PASS: Pascal uninstall branches, 12 simulated Run ownership/type cases (REG_SZ and REG_EXPAND_SZ), no registry access'
