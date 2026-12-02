# Mario Party 8 Native PC

[Windows beta](https://github.com/vulkern/mario-party-8-native/releases) · [Report an issue](https://github.com/vulkern/mario-party-8-native/issues) · [Upstream port](https://github.com/SirWinstonChurchillTheFirst/mario-party-8-native)

An unofficial PC recompilation of **Mario Party 8**. Setup translates Wii PowerPC code from your own disc image and compiles it locally. Wii Recomp provides the hardware runtime, including Vulkan graphics, audio, storage, and controller input. The download contains the launcher and build tools. Game data and translated title binaries stay on your PC.

**Supported Windows disc:** Europe (PAL), revision 1, ID `RM8P01`. Other revisions and regions are unverified.

## Rust port progress

`██████░░░░░░░░░░░░░░` **30% estimated** · Updated 2 December 2026

The pure-Rust PAL boot reached its 150 million PowerPC step test budget. Mario Party 8 requested `bootdll.rel` and resumed after the first post-initialization video retrace. A targeted trace also confirmed that the KPAD initialization wait reached controller-ready status. The guest cleared the saved Wii Remote entry before HID registration. The game had not started linking `bootdll.rel`. It submitted zero GX draw packets and the 640 × 527 display copy was black. The DSP finished the run without a reported fault, with zero sample accelerator reads and 4,096 silent stereo frames. Automated tests cover linked Wii modules, Wii Remote input reports, and virtual NAND saves across a remount. The separate Lua host supports mod lifecycle hooks and execution limits. The percentage is a manual estimate of the work toward a playable Rust build. [Rust boot test and implementation status](rust-port/codegen/README.md) · [Lua mod host](rust-port/mods/README.md)

The same Rust boot probe also ran the PAL combo disc's Wii Sports Resort executable (`SP2P01`, `WiiSports2P.dol`) with the disc launcher's boot arguments. The latest test passed `fmadds`, `frsqrte` and `ps_sum0`, then stopped at `fres` after 7,439,960 PowerPC steps. The game had not yet submitted a GX draw.

![Windows launcher home screen](docs/launcher.png)

## Install on Windows

1. Install Git for Windows and Python 3. Use a Windows 10/11 x64 PC with AVX2, a Vulkan-capable GPU, an internet connection for setup, and roughly 12 GB of free space.
2. Extract the Windows ZIP from [Releases](https://github.com/vulkern/mario-party-8-native/releases) and run `Launcher.bat`.
3. Open **Build**, choose your own PAL Rev 1 disc image, and select **Build game**. The first build uses MSYS2 and shows progress in the launcher. RVZ works directly, and the disc picker also accepts ISO, WBFS, WIA, GCZ, and CISO.
4. Choose your display and controller settings, then select **Play**.

From a source checkout, use the same build from PowerShell. The ZIP includes the native launcher. See its [build instructions](launcher-native/README.md) to compile it from source.

```powershell
.\setup-windows.ps1 -Disc "D:\path\to\your\game.rvz"
.\Play.bat
```

## Windows settings

| Page | Options |
| --- | --- |
| Display | Internal render scale from 1× to 4×, fullscreen resolution and refresh rate, original or stretched aspect ratio, custom window dimensions, smooth or nearest-neighbor upscaling, Vulkan presentation mode, display FPS cap, and an in-game FPS counter |
| Controls | Keyboard and mouse or right-stick gamepad presets, player 1 pointer source, virtual Wii Remote attachments, and an editable controller configuration |
| Audio | Volume and mute |
| Save data | Open local saves and create a timestamped backup |
| Diagnostics | Build and runtime logs, FPS, frame-time, and shader compilation logging, and native-only mode for testing |

The window can start at any size between **320 × 240 and 8192 × 8192**, subject to the desktop and GPU. The default keeps the Wii picture's aspect ratio. Fullscreen offers modes advertised by the primary monitor, with the desktop mode as fallback. Internal render scale controls the game's drawing resolution separately.

The European disc uses **50 Hz** for gameplay. The display cap is adjustable from 30 to 240 FPS and can be disabled. It limits display submissions when set below the game's frame rate. Higher caps leave the game's cadence alone. The overlay and `presented FPS` log measure Vulkan submissions to the display. VSync, Mailbox, and Immediate depend on the driver. An experimental source build selects the disc's EuRGB60 mode and adjusts the game's timer rate. It reached the mode selection menu at 60 presented FPS. See the [PAL60 build instructions](rust-port/README.md#try-experimental-pal60).

The mouse points the virtual Wii Remote. Left click or Enter presses **A**. Right click or Backspace presses **B**. Press **Q** to shake, hold **I/J/K/L** to tilt, and press **F2** to cycle attachments. Press **F11** to switch between fullscreen and windowed mode. Windows support for the simulated controls varies by minigame. The upstream runtime supports physical Wii Remotes on Linux.

### Build and game logs

**Build** shows the last few build messages while setup runs. PPC translation can take several minutes. Closing the launcher leaves the build running. Open it again to follow the current stage.

**Play** shows startup until the first rendered frame, then hides the launcher until the game exits. Use **Build → Repair or rebuild** when you want to rebuild an existing installation. Mouse offsets are under **Controls → Player 1**.

Use **Diagnostics** to open the build, game, or Rust log. The files are `build/launcher-setup.log`, `build/launcher-game.log`, and `build/launcher-rust-game.log`. The previous session's log is kept beside each one. The launcher writes measured time to first frame to `build/launcher-startup.log`.

Vulkan caches shader stages and pipelines locally. Cache files are written in the background, and a partial final record is repaired on the next run. **Diagnostics → Log shader compilation** records compile durations for new stages and pipelines. The Windows Vulkan runtime also embeds its two clear shaders. Other shaders may still need compiling the first time the game uses them.

## RecompLauncher

The Windows archive includes [the RecompLauncher manifest](recomplauncher.json) for the disc picker, on-device build, display settings, and save paths. Developers can use **Add a build** in RecompLauncher to test the extracted archive. Public catalogue listing is pending.

## Build on Linux

The source includes a setup script for Debian/Ubuntu and compatible x86-64 distributions. It installs the required packages and builds from your disc image.

```bash
./setup-linux.sh /path/to/your/game.rvz
./play/play.sh
```

## Compatibility

This is a beta. On Windows with PAL Rev 1, the Rust hybrid created a new save and reached the Minigame Tent, character selection, and rules confirmation. The test stalled when Free Play Arcade loaded a 3D model. Board gameplay, individual minigames, and controller compatibility still need testing. Wii Remote speaker audio is unavailable in the runtime. Please include your disc revision, OS, GPU, and the game log in an [issue](https://github.com/vulkern/mario-party-8-native/issues).

The optional [Rust hybrid](rust-port/README.md) replaces the disc reader, DOL loader, Wii boot-memory initialization, INI parser, and Wii video timing. Build it locally, then use the **Play** menu, **Diagnostics → Play Rust hybrid**, or `Play-Rust.bat`. The window identifies it as **Rust Hybrid (Experimental)**. Its saves and caches are separate. The expanded hybrid reached Vulkan frames, and synthetic Rust and C boot-state comparisons passed. The standard release uses the C host. The separate [PowerPC-to-Rust code generator](rust-port/codegen/README.md) runs translated PAL Nintendo Wii code through the Rust CPU and device models. See the Rust migration status above for tested titles and current boot limits.

## Release files

Release notes list the Windows archive's SHA-256. To compare it with your download, run `Get-FileHash -Algorithm SHA256 .\MarioParty8Native-*-windows-x64.zip` in PowerShell. The checksum verifies file integrity. The launcher binaries are unsigned.

## Source and credits

- Based on [Mario Party 8 Native](https://github.com/SirWinstonChurchillTheFirst/mario-party-8-native). The pinned [Wii Recomp runtime](https://github.com/SirWinstonChurchillTheFirst/wii-recomp) builds on [Zontex's Wii Recomp](https://github.com/Zontex/wii-recomp). The runtime's `CREDITS.md` identifies where it follows Dolphin.
- The [Windows launcher](launcher-native/README.md) uses Dear ImGui, SDL3, nlohmann/json, and CC0 widgets from [Recharged](https://github.com/previouslevelgames/recharged) by Previous Level Games. The banner uses a [public-domain Santa Monica Pier photograph](https://commons.wikimedia.org/wiki/File:SantaMonicaPierFerrisWheel.jpg) by Matt A. / Evasion Photography.
- The upstream Windows port and title fixes were developed with Claude assistance. This fork's setup and launcher were developed with Codex assistance. [Support the upstream author](https://ko-fi.com/krogger).
- Project scripts are [GPL-3.0-or-later](LICENSE). Mario Party 8 is a Nintendo trademark. This project is independent of Nintendo.
