# Mario Party 8 Native PC

[Windows beta releases](https://github.com/vulkern/mario-party-8-native/releases) · [Report a Windows issue](https://github.com/vulkern/mario-party-8-native/issues) · [Original port](https://github.com/SirWinstonChurchillTheFirst/mario-party-8-native)

A native build of **Mario Party 8** for Windows and Linux PCs, made by static recompilation:
the game's PowerPC code is translated to C and compiled for your PC. The runtime
can interpret PowerPC addresses that it has not yet translated. The Wii's hardware (graphics on Vulkan, sound, disc,
storage, controllers) is provided by the [wii-recomp runtime](https://github.com/SirWinstonChurchillTheFirst/wii-recomp).

> [!IMPORTANT]
> **No game code or data is in this repository or anywhere it downloads.** You need your own
> disc image of the game, dumped from your own disc. The translation runs on your PC.

## Windows quick start

1. Extract the Windows beta ZIP from Releases. The package contains the launcher, build scripts, and patches.
2. Open `Launcher.bat`. In **Game files**, select your PAL Rev 1 image (`RM8P01`) and choose **Build game**.
3. Choose a render scale, display mode, and player 1 pointer, then select **Play**.

![Mario Party 8 Native launcher](docs/launcher.png)

The Windows port uses Vulkan and requires an AVX2-capable x64 CPU. Install Git for Windows
and Python 3 before the first build. Setup uses MSYS2 and requires internet access for the
toolchain. Allow around 12 GB of free space. The Windows build uses 64-bit offsets so
recompiled disc images over 2 GiB open correctly.

Mouse movement controls the Wii pointer. Left click or Enter is A. Right click or
Backspace is B. Select **Mouse** as the player 1 pointer to keep a gamepad's gyro from
moving it. **Controller mappings** opens `play/controllers.ini` after the first run.

- **Controls** includes keyboard-and-mouse and right-stick gamepad presets for a virtual
  Wii Remote. Press **Q** to shake it, hold **I/J/K/L** to tilt, or press **F2** to cycle
  attachments. On an upright gamepad mapping, the right shoulder button shakes it.
- **Display** includes render scale, fullscreen, Vulkan presentation mode, and an
  in-game FPS counter. Mailbox and Immediate depend on driver support.
- **Audio** controls the Windows playback volume. **Save data** opens or backs up local
  saves. **Diagnostics** offers FPS logging, frame times, and native-only mode.

## Status

On a Ryzen 5 2600X and Radeon RX 570, this fork reached the title screen and save
selection at 2x with the PowerPC fallback disabled. The 2.5x startup test reached
50 FPS in several intervals and showed slower intervals during transitions.

> [!NOTE]
> **This is a beta.** The translation is done and the game starts and plays, but nobody has
> played it from start to finish yet. Please try it, and if something breaks, stutters or
> looks wrong, [open an issue](https://github.com/SirWinstonChurchillTheFirst/mario-party-8-native/issues)
> and say where in the game it happened, on which system and graphics card, and attach the
> console's output if you can.

Tested with **RM8P01** (Europe (PAL), revision 1).

Reaches the Minigame Tent and Free Play Arcade; the pointer follows the remote at once. The European disc runs at 50 Hz, as on a real Wii (it has no 60 Hz mode). Tested on Windows 11 by playing into the first real scene; on the Linux mini PC through the title to the file select. Known problem on the mini PC: after a save file was chosen the game once stopped responding (memory faults in the log); not yet reproduced or explained. With the current runtime version the game was started and run through its menus again on the mini PC (no stops, frame times as before); the scene named here was played with the version before. Nothing here says the game is playable to the end.

Only what is written here has been tested. It has not been played to the end. Other regions
or revisions may work but are untested.

Known limits of the runtime, for every game: the Wii Remote's speaker isn't played; real Wii
Remotes connect on Linux only (Windows uses keyboard, mouse and SDL3 controllers); on the
Linux mini PC, 3 of about 100 starts showed no picture and needed starting again.

## Benchmark

The same 90-second run on both machines: started from the disc, the same scripted inputs (the ones the tests use, through the intro and title into the menus), the first 15 s (start-up) left out, full screen, pictures at twice the Wii's resolution. The game caps itself at its own frame rate, so **Busy** (the share of each frame the game's code worked rather than waited) shows the headroom left.

| Machine | Average fps | 1 % low fps | Busy | Frames over 20 ms |
|---|---|---|---|---|
| High budget: Windows 11, Intel Core i7-13700KF, NVIDIA GeForce RTX 3070 Ti, 32 GB | 49.4 | 16.4 | 13.5 % | 48.67 % |
| Low budget: Batocera Linux mini PC (HP), AMD Ryzen 3 PRO 4350GE with Radeon Vega 6 graphics, 8 GB | 49.5 | 23.5 | 21.1 % | 32.05 % |

The European disc runs at 50 Hz, as on a real Wii, so 50 fps is its full speed; on a 60 Hz monitor every few frames are shown twice, which is why half the frames count as over 20 ms.

## Build and play

You need: your disc image (`.rvz`, `.iso`, `.wbfs`, `.wia`, `.gcz` or `.ciso`), a graphics card
with Vulkan, and a processor with AVX2 (Intel Haswell or AMD Zen and newer). The first build
takes a few minutes and needs about twice the disc image's size in free space.

**Windows 10/11 (x64)** – in PowerShell, in this folder:

```powershell
.\setup-windows.ps1 -Disc "D:\path\to\your\game.rvz"
.\Play.bat
```

It installs [MSYS2](https://www.msys2.org) with winget if it's missing (for the compiler), and
needs Python 3 and Git. Windows setup checks the disc ID and revision and currently accepts
`RM8P01` (PAL, Rev 1). It reads RVZ directly. Allow around 12 GB of workspace for extraction,
native code and the playable image. Subsequent builds reuse the extraction for the same image.

### Windows graphics settings

Either use `Launcher.bat` or create `settings.json` beside `Play.bat` to change settings:

```json
{
  "renderScale": "2",
  "displayMode": "windowed",
  "logFrameRate": false,
  "primaryPointer": "configured"
}
```

Render scale is measured against the original Wii render size. Available values are
`"1"`, `"3/2"`, `"2"`, `"5/2"`, `"3"`, and `"4"`. The runtime fits the scaled
image to the window or monitor. Use `"fullscreen"` to start in full screen.
PAL gameplay uses the original 50 Hz timing. FPS logging writes the actual presentation
rate to the console. To diagnose paths that still require PowerPC interpretation, set
`WII_RECOMP_NATIVE_ONLY=1` before launching. The session stops at the first missing native address.
Pointer options are `"configured"` (follow `controllers.ini`), `"mouse"`, `"gyro"`, and `"stick"`.

### RecompLauncher

The Windows setup archive contains the scripts, runtime pin, and launcher manifest.
It builds each player's game locally from their disc image. The manifest connects the
disc picker, setup, graphics settings, and save paths. In RecompLauncher's Developer
tools, use **Add a build** to test the extracted archive.

**Linux (x86-64)** – Debian/Ubuntu and relatives:

```bash
./setup-linux.sh /path/to/your/game.rvz
./play/play.sh
```

Playing again after more of the game has run? Run the setup again: the parts of the game that
ran are then compiled for speed.

## Controls

Keyboard, mouse and any controller SDL3 knows (Xbox, PlayStation, Switch Pro, …) work. The
defaults are written to `play/controllers.ini` on the first start, every setting explained.
**F11** (or Alt+Enter) switches to full screen; `WII_RECOMP_FULLSCREEN=1` starts in it.
Wii Remote pointer (the default): mouse points, Enter is A, Backspace is B.

## How it's made

- Runtime: [https://github.com/SirWinstonChurchillTheFirst/wii-recomp](https://github.com/SirWinstonChurchillTheFirst/wii-recomp) (branch `windows-port`, tested at
  `3367ea407700`), a fork of [Zontex/wii-recomp](https://github.com/Zontex/wii-recomp) with
  Windows support and the fixes this game needed. GPL-3.0-or-later.
- Hardware behaviour follows [Dolphin](https://dolphin-emu.org) where noted in the runtime's
  CREDITS.md.

## AI usage

Disclosed openly: the Windows port of the runtime, the fixes this game needed and the scripts in
this repository were written with an AI coding assistant (Claude, by Anthropic) under the
author's direction, and tested by running the game on real hardware as described above.
The Windows setup and launcher integration use Codex assistance. The upstream runtime
is itself developed with AI assistance.

## Support

This is free and stays free, with no paid features. If you like it, you can support it with a
coffee – voluntary, nothing in return: **[ko-fi.com/krogger](https://ko-fi.com/krogger)** ☕

## License

The scripts in this repository are GPL-3.0-or-later. Mario Party 8 is a trademark of Nintendo;
this project is not affiliated with or endorsed by Nintendo.

The launcher banner uses the public-domain photograph
[Santa Monica Pier Ferris Wheel at Night](https://commons.wikimedia.org/wiki/File:SantaMonicaPierFerrisWheel.jpg)
by Matt A. / Evasion Photography.

The native Windows launcher reuses the CC0 widgets and layout utilities from
[Recharged](https://github.com/previouslevelgames/recharged) by Previous Level Games.
It uses Dear ImGui, SDL3, and nlohmann/json. Attribution and build instructions are in
[launcher-native](launcher-native/README.md).
