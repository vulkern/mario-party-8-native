param(
  [string]$DataRoot,
  [switch]$Rust,
  [switch]$Pal60
)
$ErrorActionPreference = 'Stop'
if (-not $DataRoot) { $DataRoot = $env:RECOMPLAUNCHER_DATA }
if (-not $DataRoot) { $DataRoot = $PSScriptRoot }
$game = Get-Content -LiteralPath (Join-Path $PSScriptRoot 'game.json') -Raw | ConvertFrom-Json
$play = Join-Path $DataRoot 'play'
$image = Join-Path $play "games\$($game.id).wrd"
$exe = Join-Path $play 'wii-recomp.exe'
if ($Pal60) { $Rust = $true }
if ($Rust) {
  $exe = Join-Path $PSScriptRoot 'build\rust-port\hybrid\recomp\build\wii-recomp.exe'
  if (-not (Test-Path -LiteralPath $exe -PathType Leaf)) {
    throw 'Build the experimental Rust hybrid first with py -3 rust-port/build-hybrid.py.'
  }
  $msys = if ($env:MSYS2_ROOT) { $env:MSYS2_ROOT } else { 'C:\msys64' }
  $env:Path = "$(Join-Path $msys 'clang64\bin');$env:Path"
}
if (-not ((Test-Path -LiteralPath $exe -PathType Leaf) -and (Test-Path -LiteralPath $image -PathType Leaf))) {
  throw 'Run setup-windows.ps1 with your disc image before playing.'
}
if ($Pal60) {
  $palLibrary = Join-Path $DataRoot 'build\runtime\recomp\build-RM8P01\title-pal60.dll'
  if (-not (Test-Path -LiteralPath $palLibrary -PathType Leaf)) {
    throw 'Build the experimental PAL60 library first with py -3 tools/build-pal60.py.'
  }
  $env:WII_RECOMP_NATIVE = $palLibrary
  $palData = Join-Path $DataRoot 'build\rust-port\pal60-data'
  if (-not $env:WII_RECOMP_SAVES) { $env:WII_RECOMP_SAVES = Join-Path $palData 'saves' }
  if (-not $env:WII_RECOMP_TITLE_DATA) { $env:WII_RECOMP_TITLE_DATA = Join-Path $palData 'title-data' }
  if (-not $env:WII_RECOMP_WINDOW_TITLE) { $env:WII_RECOMP_WINDOW_TITLE = "$($game.title) - Rust Hybrid PAL60 (Experimental)" }
}
if (-not $env:WII_RECOMP_WINDOW_TITLE) {
  $env:WII_RECOMP_WINDOW_TITLE = if ($Rust) { "$($game.title) - Rust Hybrid (Experimental)" } else { "$($game.title) - Native PC" }
}

