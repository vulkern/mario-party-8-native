# Build from a local copy of Mario Party 8 (PAL Rev 1).
param(
  [Parameter(Mandatory = $true)][string]$Disc,
  [string]$DataRoot,
  [switch]$ReportProgress,
  [ValidateRange(1, 256)][int]$Jobs = [Environment]::ProcessorCount
)
$ErrorActionPreference = "Stop"
$env:PYTHONUNBUFFERED = '1'
if ($env:RECOMPLAUNCHER -or $ReportProgress) { Write-Host 'progress 0.05 Checking build tools' }
$game = Get-Content "$PSScriptRoot\game.json" -Raw | ConvertFrom-Json
$discItem = Get-Item -LiteralPath $Disc
$Disc = $discItem.FullName
if (-not $DataRoot) { $DataRoot = $PSScriptRoot }
$DataRoot = [IO.Path]::GetFullPath($DataRoot)
$runtime = Join-Path $DataRoot 'build\runtime'
$play = Join-Path $DataRoot 'play'

$python = $null
foreach ($command in 'py', 'python') {
  if (Get-Command $command -ErrorAction SilentlyContinue) {
    $pythonArgs = @('-c', 'import sys; print(sys.executable)')
    if ($command -eq 'py') { $pythonArgs = @('-3') + $pythonArgs }
    $candidate = & $command @pythonArgs
    if ($LASTEXITCODE -eq 0) { $python = $candidate; break }
  }
}
if (-not $python) { throw 'Python 3 is required. Install it from python.org and run setup again.' }
if (-not (Get-Command git -ErrorAction SilentlyContinue)) { throw 'Git is required. Install Git for Windows and run setup again.' }

$msys = if ($env:MSYS2_ROOT) { $env:MSYS2_ROOT } else { 'C:\msys64' }
$bash = Join-Path $msys 'usr\bin\bash.exe'
if (-not (Test-Path -LiteralPath $bash)) {
  winget install --id MSYS2.MSYS2 -e --accept-package-agreements --accept-source-agreements
  if (-not (Test-Path -LiteralPath $bash)) { throw "MSYS2 is required at $msys. Install it from msys2.org or set MSYS2_ROOT." }
}
$env:MSYS2_ROOT = $msys
$env:MSYSTEM = 'CLANG64'
Write-Host 'Installing build dependencies in MSYS2...'
& $bash -lc 'pacman -S --needed --noconfirm mingw-w64-clang-x86_64-clang mingw-w64-clang-x86_64-lld mingw-w64-clang-x86_64-ninja mingw-w64-clang-x86_64-glfw mingw-w64-clang-x86_64-sdl3 mingw-w64-clang-x86_64-vulkan-headers mingw-w64-clang-x86_64-vulkan-loader mingw-w64-clang-x86_64-shaderc'
if ($LASTEXITCODE) { throw 'MSYS2 could not install the dependencies. Run pacman -Syu in MSYS2, then retry setup.' }

if (-not (Test-Path -LiteralPath "$runtime\.git")) {
  git clone --quiet $game.runtime.repository $runtime
  if ($LASTEXITCODE) { throw 'Could not clone the runtime.' }
}
if ((git -C $runtime rev-parse HEAD) -ne $game.runtime.commit) {
  git -C $runtime fetch --quiet origin $game.runtime.commit
  if ($LASTEXITCODE) { throw 'Could not fetch the pinned runtime.' }
  git -C $runtime checkout --quiet $game.runtime.commit
  if ($LASTEXITCODE) { throw 'Could not check out the pinned runtime.' }
}
$patches = 'runtime-build-paths.patch', 'runtime-large-disc.patch', 'runtime-pointer.patch',
           'runtime-volume.patch', 'runtime-keyboard-motion.patch', 'runtime-pc-display.patch',
           'runtime-fullscreen.patch', 'runtime-input-diagnostics.patch', 'runtime-window-title.patch',
           'runtime-shader-cache.patch', 'runtime-bootstrap-shaders.patch', 'runtime-disc-timing.patch', 'runtime-module-fallback.patch', 'runtime-module-reuse.patch',
           'runtime-title-debug.patch', 'runtime-shader-warmup-status.patch'
