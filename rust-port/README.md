# Rust runtime components

These are the first Rust runtime components for Mario Party 8 Native. The disc
reader opens WIIRDISC v1 files (`.wrd`) with 64-bit offsets, serves the Wii data
partition and raw header, and locates native title libraries, tickets, title
metadata, and shader recipes. The crate uses only the Rust standard library.
File-backed images use up to 8 MiB of partition read-ahead windows. Padding
between disc files stays virtual and large reads bypass the cache.

The optional Windows hybrid uses Rust for the disc image reader, DOL parsing and
loading, Wii firmware low-memory initialization, INI settings parsing, and Wii video timing (VI). The DOL
loader keeps the existing title verification and hardware hooks. These modules
contain no Mario Party 8-specific addresses or identifiers.

Rust also reads and writes the shader recipe cache header and validates complete
recipe records before Vulkan warmup. Compatible recipe files can still be shared
between hosts. The C graphics backend deduplicates the keys and compiles the
shaders and pipelines on the active GPU.

The hybrid shares the existing Wii Recomp title ABI and compiled title library.
The C host still handles the extracted folder reader, memory mapping, IOS and
saves, GX rendering, DSP, input and CPU scheduling. The regular Windows launcher and Release
ZIP use the standard host.

## Inspect an image

From the project root, with stable Rust installed:

```powershell
cargo run --release --locked --manifest-path rust-port/Cargo.toml -- inspect play/games/RM8P01.wrd
cargo test --locked --manifest-path rust-port/Cargo.toml
```

## Try the hybrid host

Run after the main Windows setup has built the title from your own disc. This uses
the existing Python 3 and MSYS2 CLANG64 tools and the Rust
`x86_64-pc-windows-gnu` target. The script checks the host source against the commit
in `game.json`, builds in an isolated directory, and uses the same compiled title
inside your existing disc image.

```powershell
rustup target add x86_64-pc-windows-gnu
py -3 rust-port/build-hybrid.py
.\Play-Rust.bat
```

In the desktop launcher, **Diagnostics → Play Rust hybrid** starts the built runtime and captures its log. The hybrid identifies itself in the window title and its disc startup message. Its default
saves, controller settings, and caches live beside the hybrid executable.

## Try experimental PAL60

Build the regular title and Windows Rust hybrid first, then run:

```powershell
py -3 tools/build-pal60.py
.\play-windows.ps1 -Rust -Pal60
```

For the supported PAL Rev 1 DOL, this builds a separate local title library.
It selects the game's EuRGB60 mode and sets its frame-based timer rate to 60.
Once the library exists, the launcher lists it in the Play menu and keeps test
saves in `build/rust-port/pal60-data`. The test reached Play Choices while
Vulkan was presenting at 60 FPS. Board pacing, motion inputs, and individual
minigames still need verification.

## Compare startup and frame pacing

```powershell
py -3 rust-port/compare-hosts.py --seconds 60 --present immediate
```

This runs the standard and hybrid hosts sequentially, with separate fresh caches
and save directories. It records the first rendered frame, presentation
intervals, the worst logged frame and premature exits. The logs and JSON report
are under `build/rust-port/benchmarks`. `--image` selects a different Wii Recomp
image to run through the same harness. The first frame can be part of startup.
With `--native-library`, both hosts load the same existing title DLL for the
selected image. This allows a comparison without the disc-to-cache copy.
For debugging a translated function, build the title locally with
`WII_RECOMP_EMIT_TRACE` set to its hexadecimal address. Set
`WII_RECOMP_NATIVE` to that title library when testing the existing disc image.
The runtime checks the title interface and disc program hash. For a bounded
memory sample, set `WII_RECOMP_TRACE_MEMORY` to the call address, an offset from
guest register r3, and a byte count (1?64). Use hexadecimal for the first two
fields and decimal for the count, as in `80123456:100:32`.

Reports also include new shader stage and pipeline timings. Add
`--trace-frames 100` to write a Chrome trace for each host and list the longest
Vulkan and host operations in the report. The startup trace separates Vulkan device
initialization, cache loading, frame resources, and clear shader setup.

For isolating regressions, build the same hybrid with C video timing and pass its
executable to the harness:

```powershell
py -3 rust-port/build-hybrid.py --without-video
py -3 rust-port/compare-hosts.py --rust-host build/rust-port/hybrid-without-video/recomp/build/wii-recomp.exe
```

## Replay an I/O trace without restarting the game

Set `WII_RECOMP_DISC_LOG=1` for a QA run and save the runtime's output. The
runtime reports reads over 25 ms with their size and partition offset. Compare
the file reads and checksums from the recorded workload:

```powershell
cargo run --release --locked --manifest-path rust-port/Cargo.toml -- replay play/games/RM8P01.wrd build/runtime.log
cargo run --release --locked --manifest-path rust-port/Cargo.toml -- replay play/games/RM8P01.wrd build/runtime.log --cache
```

## Verification and remaining work

- Synthetic tests cover reading across files and zero-filled gaps, the Wii raw
  partition table and marker, native entry selection, corrupt tables, and reading
  at offsets beyond 4 GiB.
- Confirmed the Rust reader opens the locally generated 3.56 GB PAL image
  `RM8P01` and sees 899 entries, including 893 partition files, with the Windows
  library beginning above 3 GiB.
- Compared the Rust and C readers on 1,790 read requests covering all 893
  partition files and samples from the raw disc header. Both readers returned
  identical bytes. 653 files started at image offsets above 2 GiB.
- The disc-reader-only hybrid rendered the title screen and loaded the native
  save-selection module with `WII_RECOMP_NATIVE_ONLY=1`. The expanded hybrid
  loaded the translated title and rendered Vulkan frames in the same mode,
  then stopped at native dispatch address zero. The regular C host also
  stalled in the corresponding scripted startup check. The cause remains open.
- The DOL and firmware fixtures cover overlapping BSS and copied sections,
  MEM1 and MEM2, malformed ranges, 64-bit disc offsets, PAL and NTSC setup,
  IOS families, and aligned file table placement. Settings fixtures cover
  comments, CRLF, byte strings, line errors and comma-separated lists.
- Compared the Windows Rust and C boot paths on three synthetic PAL and NTSC
  configurations with IOS 9, 28, and 53. Both paths produced the same MEM1 and
  MEM2 checksums, hardware writes, verified DOL extent, and entry address.
  The INI paths returned identical callback and error output for 12 parser
  cases and two comma-separated list cases.
- The VI port matches the pinned C runtime across 16,384 sampled beam positions,
  interrupt sequences and deadlines, including PAL, NTSC, register changes and
  pauses. See `tests/video-parity.c` for the fixture and `tests/video.rs` for
  the automated Cargo regressions. The host still owns guest registers and
  delivers the retrace and interrupt callbacks.
- Replacing the rest of the host requires ports and cross-checks for CPU state,
  IOS and saves, GX Vulkan rendering, DSP audio, controller input, interrupts
  and timing. Disc extraction and PowerPC translation still use the existing
  tools. Boot and full-game compatibility on other Wii titles, as well as
  comparative performance, remain unmeasured.

The WIIRDISC format and virtual disc behavior come from
[Wii Recomp](https://github.com/SirWinstonChurchillTheFirst/wii-recomp),
particularly `recomp/tools/make_disc.py` and `recomp/runtime/drive.c`. The boot
and INI replacements follow `recomp/runtime/loader.c` and `recomp/runtime/settings_file.c`. This work
uses the parent repository's GPL-3.0-or-later license. Images and compiled title
libraries stay in the local `play` and `build` directories.
