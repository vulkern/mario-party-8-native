# Native Windows launcher

Build after the MSYS2 CLANG64 setup:

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass -File launcher-native/build.ps1
```

The script writes the launcher, DLLs, photo, and dependency licenses to
`build/launcher-native/package`. Copy those files into the project root to run
them with `Launcher.bat`. Game setup and launch use the same PowerShell scripts
and settings as RecompLauncher.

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