foreach ($name in $patches) {
  if (-not (Test-Path -LiteralPath (Join-Path $PSScriptRoot "patches\$name"))) {
    throw "Required patch $name is missing. Extract the complete setup archive."
  }
}
foreach ($name in $patches) {
  $patch = Join-Path $PSScriptRoot "patches\$name"
  $preference = $ErrorActionPreference
  try {
    $ErrorActionPreference = 'SilentlyContinue'
    if ($name -eq 'runtime-pc-display.patch') {
      # Once the fullscreen patch is present, validate the unchanged portion
      # of the preceding display patch here and its window edits below.
      $fullscreenPatch = Join-Path $PSScriptRoot 'patches\runtime-fullscreen.patch'
      git -C $runtime apply --reverse --check $fullscreenPatch 2>$null
      if ($LASTEXITCODE -eq 0) {
        git -C $runtime apply --reverse --check --exclude='recomp/runtime/window.c' $patch
        if ($LASTEXITCODE) { throw "$name doesn't match the runtime checkout." }
        continue
      }
      # The current display patch includes the overlay shipped in Beta 2.
      $oldOverlay = Join-Path $PSScriptRoot 'patches\runtime-fps-overlay.patch'
      git -C $runtime apply --reverse --check $oldOverlay 2>$null
      if ($LASTEXITCODE -eq 0) {
        git -C $runtime apply --reverse $oldOverlay
        if ($LASTEXITCODE) { throw 'Could not migrate the Beta 2 overlay patch.' }
      }
    }
    git -C $runtime apply --check $patch 2>$null
    $needsPatch = $LASTEXITCODE -eq 0
  } finally {
    $ErrorActionPreference = $preference
  }
  if ($needsPatch) {
    git -C $runtime apply $patch
    if ($LASTEXITCODE) { throw "Could not apply $name." }
  } else {
    git -C $runtime apply --reverse --check $patch
    if ($LASTEXITCODE) { throw "$name doesn't match the runtime checkout." }
  }
}

if ($env:RECOMPLAUNCHER -or $ReportProgress) { Write-Host 'progress 0.15 Checking the disc image' }
if (-not $discItem.PSIsContainer) {
  Write-Host 'Checking the disc image...'
  $hash = (Get-FileHash -LiteralPath $Disc -Algorithm SHA256).Hash
  $Disc = Join-Path $runtime "recomp\build-$($game.id)\disc-$hash"
  & $python "$runtime\recomp\tools\extract_disc.py" $discItem.FullName --into $Disc
  if ($LASTEXITCODE) { throw 'Could not extract the disc image.' }
}
# The outer Wii disc header holds the retail revision. The partition boot.bin can differ.
$boot = [IO.File]::ReadAllBytes((Join-Path $Disc 'disc\header.bin'))
if ($boot.Length -lt 8) { throw 'The Wii disc header is incomplete.' }
$id = [Text.Encoding]::ASCII.GetString($boot, 0, 6)
if ($id -ne $game.id -or $boot[7] -ne $game.revision) {
  throw "Expected $($game.id) Rev $($game.revision), found $id Rev $($boot[7])."
}

# Prefer this player's profile, and use the upstream seed on the first build.
$titleData = "$runtime\recomp\build\title-data\$($game.title_folder)"
$playerData = "$play\title-data\$($game.title_folder)"
New-Item -ItemType Directory -Force $titleData | Out-Null
foreach ($file in 'profile.txt', 'discovered.txt', 'shaders.bin') {
  if (Test-Path -LiteralPath "$playerData\$file") {
    Copy-Item -LiteralPath "$playerData\$file" -Destination $titleData -Force
  }
}
if (-not (Test-Path -LiteralPath "$titleData\profile.txt")) {
  Copy-Item -LiteralPath "$PSScriptRoot\profile.txt" -Destination $titleData
}
$arguments = @("$runtime\recomp\tools\add_game.py", $Disc, '--jobs', $Jobs)
if ($game.fifo_breakpoints) { $arguments += '--fifo-breakpoints' }
if ($env:RECOMPLAUNCHER -or $ReportProgress) { Write-Host 'progress 0.35 Starting the native build' }
& $python @arguments
if ($LASTEXITCODE) { throw 'Building the game failed. See the compiler output above.' }

