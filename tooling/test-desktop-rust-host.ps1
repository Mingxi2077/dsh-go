# Exercise the packer with isolated, non-empty stand-ins for every Windows runtime file.
$ErrorActionPreference = 'Stop'
$pack = Join-Path $PSScriptRoot 'build-desktop-rust-host.ps1'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$temp = Join-Path $root ('.harness-tmp-pack-' + [guid]::NewGuid())
$release = Join-Path $temp 'Release'
$hostExe = $env:DSH_TEST_RUST_HOST
if (!$hostExe) { $hostExe = Join-Path $root 'runtime/agent-host-rust/target/release/dsh-agent-host.exe' }
$plugins = @(
  'window_manager_plugin.dll', 'screen_retriever_windows_plugin.dll', 'tray_manager_plugin.dll',
  'flutter_secure_storage_windows_plugin.dll', 'flutter_webrtc_plugin.dll', 'libwebrtc.dll',
  'connectivity_plus_plugin.dll', 'file_selector_windows_plugin.dll', 'share_plus_plugin.dll',
  'url_launcher_windows_plugin.dll', 'onnxruntime.dll', 'sherpa-onnx-c-api.dll', 'concrt140.dll',
  'msvcp140_1.dll', 'msvcp140_2.dll', 'msvcp140_atomic_wait.dll', 'msvcp140_codecvt_ids.dll'
)
$files = $plugins + @('dsh_go.exe', 'flutter_windows.dll', 'sqlite3.dll', 'msvcp140.dll',
  'vcruntime140.dll', 'vcruntime140_1.dll', 'data/app.so', 'data/icudtl.dat',
  'data/flutter_assets/NativeAssetsManifest.json', 'data/flutter_assets/desktop/app_icon.ico')
function Expect-Rejection($outDir, $message, $source = $release) {
  try { & $pack -FromFlutterDir $source -RustHostExe $hostExe -Out $outDir -WarningAction SilentlyContinue }
  catch {
    if (!$_.Exception.Message.Contains($message)) { throw }
    return
  }
  throw "expected rejection: $message"
}
try {
  New-Item -ItemType Directory -Path "$release/data/flutter_assets/desktop" | Out-Null
  foreach ($rel in $files) { Set-Content -LiteralPath (Join-Path $release $rel) -Value 'fixture' }
  New-Item -ItemType Directory -Path "$release/data/node" | Out-Null
  Set-Content -LiteralPath "$release/data/node/node.exe" -Value 'fixture'
  Set-Content -LiteralPath "$release/data/node/LICENSE" -Value 'fixture'
  $override = @{}
  if ($env:DSH_TEST_RUST_HOST) { $override.RustHostExe = $hostExe }
  & $pack -FromFlutterDir $release @override -Out "$temp/out"
  $zip = [IO.Compression.ZipFile]::OpenRead("$temp/out/dsh-go-windows-x64-2.1.2-rust-host.zip")
  try {
    if ($zip.Entries.FullName -like 'data/node/*') { throw 'unexpected Node payload' }
    $stream = $zip.GetEntry('data/host/dsh-agent-host.exe').Open()
    try { $actual = (Get-FileHash -InputStream $stream).Hash } finally { $stream.Dispose() }
    if ($actual -ne (Get-FileHash -LiteralPath $hostExe).Hash) { throw 'Rust host mismatch' }
    "verified Rust host SHA-256 $actual"
  } finally { $zip.Dispose() }
  Expect-Rejection $release 'Output must be outside'
  Expect-Rejection "$temp/Release/../Release/nested" 'Output must be outside'
  if ($IsWindows) {
    $alias = New-Item -ItemType Junction -Path "$temp/alias" -Target $release
    try {
      Expect-Rejection "$alias/nested/out" 'Output must be outside'
      Expect-Rejection "$alias/data/out" 'Output must be outside'
      Expect-Rejection $alias.FullName 'Output must be outside'
      Expect-Rejection "$release/nested" 'Output must be outside' $alias.FullName
      # The fixture has four subdirectories, two Node fixtures and the original stand-ins.
      if ((Get-ChildItem -LiteralPath $release -Force -Recurse).Count -ne ($files.Count + 6)) {
        throw 'packer modified its source through a junction'
      }
      foreach ($rel in $files) {
        if ((Get-Content -LiteralPath (Join-Path $release $rel)) -ne 'fixture') { throw "changed source: $rel" }
      }
    } finally { Remove-Item -LiteralPath $alias.FullName }
  }
  if (Test-Path -LiteralPath "$release/nested") { throw 'packer modified its source' }
  foreach ($rel in $plugins) {
    $file = Join-Path $release $rel
    Remove-Item -LiteralPath $file
    Expect-Rejection "$temp/out" "missing or empty release file: $rel"
    Set-Content -LiteralPath $file -Value 'fixture'
  }
} finally {
  $resolved = (Resolve-Path -LiteralPath $temp).Path
  if ($resolved -eq $temp -and (Split-Path $resolved -Leaf) -like '.harness-tmp-pack-*') {
    Remove-Item -LiteralPath $resolved -Recurse -Force
  }
}
