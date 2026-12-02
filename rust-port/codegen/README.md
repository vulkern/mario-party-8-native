# PowerPC to Rust code generator

This experimental translator accepts a contiguous, big-endian PowerPC 750
instruction region and emits standalone Rust source with one compiled body per
guest instruction. It is independent of the existing game build and title ABI.

```powershell
cargo run --locked --manifest-path rust-port/codegen/Cargo.toml -- fragment.bin 0x80004000 fragment.rs
cargo run --locked --manifest-path rust-port/codegen/Cargo.toml -- --dol main.dol entry 4 entry.rs
cargo run --locked --manifest-path rust-port/codegen/Cargo.toml -- --dol-entry main.dol boot.rs
cargo test --locked --manifest-path rust-port/codegen/Cargo.toml
```

Run the CPU boot probe against a local DOL from any Wii title:

```powershell
& ./rust-port/codegen/probe-boot.ps1 -DolPath ./main.dol -InstructionLimit 1000000
```

When directly starting a secondary DOL, supply the mounted disc with
`-DiscPath` and the arguments its Wii launcher passes to `OSExec` with
`-BootArgument`. The probe reserves a boot argument block below the disc file
table and leaves pointer setup to the guest's startup code.

Use `-Root @('80004000', '80005000')` to add known indirect entry addresses.
Use `-StopAtPc 80004000` to stop before that PowerPC instruction and print
the recent PCs, link register, argument registers, and device state.
Use `-WatchPc @('80004000', '80005000')` to log the first visit to each
address and continue booting. Each line includes the step count, display copies,
Bluetooth signaling and input counters, and the current argument registers.
`-WatchWord @('800030c8')` prints up to eight aligned guest RAM words when the
probe stops and at any watched instruction addresses.
Use `-InstructionClock` for a repeatable diagnostic run with one Wii time-base
tick per twelve PowerPC steps. Pass `-CyclesPerStep 12` to assign twelve nominal
Broadway cycles per step, or one time-base tick. This diagnostic schedule
isolates device timing from host load and uses a fixed cycle estimate. Frame
timing reports still measure host elapsed time. Use the default clock for
real-time output.
`-ProfilePpc` samples the guest instruction address every 4,096 CPU steps and
reports the eight most visited pages and instruction addresses. It helps locate a persistent startup loop
when an interrupt handler happens to be running at the end of the test.
Use `-TraceInstructions 24` to retain a bounded trace and print it at a fault
or at the instruction budget. A trace includes guest addresses and registers.
For headless performance comparisons, `-PpcQuantum 64` runs up to 64 PPC
instructions per dispatch while preserving the device service schedule.
Detailed tracing, frame capture and host audio keep single-instruction dispatch.
Use `-ReuseBuild` to keep observed roots and reuse the compiled probe for the
same DOL. The script recompiles when the generated Rust or runtime changes.
Use `-DspRomDirectory` with a local directory containing `dsp_rom.bin` and
`dsp_coef.bin` to enable the DSP's internal instruction and coefficient ROMs.
The probe uses the files from that directory for the current run.
Use `-TranslateAllText` to compile every aligned instruction in initialized
DOL text when an indirect call has no statically discovered target. This can
increase build time and uses a separate reusable cache. Unsupported opcodes
still stop at their guest address if executed.
Use `-LinkedTextDumpDirectory ./captures` to capture executable REL sections
from the guest's module queue at a probe stop. Each pass writes to its own
`rel-*` child directory. Pass that exact child to a later build with
`-LinkedTextFrom './captures/rel-…'`. The build reads guest addresses from the
snapshot filenames. In reachable mode, `-ReuseBuild` also imports roots from
the matching DOL profile when that profile is available. Add
`-TranslateAllText` when a linked build should also compile every executable
DOL instruction. `-CompileOnly` builds without starting the guest.

