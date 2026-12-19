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