$bin = Join-Path $msys 'clang64\bin'
$objdump = Join-Path $bin 'llvm-objdump.exe'
if (-not (Test-Path -LiteralPath $objdump)) { $objdump = Join-Path $bin 'objdump.exe' }
$exe = "$runtime\recomp\build\wii-recomp.exe"
$queue = [Collections.Generic.Queue[string]]::new()
$queue.Enqueue($exe)
$queue.Enqueue("$runtime\recomp\build-$id\title.dll")
$libraries = @{}
while ($queue.Count) {
  $imports = & $objdump -p $queue.Dequeue()
  if ($LASTEXITCODE) { throw 'Could not inspect native binaries for DLL dependencies.' }
  foreach ($line in ($imports | Select-String 'DLL Name:\s*(.+)$')) {
    $dll = $line.Matches[0].Groups[1].Value.Trim()
    $library = Join-Path $bin $dll
    if ($dll -ieq 'vulkan-1.dll' -or $libraries.ContainsKey($dll) -or -not (Test-Path -LiteralPath $library)) { continue }
    $libraries[$dll] = $library
    $queue.Enqueue($library)
  }
}

if ($env:RECOMPLAUNCHER -or $ReportProgress) { Write-Host 'progress 0.92 Installing the game' }
New-Item -ItemType Directory -Force "$play\games" | Out-Null
$image = "$play\games\$id.wrd"
$source = Get-Item -LiteralPath "$runtime\games\$id.wrd"
$inputStream = [IO.File]::OpenRead($source.FullName)
try {
  $outputStream = [IO.File]::Create("$image.partial")
  try {
    $buffer = New-Object byte[] (4MB)
    $reported = -1
    while (($count = $inputStream.Read($buffer, 0, $buffer.Length)) -gt 0) {
      $outputStream.Write($buffer, 0, $count)
      $percent = [int][Math]::Floor(100.0 * $outputStream.Position / $source.Length)
      if ($ReportProgress -and $percent -ge ($reported + 5)) {
        Write-Host "install-copy $percent Copying the local game image"
        $reported = $percent
      }
    }
    if ($outputStream.Position -ne $source.Length) { throw 'The local game image copy was incomplete.' }
  } finally {
    $outputStream.Dispose()
  }
} finally {
  $inputStream.Dispose()
}
if ([IO.File]::Exists($image)) {
  [IO.File]::Replace("$image.partial", $image, [System.Management.Automation.Language.NullString]::Value)
} else {
  [IO.File]::Move("$image.partial", $image)
}
Copy-Item -LiteralPath $exe -Destination $play -Force
foreach ($library in $libraries.Values) { Copy-Item -LiteralPath $library -Destination $play -Force }

if ($env:RECOMPLAUNCHER -or $ReportProgress) { Write-Host 'progress 0.98 Verifying installed files' }
$installedImage = [IO.File]::OpenRead($image)
try {
  $reader = [IO.BinaryReader]::new($installedImage)
  $magic = [Text.Encoding]::ASCII.GetString($reader.ReadBytes(8))
  if ($installedImage.Length -ne $source.Length -or $magic -cne 'WIIRDISC' -or $reader.ReadUInt32() -ne 1) {
    throw 'The installed game image did not pass verification.'
  }
} finally {
  $installedImage.Dispose()
}
foreach ($original in (@($exe) + @($libraries.Values))) {
  $originalFile = Get-Item -LiteralPath $original
  $installedFile = Join-Path $play $originalFile.Name
  if (-not (Test-Path -LiteralPath $installedFile -PathType Leaf) -or
      (Get-Item -LiteralPath $installedFile).Length -ne $originalFile.Length) {
    throw "The installed file did not pass verification: $installedFile"
  }
}
if ($env:RECOMPLAUNCHER -or $ReportProgress) { Write-Host 'progress 1 Build complete' }
Write-Host "Build ready. Start with Play.bat from the project folder."