The game's OSLink code still loads and relocates the module. The generated Rust
checks each linked instruction against guest RAM and stops if the current
instruction has no compiled version. For a targeted capture, stop at a known
successful return from OSLink or at the first call into the linked module so the
snapshot reflects completed relocations. To combine relocated sections from
different captures, pass an explicit map such as
`-LinkedText @{ '80778600' = @('./run1/section.bin', './run2/section.bin') }`,
using the addresses reported by your runs. Keep these game-code captures local.
Use `-SoftwareGx` to try the software drawing path during a boot test.
The GX summary counts complete draw packets, packets accepted by the renderer,
and display copies. An accepted packet can still be culled or masked.
Use `-MeasureFrames` to report wall-clock intervals between captured GX display
copies. Headless captures measure the probe and its readback work. On-screen
presentation needs its own timing source.
Use `-TraceDspDma` to record bounded summaries of DSP reads and writes.
The trace compares writeback addresses with the audio buffer.
Use `-FrameDumpDirectory` with an existing local directory to save the last
available scanout or display copy as a BMP. The probe also saves the first
nonblack GX copy as soon as it appears, so a later fade or stall leaves that
image available. Each run picks unique names.
On Windows pass `-Present` to open a resizable output window once the probe
captures a GX display copy. `-PresentationFps` accepts 30–240 or 0 for
uncapped new-image submissions. The cap does not change guest timing.
On Windows, `-PlayAudio` enables optional WASAPI output through the default
device and builds the probe with Rust's stable MSVC toolchain. Combine it with
`-CompileOnly` to verify the build without opening the device or running the
guest. The default probe stays headless and silent.
Use `-DiscoveryPasses 2` to replay the boot with up to two observed indirect
targets. The probe accepts a target only when a link-register or count-register
branch reaches an untranslated instruction in the same DOL's text. Each replay
starts from fresh guest state. The combined roots are saved locally as
`roots.txt` beside that run's generated source.
Add `-DiscoverLinkedText` to also replay when execution reaches newly linked
or changed REL instructions. The probe captures the linked text locally,
adds any new section variants, and recompiles before the next pass. It stops
when a capture adds no new variant or when the pass budget is used. This
option defaults to two additional passes. `-LinkedTextDumpDirectory` controls
where snapshots go and defaults to the local probe's `captures` directory
in this mode.
Pass `-FontDirectory` to load local `font_japanese.bin` and `font_western.bin`
resources for firmware font reads over EXI.
Pass `-DiscPath` with a local WIIRDISC image to supply the disc drive and
initialize firmware memory from the title's boot header, file table, region,
and requested IOS. The standalone probe has no installed IOS revision database.
With `-DiscPath`, pass `-SaveDirectory` to enable persistent virtual NAND for
the mounted title. Use an existing directory dedicated to the Rust probe.
A boot replay with this option reads and writes the same per-title snapshot.
Pass `-VirtualRemoteSlot @(1)` to exercise the virtual Wii Remote identity
and Bluetooth connection for slot 1. Slots 1–4 are available. After the game
selects a report mode, an enabled slot provides neutral reports until it
receives host input. With `-Present`,
the first selected slot uses the focused window's buttons, pointer and shake key
once the guest establishes the Bluetooth HID transport.
The probe reports connection and HID counts and up to 16 recent HCI opcodes.
The probe translates, compiles and executes within a bounded PowerPC budget,
then prints the stop reason and guest PC. Its generated title code and
executable stay under the ignored `build/rust-boot-probe` directory.

Give the emitted `run` function the initial guest PC, registers, a mutable RAM
slice and its guest base address, and an instruction budget. The function
returns at a branch or fall-through outside the translated region, on an
out-of-range RAM access, or when it uses its budget. The CPU state keeps the
next PC when execution can resume.

The subset covers integer addition and subtraction with carry and overflow
variants, integer multiplication and division, XER transfers,
`ori`/`oris`, `xori`/`xoris`, `andi.`/`andis.`, integer register bit operations,
`cmp`/`cmpl` and `cmpi`/`cmpli` in 32-bit
mode, integer byte, halfword and word loads and stores with immediate and indexed
addressing, base updates, byte-reversed forms and word-multiple transfers,
shifts, rotates, masks, sign extension, leading-zero counts, LR/CTR transfers,
condition-register moves and bit operations,
direct and indirect branches, scalar floating-point memory operations with
immediate and indexed addressing, quantized paired-single
loads and stores, paired-single merges, scalar and paired-single moves and
sign operations, ordered and unordered scalar and paired comparisons,
integer word conversions, scalar and paired addition, subtraction,
multiplication and division, and FPSCR
transfers with condition recording. The floating-point register file keeps
both lanes as raw bits. Conversions and arithmetic honor guest rounding, and
FPSCR writes maintain the exception summary and rounding flags. Other
arithmetic instructions and delivery of floating-point exceptions are pending.
Loads and stores use big-endian guest data and a bounded RAM slice with `run`, or
a caller-provided `Bus` with `run_with_bus`. A custom bus must implement wide
reads and writes to support eight-byte transfers.
Single-precision stores round finite values using the host conversion, as in
the current C runtime. Exact Gekko truncation for non-single inputs is pending.
The bus can route accesses to guest devices and receives an instruction-boundary
callback after a machine-state register write. Its interrupt and address
translation behavior belongs to the caller. The bus also receives special-register
accesses other than LR and CTR, including both halves of the time base through
`mftb` and `mfspr`. If the machine cannot handle an access, the code
returns `Exit::SpecialRegister` with the guest PC, register number and direction.

