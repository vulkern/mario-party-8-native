# Rust disc reader

This is the first component of a Rust runtime for Mario Party 8 Native. It reads
WIIRDISC v1 files (`.wrd`) with 64-bit offsets, serves the Wii data partition and raw
header, and locates native title libraries, tickets, title metadata, and shader recipes.
It uses only the Rust standard library.

The optional Windows hybrid build uses the Rust reader for disc images. The rest
of the host and the title library remain the existing Wii Recomp C implementation.
Extracted disc folders still use the existing C reader. The regular Windows
launcher and Release ZIP continue to use the standard host.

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
$msys = if ($env:MSYS2_ROOT) { $env:MSYS2_ROOT } else { 'C:/msys64' }
$env:Path = "$msys/clang64/bin;$env:Path"
$image = (Resolve-Path play/games/RM8P01.wrd).Path
& ./build/rust-port/hybrid/recomp/build/wii-recomp.exe $image
```

The hybrid log identifies the Rust reader when it opens the disc. Its default
saves, controller settings, and caches live beside the hybrid executable.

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
- Booted the hybrid host with `WII_RECOMP_NATIVE_ONLY=1`. The title screen
  rendered and the native save-selection module loaded.
- Replacing the rest of the host requires ports and cross-checks for CPU state
  and the translated-code ABI, IOS and saves, GX Vulkan rendering, DSP audio,
  controller input, interrupts, and timing. Disc extraction and PowerPC
  translation are still provided by the existing tools. Performance and
  full-game parity remain unmeasured.

The WIIRDISC format and virtual disc behavior come from
[Wii Recomp](https://github.com/SirWinstonChurchillTheFirst/wii-recomp),
particularly `recomp/tools/make_disc.py` and `recomp/runtime/drive.c`. This work
uses the parent repository's GPL-3.0-or-later license. Images and compiled title
libraries stay in the local `play` and `build` directories.
