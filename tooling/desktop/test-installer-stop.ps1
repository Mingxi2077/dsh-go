# Exercise the exact embedded command with synthetic CIM rows and no live processes.
$ErrorActionPreference = 'Stop'
$iss = Get-Content -LiteralPath (Join-Path $PSScriptRoot 'installer.iss') -Raw -Encoding UTF8
$body = [regex]::Match($iss, '(?s)Script :=\s*(.*?)\s*;\s*Exec\(PsExe,').Groups[1].Value
$root = "C:\Apps\O'Brien DSH"
$exe = "$root\data\host\dsh-agent-host.exe"
$nodeExe = "$root\data\node\node.exe"
function QuotePs($path) {
  $literal = "'" + $path.Replace("'", "''") + "'"
  "'" + $literal.Replace("'", "''") + "'"
}
$body = $body.Replace('QuotePs(AppRust)', (QuotePs $exe)).Replace('QuotePs(AppNode)', (QuotePs $nodeExe))
if ($body -notmatch "^'(?:[^']|'')*'(?:\s*\+\s*'(?:[^']|'')*')*$") { throw 'Invalid Pascal string concatenation' }
$command = ([regex]::Matches($body, "'((?:[^']|'')*)'") | ForEach-Object { $_.Groups[1].Value.Replace("''", "'") }) -join ''
if ($command.Contains('"')) { throw 'Unescaped double quote in -Command' }
$errors = $null
[void][Management.Automation.Language.Parser]::ParseInput($command, [ref]$null, [ref]$errors)
if ($errors) { throw $errors[0] }
$instances = @(
  @{ ExecutablePath = $exe; ProcessId = 11; CommandLine = '"host" serve --data "D:\my data\a" --tray' }
  @{ ExecutablePath = $exe.ToLowerInvariant(); ProcessId = 12; CommandLine = 'host serve --data D:\second' }
  @{ ExecutablePath = $exe; ProcessId = 13; CommandLine = 'host serve --launch-ui "C:\UI --data wrong\app.exe"' }
  @{ ExecutablePath = $exe; ProcessId = 14; CommandLine = 'host serve "--data=D:\profile b\\"' }
  @{ ExecutablePath = 'C:\other\dsh-agent-host.exe'; ProcessId = 15; CommandLine = 'host serve --data D:\other' }
  @{ ExecutablePath = $exe; ProcessId = 16; CommandLine = 'host serve --data D:\gone' }
)
$stops = [Collections.Generic.List[string]]::new()
$kills = [Collections.Generic.List[int]]::new()
function Get-CimInstance { param($ClassName, $Filter) $instances }
function Get-Process {
  param($Id)
  $target = [pscustomobject]@{ Id = $Id; Path = $(if ($Id -eq 16) { 'C:\other\dsh-agent-host.exe' } else { $exe }) }
  $target | Add-Member ScriptMethod WaitForExit { if ($args.Count) { $this.Id -ne 12 } }
  $target | Add-Member ScriptMethod Kill { $kills.Add($this.Id) }
  $target
}
function Start-Process {
  param($FilePath, $ArgumentList, $WindowStyle, [switch]$PassThru)
  if ($FilePath -cne $exe -or $WindowStyle -ne 'Hidden') { throw 'Unexpected launch' }
  $stops.Add(($ArgumentList -join ' '))
  [pscustomobject]@{} | Add-Member ScriptMethod WaitForExit { $true } -PassThru
}
# Run only the Rust part, after parsing the entire command including Node.
& ([scriptblock]::Create($command.Substring(0, $command.IndexOf('$node ='))))
$prefix = 'stop --expect-exe "' + $exe + '"'
$expected = @(
  ($prefix + ' --data "D:\my data\a"')
  ($prefix + ' --data "D:\second"')
  $prefix
  ($prefix + ' --data "D:\profile b\\"')
)
if (($stops -join '|') -cne ($expected -join '|')) { throw "Wrong stop arguments: $stops" }
if (($kills -join ',') -ne '12') { throw "Wrong remaining PIDs: $kills" }
'PASS: Pascal string, PowerShell syntax, 4 targeted stops, unrelated/reused PID excluded, 1 forced exit'

# Check the actual Pascal branches in both preprocessor variants. The in-memory
# Run values below never call the registry provider or execute an uninstaller.
function Assert-Pascal([string]$source, [string]$fragment) {
  $expected = ($fragment -replace '\s+', ' ').Trim()
  if (-not ($source -replace '\s+', ' ').Contains($expected)) { throw "Missing Pascal: $expected" }
}
Assert-Pascal $iss 'var SavedRunner: String; RestoreRunner: Boolean;'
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
foreach ($rust in $false, $true) {
  $hostCleanup = if ($rust) {
    'if RegQueryStringValue(HKCU, RunKey, HostName, RunValue) and (CompareText(RunValue, HostCommand) = 0) then RegDeleteValue(HKCU, RunKey, HostName);'
  } else { '' }
  $code = $event -replace '(?s)#ifdef RustHost(.*?)#endif', $(if ($rust) { '$1' } else { '' })
  Assert-Pascal $code 'if CurUninstallStep = usUninstall then begin StopBundledHost(ExpandConstant(''{app}''));'
  Assert-Pascal $code @"
    if RegQueryStringValue(HKCU, RunKey, RunnerName, RunValue) then begin
      if OwnRunner(RunValue) then RegDeleteValue(HKCU, RunKey, RunnerName)
      else begin SavedRunner := RunValue; RestoreRunner := True; end;
    end;
    $hostCleanup
  end else if CurUninstallStep = usPostUninstall then begin
    if RestoreRunner and not RegValueExists(HKCU, RunKey, RunnerName) then
      if not RegWriteStringValue(HKCU, RunKey, RunnerName, SavedRunner) then
        RaiseException('Cannot restore ' + RunnerName);
  end;
end;
"@
}
$appExe = 'C:\Apps\DSH\dsh_go.exe'
$own = '"' + $appExe + '" --minimized'
$ownCommands = @($own, ('"' + $appExe + '"'), $appExe, ($appExe + ' --minimized'))
$other = '  "D:\Other App\dsh_go.exe" --minimized  '
$replacement = '"E:\Node\dsh_go.exe"'
foreach ($case in @(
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
  if ($save) { $original = $run.DSHGo } else { $run.Remove('DSHGo') }
  if ($case.Legacy) { $run.Remove('DSHGo') }
  if ($case.During) { $run.DSHGo = $case.During }
  if ($save -and !$run.ContainsKey('DSHGo')) { $run.DSHGo = $original }
  if ($case.Expected -cne $run.DSHGo) { throw 'Wrong post-uninstall Run ownership' }
}
'PASS: Pascal uninstall branches (Node/Rust), 9 simulated Run ownership cases, no registry access'
