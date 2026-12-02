# Native Windows launcher

Build with MSYS2 CLANG64 and the Rust toolchain installed:

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass -File launcher-native/build.ps1
```

The script writes the launcher, local artwork extractor, DLLs, and dependency licenses to
`build/launcher-native/package`. Copy those files into the project root to run
them. `Launcher.bat` opens the standalone game launcher. `Launcher.bat --library`
opens the Wii Recomp library. Both use the same saved Mario Party 8 settings.
Play in the library starts the selected game directly. If a build is needed, the
library shows setup progress and launches the game when setup succeeds. Mario
Party 8 is supported. Wii Sports Resort is listed as planned and has no launch
action.

Use **Appearance** in the library sidebar or the standalone toolbar to choose
System, Light, or Dark. Both windows read this preference on startup. System
follows the Windows theme while the launcher is open.

The launcher extracts the original wordmark from the local PAL Rev 1 disc
banner after setup and caches it under `build/launcher-art`. The package contains
the extractor code and executable. Each player supplies their own disc image.

The Build page shows the current setup step, completed and pending steps, and
the latest log messages. The current PowerPC translator emits C, which the
toolchain compiles into the native title library. Setup checks the installed
image header and compares the installed file sizes with the build outputs.
When Play starts, a separate checklist shows preparation of known Vulkan
shaders before the first frame. New shader variants can still be generated
while playing.

## Third-party code

- `vendor/recharged/launcher` contains the original CC0 widgets and DPI utilities
  from [Recharged by Previous Level Games](https://github.com/previouslevelgames/recharged/tree/053746ffc142728ee8d4231eb4e9adbfc11bb30d/src/launcher).
- [Dear ImGui](https://github.com/ocornut/imgui/tree/4806a1924ff6181180bf5e4b8b79ab4394118875)
  is MIT-licensed. The pin matches the toolkit's own submodule.
- The Windows build uses [SDL3](https://github.com/libsdl-org/SDL), the
  [LLVM C++ runtime](https://github.com/llvm/llvm-project), and
  [nlohmann/json](https://github.com/nlohmann/json) from MSYS2.
- SDL3 depends on the unmodified MSYS2
  [GNU libiconv package](https://packages.msys2.org/packages/mingw-w64-clang-x86_64-libiconv).
  The package page provides source files and the build recipe. The release
  includes the applicable license texts alongside the DLLs.
