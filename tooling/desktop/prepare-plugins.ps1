# Only a missing Windows symlink privilege can be replaced by junctions.
param([string]$Flutter, [string]$App)
$ErrorActionPreference = 'Stop'
$started = [DateTime]::UtcNow
# Windows PowerShell turns native stderr into ErrorRecords even with 2>&1.
try {
  $ErrorActionPreference = 'Continue'
  $output = & $Flutter pub get 2>&1
  $code = $LASTEXITCODE
} finally { $ErrorActionPreference = 'Stop' }
$output | ForEach-Object { "$_" }
if ($code -ne 0) {
  if (-not ($output -match 'Building with plugins requires symlink support\.')) {
    throw "flutter pub get failed ($code)"
  }
  $config = '.dart_tool/package_config.json'
  foreach ($file in $config, '.flutter-plugins-dependencies') {
    $item = Get-Item -LiteralPath (Join-Path $App $file) -Force
    if ($item.LastWriteTimeUtc -lt $started) { throw "flutter pub get failed ($code): stale $file" }
    $json = Get-Content -LiteralPath $item.FullName -Raw -Encoding UTF8 | ConvertFrom-Json
    if (($file -eq $config -and $json.packages -isnot [array]) -or
        ($file -ne $config -and $json.plugins.windows -isnot [array])) { throw "invalid $file" }
  }
}
& (Join-Path $PSScriptRoot 'link-plugins.ps1') -App $App