The Rust `BootMachine` in the parent crate provides MEM1, MEM2 and locked-cache
addressing plus HID0, HID2, HID4, L2CR, BAT and GQR register state. The performance
monitor exposes its control and counter registers, including user read aliases.
Event accumulation and performance interrupts are pending. L2 invalidation
completes immediately in the coherent RAM model. Locked-cache block zeroing
uses the aligned Wii cache bank and requires the HID2 enable bit. Device-ordering
and cache maintenance instructions notify the bus. The boot probe uses a
coherent RAM model with fixed aliases; general BAT translation and hardware
cache timing are outside that model. With instruction relocation disabled,
the probe looks up compiled code for physical MEM1 and MEM2 addresses under
their cached aliases. PC, link addresses and relative branches keep the
actual execution address through the switch. The guest time base advances at 60.75 MHz
on a monotonic host clock. Guest writes change the guest counter without
affecting device time. The production launcher still uses the hybrid host.
Unsupported instructions
abort translation and report the word and guest address.
The boot machine routes RAM and the Processor Interface's interrupt, reset
code, hardware revision and aligned graphics FIFO pointer registers through
its bus methods. The GX command processor models its FIFO registers,
watermarks and breakpoints. The CPU gather pipe writes 32-byte bursts to
guest RAM. In the boot probe a headless decoder applies CP, BP, direct XF and
indexed XF loads from the FIFO and RAM-backed display lists, including Pixel
Engine token and finish interrupts. It reports the first unsupported command.
Progressive GX display copies write packed YUYV into guest RAM and can clear
the embedded framebuffer. The Video Interface can capture progressive and
ordinary interlaced scanout as RGBA. The optional software sink draws
unlit, untextured, in-frustum triangles in RGB8/Z24. It reports unsupported
GPU state. Textured drawing, host presentation, and timed GPU execution are
pending.
The Hollywood IPC mailbox exposes requests and queues completed replies, with
acknowledge and reply interrupts routed through both controllers. The probe
models the PowerPC-visible Hollywood GPIO pins and disc presence, and
enables the Rust IOS dispatcher for STM, title ID and save-directory queries,
drive inquiry, status, partition metadata and game data reads, and read-only
access to a generated SYSCONF system configuration. Other IOS devices and
filesystem services are pending.
The CPU handles system calls, external interrupts, and PowerPC decrementer
exceptions. It reads the SDK's installed exception vectors from guest RAM and
supports return through `rfi`. Other exception sources are pending.
The Memory Interface exposes its 16-bit registers and aligned word pairs.
Protection enforcement and live memory counters are pending.
The DSP control register provides initialization timing and interrupt flags.
The DSP mailboxes expose the boot ROM and initialization replies and consume
mail on low-half reads. The boot probe loads uploaded programs into DSP
instruction RAM and schedules the Rust DSP core. The core can execute the
initial mailbox handshake and transfer data through the DSP DMA registers. DSP
hardware loops use the DSP call and loop stacks for nested blocks. The probe
reports the first unsupported instruction or memory access.
The DSP accelerator can transfer aligned buffers between MEM1 and MEM2
and raises its completion interrupt after the copy.
The Audio Interface exposes its sample counter, volume and timing interrupt.
DSP audio DMA exposes its aligned source, transfer length, block countdown and
reload interrupts. Full DSP instruction coverage and sound output are pending.
The EXI controller executes immediate and RAM DMA transfers for the RTC and
in-memory SRAM and signals transfer completion. It implements the Wii debug
UART initialization and captures up to 4096 recent guest serial bytes. The probe can serve locally
provided fonts. Other firmware ROM reads and memory card devices are pending.
The disc interface supports register access, inquiry, disc ID, raw DMA reads
and completion/error interrupts. Command timing, encrypted partitions and IOS
disc services are pending.
The video interface uses the shared Rust timing model for its clock select,
beam counters, display interrupts and register state. Presentation is pending.
The Serial Interface models the four GameCube ports, poll and communication
registers, and transfer/read-ready interrupts. A host can supply an attached
controller's report to the machine. Native input mapping and Wii Remote
Bluetooth transport are pending.

DOL input accepts a byte range from one executable text section. Use a guest
address instead of `entry` to select a different range. `--dol-entry`
follows supported control flow through all DOL text sections, starting at the
DOL entry. It emits one dispatch function per 4 KiB guest address page to keep
the generated functions bounded. The instruction budget carries across pages.
The translator resolves bounded absolute switch tables and null-terminated
constructor lists backed by DOL data. It also follows text addresses loaded as
constants, including callback targets.
Additional hexadecimal roots allow other known indirect targets to be
included. Execution reports an unimplemented instruction with its PC and word,
and reports an undiscovered address separately. Whole-title translation, REL
support, and game-runtime integration are still pending. CPU exception delivery,
floating-point arithmetic, and most hardware devices remain outside this subset.
The tests use original synthetic instructions and
compile generated Rust with `rustc` before exercising the modeled behavior.
