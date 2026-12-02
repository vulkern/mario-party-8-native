$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$build = Join-Path $root 'build\launcher-native'
$imgui = Join-Path $build 'imgui'
$imguiPin = '4806a1924ff6181180bf5e4b8b79ab4394118875'
$out = Join-Path $build 'package'
$msys = if ($env:MSYS2_ROOT) { $env:MSYS2_ROOT } else { 'C:\msys64' }
$bin = Join-Path $msys 'clang64\bin'
$clang = Join-Path $bin 'clang++.exe'
if (-not (Test-Path -LiteralPath $clang)) { throw 'Install the MSYS2 CLANG64 compiler with setup-windows.ps1 first.' }
$env:MSYSTEM = 'CLANG64'
& "$msys\usr\bin\bash.exe" -lc 'pacman -S --needed --noconfirm mingw-w64-clang-x86_64-nlohmann-json'
if ($LASTEXITCODE) { throw 'Could not install the JSON header.' }
New-Item -ItemType Directory -Force $imgui, "$out\licenses" | Out-Null
if (-not (Test-Path -LiteralPath "$imgui\.git")) {
  git -C $imgui init --quiet
  if ($LASTEXITCODE) { throw 'Could not initialize the pinned ImGui checkout.' }
}
$head = git -C $imgui rev-parse --verify --quiet HEAD
if ($head -ne $imguiPin) {
  git -C $imgui fetch --quiet --depth=1 https://github.com/ocornut/imgui.git $imguiPin
  if ($LASTEXITCODE) { throw 'Could not fetch pinned Dear ImGui sources.' }
  git -C $imgui checkout --quiet FETCH_HEAD
  if ($LASTEXITCODE) { throw 'Could not check out pinned Dear ImGui sources.' }
}

$outExe = Join-Path $out 'LauncherNative.exe'
$sources = @(
  "$PSScriptRoot\main.cpp",
  "$PSScriptRoot\vendor\recharged\launcher\ui_kit.cpp",
  "$imgui\imgui.cpp", "$imgui\imgui_draw.cpp", "$imgui\imgui_tables.cpp", "$imgui\imgui_widgets.cpp",
  "$imgui\backends\imgui_impl_sdl3.cpp", "$imgui\backends\imgui_impl_sdlrenderer3.cpp"
)
& $clang -std=c++20 -O2 -mwindows "-I$imgui" "-I$PSScriptRoot\vendor\recharged" @sources -o $outExe -lSDL3 -lcomdlg32 -lshell32
if ($LASTEXITCODE) { throw 'The native launcher did not compile.' }

$rustTarget = Join-Path $build 'rust-target'
cargo build --locked --release --manifest-path (Join-Path $root 'rust-port\Cargo.toml') --target-dir $rustTarget --bin wii-banner-art
if ($LASTEXITCODE) { throw 'The Wii banner extractor did not compile.' }
$bannerExe = Join-Path $out 'wii-banner-art.exe'
Copy-Item -LiteralPath (Join-Path $rustTarget 'release\wii-banner-art.exe') -Destination $bannerExe -Force

$queue = [Collections.Generic.Queue[string]]::new()
$libraries = @{}
$queue.Enqueue($outExe)
$queue.Enqueue($bannerExe)
while ($queue.Count) {
  $imports = & "$bin\llvm-objdump.exe" -p $queue.Dequeue()
  if ($LASTEXITCODE) { throw 'Could not inspect the launcher dependencies.' }
  foreach ($line in ($imports | Select-String 'DLL Name:\s*(.+)$')) {
    $name = $line.Matches[0].Groups[1].Value.Trim()
    $file = Join-Path $bin $name
    if ($libraries.ContainsKey($name) -or -not (Test-Path -LiteralPath $file)) { continue }
    $libraries[$name] = $file
    Copy-Item -LiteralPath $file -Destination $out -Force
    $queue.Enqueue($file)
  }
}

Copy-Item -LiteralPath "$imgui\LICENSE.txt" -Destination "$out\licenses\Dear-ImGui.txt" -Force
Copy-Item -LiteralPath "$PSScriptRoot\vendor\recharged\LICENSE" -Destination "$out\licenses\Recharged.txt" -Force
$licenses = Join-Path $msys 'clang64\share\licenses'
Copy-Item -LiteralPath "$licenses\SDL3\LICENSE.txt" -Destination "$out\licenses\SDL3.txt" -Force
Copy-Item -LiteralPath "$licenses\json\LICENSE.MIT" -Destination "$out\licenses\nlohmann-json.txt" -Force
Copy-Item -LiteralPath "$licenses\libc++-runtime\LICENSE" -Destination "$out\licenses\LLVM.txt" -Force
Copy-Item -LiteralPath "$licenses\libiconv\COPYING.LIB" -Destination "$out\licenses\GNU-libiconv-LGPL.txt" -Force
Copy-Item -LiteralPath "$licenses\libiconv\COPYING" -Destination "$out\licenses\GNU-libiconv-GPL.txt" -Force
Write-Host "Native launcher build is ready in $out"
