# Package the current Flutter runner, or repackage an existing Release directory without modifying it.
param(
  [string]$FromFlutterDir,
  [string]$RustHostExe,
  [string]$BuildName,
  [string]$BuildNumber,
  [string]$Out = (Join-Path $PSScriptRoot '../dist'),
  [string]$Flutter = $(if ($env:FLUTTER_BIN) { $env:FLUTTER_BIN } else { 'flutter' })
)
$ErrorActionPreference = 'Stop'
$app = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '../app')).Path
# An existing child of a junction is not itself a link. Walk up through ordinary
# directories and missing components, then rebuild the tail on the physical path.
function Get-PhysicalPath([IO.DirectoryInfo]$dir) {
  $tail = [Collections.Generic.Stack[string]]::new()
  while ($dir.Parent) {
    if ($dir.Exists -and ($dir.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
      $dir = $dir.ResolveLinkTarget($true)
    } else {
      $tail.Push($dir.Name)
      $dir = $dir.Parent
    }
  }
  $path = $dir.FullName
  foreach ($name in $tail) { $path = [IO.Path]::Combine($path, $name) }
  return $path.TrimEnd('\', '/') + '\'
}

$release = if ($FromFlutterDir) { (Resolve-Path -LiteralPath $FromFlutterDir).Path }
           else { Join-Path $app 'build/windows/x64/runner/Release' }
$release = $release.TrimEnd('\', '/')
$outDir = [IO.Path]::GetFullPath($ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Out))
$physicalRelease = Get-PhysicalPath $release
$physicalOut = Get-PhysicalPath $outDir
if (($outDir.TrimEnd('\', '/') + '\').StartsWith($release + '\', [StringComparison]::OrdinalIgnoreCase) -or
    $physicalOut.StartsWith($physicalRelease, [StringComparison]::OrdinalIgnoreCase)) {
  throw 'Output must be outside the Flutter directory'
}

if (!$RustHostExe) {
  $workspace = Join-Path $PSScriptRoot '../runtime/agent-host-rust'
  Push-Location $workspace
  try {
    cargo build --locked --release -p dsh-agent-host --target-dir target
    if ($LASTEXITCODE) { throw 'cargo build failed' }
  } finally { Pop-Location }
  $RustHostExe = Join-Path $workspace 'target/release/dsh-agent-host.exe'
}
$binary = Get-Item -LiteralPath $RustHostExe
if ($binary.PSIsContainer -or !$binary.Length) { throw "invalid Rust executable: $RustHostExe" }

$spec = (Select-String -LiteralPath (Join-Path $app 'pubspec.yaml') -Pattern '^version:\s*([^\s+]+)(?:\+(\d+))?').Matches[0]
$version = if ($BuildName) { $BuildName } else { $spec.Groups[1].Value }
if (!$FromFlutterDir) {
  if (!$BuildNumber) {
    $BuildNumber = $spec.Groups[2].Value
    if ([int64]$BuildNumber -le 1) {
      $BuildNumber = & python (Join-Path $PSScriptRoot 'build_number.py')
      if ($LASTEXITCODE) { throw 'build_number.py failed' }
    }
  }
  $appVersion = if ($env:DSH_APP_VERSION) { $env:DSH_APP_VERSION } else { "$version+$BuildNumber" }
  Push-Location $app
  try {
    & (Join-Path $PSScriptRoot 'desktop/prepare-plugins.ps1') -Flutter $Flutter -App $app
    & $Flutter build windows --release --no-pub --build-name $version --build-number $BuildNumber `
      "--dart-define=DSH_APP_VERSION=$appVersion"
    if ($LASTEXITCODE) { throw 'flutter build windows failed' }
  } finally { Pop-Location }
} else {
  Write-Warning 'Repacking preserves the compiled UI and runner. An unmodified v2.1.2 build lacks Rust host integration.'
}

$required = @(
  'dsh_go.exe', 'flutter_windows.dll', 'sqlite3.dll',
  'msvcp140.dll', 'vcruntime140.dll', 'vcruntime140_1.dll',
  'window_manager_plugin.dll', 'screen_retriever_windows_plugin.dll', 'tray_manager_plugin.dll',
  'flutter_secure_storage_windows_plugin.dll', 'flutter_webrtc_plugin.dll', 'libwebrtc.dll',
  'connectivity_plus_plugin.dll', 'file_selector_windows_plugin.dll', 'share_plus_plugin.dll',
  'url_launcher_windows_plugin.dll', 'onnxruntime.dll', 'sherpa-onnx-c-api.dll', 'concrt140.dll',
  'msvcp140_1.dll', 'msvcp140_2.dll', 'msvcp140_atomic_wait.dll', 'msvcp140_codecvt_ids.dll',
  'data/app.so', 'data/icudtl.dat', 'data/flutter_assets/NativeAssetsManifest.json',
  'data/flutter_assets/desktop/app_icon.ico'
)
foreach ($rel in $required) {
  $file = Join-Path $release $rel
  if (!(Test-Path -LiteralPath $file -PathType Leaf) -or !(Get-Item -LiteralPath $file).Length) {
    throw "missing or empty release file: $rel"
  }
}
foreach ($rel in 'native_assets.json', 'data/flutter_assets/kernel_blob.bin',
    'data/flutter_assets/isolate_snapshot_data', 'data/flutter_assets/vm_snapshot_data') {
  if (Test-Path -LiteralPath (Join-Path $release $rel)) { throw "non-release file: $rel" }
}

New-Item -ItemType Directory -Force -Path $outDir | Out-Null
$target = Join-Path $outDir "dsh-go-windows-x64-$version-rust-host.zip"
$hostEntry = 'data/host/dsh-agent-host.exe'
Add-Type -AssemblyName System.IO.Compression.FileSystem
# Stream files directly to the zip so the original Node bundle stays intact.
$zip = [IO.Compression.ZipFile]::Open($target, 'Create')
try {
  foreach ($file in Get-ChildItem -LiteralPath $release -Recurse -File -Force) {
    $rel = $file.FullName.Substring($release.Length + 1).Replace('\', '/')
    if ($rel -eq $hostEntry -or $rel -like 'data/node/*' -or $file.Name -eq 'node.exe') { continue }
    [void][IO.Compression.ZipFileExtensions]::CreateEntryFromFile($zip, $file.FullName, $rel)
  }
  [void][IO.Compression.ZipFileExtensions]::CreateEntryFromFile($zip, $binary.FullName, $hostEntry)
} finally { $zip.Dispose() }

$zip = [IO.Compression.ZipFile]::OpenRead($target)
try {
  if ($zip.Entries.Name -contains 'node.exe' -or $zip.GetEntry($hostEntry).Length -ne $binary.Length) {
    throw 'invalid host payload'
  }
  foreach ($rel in $required) {
    if (!$zip.GetEntry($rel)) { throw "missing zip entry: $rel" }
  }
} finally { $zip.Dispose() }
"built $target"