$settingsPath = Join-Path $DataRoot 'settings.json'
$settings = if (Test-Path -LiteralPath $settingsPath) {
  Get-Content -LiteralPath $settingsPath -Raw | ConvertFrom-Json
}
if (-not $env:WII_RECOMP_SCALE) {
  $scale = if ($null -ne $settings.renderScale) { [string]$settings.renderScale } else { '2' }
  if ($scale -notin @('1', '3/2', '2', '5/2', '3', '4')) { throw "Unsupported render scale in settings.json: $scale" }
  $env:WII_RECOMP_SCALE = $scale
}
if (-not $env:WII_RECOMP_FULLSCREEN -and
    ($settings.displayMode -eq 'fullscreen' -or ($null -eq $settings.displayMode -and $env:RECOMPLAUNCHER_MODE -eq 'bigpicture'))) {
  $env:WII_RECOMP_FULLSCREEN = '1'
}
if (-not $env:WII_RECOMP_FPS_LOG -and $settings.logFrameRate -eq $true) { $env:WII_RECOMP_FPS_LOG = '1' }
if (-not $env:WII_RECOMP_POINTER -and $settings.primaryPointer -in @('mouse', 'gyro', 'stick')) {
  $env:WII_RECOMP_POINTER = [string]$settings.primaryPointer
}
foreach ($axis in 'X', 'Y') {
  $key = "WII_RECOMP_MOUSE_OFFSET_$axis"
  $offset = $settings."mouseOffset$axis"
  if (-not [Environment]::GetEnvironmentVariable($key) -and "$offset" -match '^-?[0-9]{1,2}$' -and
      [int]$offset -ge -20 -and [int]$offset -le 20) {
    [Environment]::SetEnvironmentVariable($key, [string]$offset)
  }
}
if (-not $env:WII_RECOMP_PRESENT -and $settings.presentMode -in @('fifo', 'mailbox', 'immediate')) {
  $env:WII_RECOMP_PRESENT = [string]$settings.presentMode
}
if (-not $env:WII_RECOMP_WINDOW_SIZE -and $settings.customWindow -eq $true -and
    "$($settings.windowWidth)" -match '^[0-9]{3,4}$' -and [int]$settings.windowWidth -ge 320 -and [int]$settings.windowWidth -le 8192 -and
    "$($settings.windowHeight)" -match '^[0-9]{3,4}$' -and [int]$settings.windowHeight -ge 240 -and [int]$settings.windowHeight -le 8192) {
  $env:WII_RECOMP_WINDOW_SIZE = "$($settings.windowWidth)x$($settings.windowHeight)"
}
if (-not $env:WII_RECOMP_WINDOW_FILTER -and $settings.windowFilter -eq 'nearest') {
  $env:WII_RECOMP_WINDOW_FILTER = 'nearest'
}
if (-not $env:WII_RECOMP_WINDOW_ASPECT -and $settings.windowAspect -eq 'stretch') {
  $env:WII_RECOMP_WINDOW_ASPECT = 'stretch'
}
if (-not $env:WII_RECOMP_FULLSCREEN_MODE -and "$($settings.fullscreenMode)" -match '^[0-9]{3,4}x[0-9]{3,4}@[0-9]{2,3}$') {
  $env:WII_RECOMP_FULLSCREEN_MODE = [string]$settings.fullscreenMode
}
if (-not $env:WII_RECOMP_DISPLAY_LIMIT -and $settings.capDisplay -eq $true -and
    "$($settings.displayLimit)" -match '^[0-9]{2,3}$' -and [int]$settings.displayLimit -ge 30 -and [int]$settings.displayLimit -le 240) {
  $env:WII_RECOMP_DISPLAY_LIMIT = [string]$settings.displayLimit
}
if (-not $env:WII_RECOMP_ATTACHMENT -and $settings.controllerAttachment -in @('none', 'nunchuk', 'classic')) {
  $env:WII_RECOMP_ATTACHMENT = [string]$settings.controllerAttachment
}
if ($settings.muteAudio -eq $true) { $env:WII_RECOMP_MUTE = '1' }
if (-not $env:WII_RECOMP_VOLUME -and "$($settings.audioVolume)" -match '^(100|[1-9]?[0-9])$') {
  $env:WII_RECOMP_VOLUME = [string]$settings.audioVolume
}
if ($settings.logFrameTimes -eq $true) { $env:WII_RECOMP_FRAME_LOG = '1' }
if ($settings.logShaders -eq $true) { $env:WII_RECOMP_SHADER_LOG = '1' }
if ($settings.showFps -eq $true) { $env:WII_RECOMP_FPS_OVERLAY = '1' }
if ($settings.nativeOnly -eq $true) { $env:WII_RECOMP_NATIVE_ONLY = '1' }

Push-Location -LiteralPath $play
try {
  $session = [Diagnostics.Stopwatch]::StartNew()
  $mode = if ($env:WII_RECOMP_FULLSCREEN -eq '1') { 'fullscreen' } else { 'windowed' }
  $present = if ($env:WII_RECOMP_PRESENT) { $env:WII_RECOMP_PRESENT } else { 'automatic' }
  $cap = if ($env:WII_RECOMP_DISPLAY_LIMIT) { $env:WII_RECOMP_DISPLAY_LIMIT } else { 'off' }
  Write-Host "[mp8] $([DateTimeOffset]::Now.ToString('o')) | $env:WII_RECOMP_WINDOW_TITLE | $($game.id) | scale $env:WII_RECOMP_SCALE | $mode | present $present | display cap $cap"
  & $exe $image
  $result = $LASTEXITCODE
  Write-Host ('[mp8] Game exited with code {0} after {1:F1} seconds' -f $result, $session.Elapsed.TotalSeconds)
} finally {
  Pop-Location
}
exit $result
