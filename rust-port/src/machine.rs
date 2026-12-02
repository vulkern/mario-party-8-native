// SPDX-License-Identifier: GPL-3.0-or-later
//! Subsystems of the Rust Wii boot machine.

use std::{
    io,
    path::Path,
    time::{Duration, Instant},
};

use crate::TIME_BASE_HZ;
use crate::aram::Aram;
use crate::audio_dma::AudioDma;
pub use crate::audio_dma::{AudioDmaBlock, AudioDmaSourceSnapshot};
use crate::audio_interface::AudioInterface;
use crate::command_processor::CommandProcessor;
use crate::disc_interface::DiscInterface;
pub use crate::dsp_control::DspInterrupt;
use crate::dsp_control::{ADDRESS as DSP_CONTROL, DspControl, RESET as DSP_RESET};
use crate::dsp_core::DspRoms;
pub use crate::dsp_core::{DspDmaWritebackReport, DspFault};
pub use crate::dsp_mailbox::DspProgramUpload;
use crate::exi::Exi;
use crate::gx_commands::GxCommands;
pub use crate::gx_commands::{GxActivity, GxDecodeError};
pub use crate::gx_framebuffer::DisplayBuffer;
use crate::gx_framebuffer::read_display_rgba;
use crate::gx_vertex::GxDrawSink;
use crate::ios::Ios;
use crate::ipc::Ipc;
use crate::loader::{FirmwareMemory, ProgramMemory, initialize_firmware};
use crate::memory::{LOCKED_CACHE, LOCKED_CACHE_SIZE, WiiRam};
use crate::memory_interface::MemoryInterface;
use crate::pixel_engine::PixelEngine;
use crate::processor_interface::ProcessorInterface;
use crate::serial_interface::SerialInterface;
use crate::video_interface::VideoInterface;
use crate::wii_bluetooth::WiiBluetoothDiagnostics;

const DEC: u16 = 22;
const TBL_READ: u16 = 268;
const TBU_READ: u16 = 269;
const TBL_WRITE: u16 = 284;
const TBU_WRITE: u16 = 285;
const SPRG0: u16 = 272;
const SPRG3: u16 = 275;
const HID0: u16 = 1008;
const HID4: u16 = 1011;
const L2CR: u16 = 1017;
const L2_INVALIDATE_IN_PROGRESS: u32 = 1;
const GQR0: u16 = 912;
const GQR7: u16 = 919;
const HID2: u16 = 920;
const WPAR: u16 = 921;
const HID2_LOCKED_CACHE_ENABLE: u32 = 1 << 28;
const PI_CAUSE: u32 = 0x0c00_3000;
const PI_MASK: u32 = 0x0c00_3004;
const PI_RESET_BUTTON_UP: u32 = 1 << 16;
const PI_IPC: u32 = 1 << 14;
const PI_DSP: u32 = 1 << 6;
const PI_AUDIO: u32 = 1 << 5;
const PI_EXI: u32 = 1 << 4;
const PI_DI: u32 = 1 << 2;
const PI_VIDEO: u32 = 1 << 8;
const PI_SERIAL: u32 = 1 << 3;
const PI_GX: u32 = 1 << 11;
const PI_FIFO_RESET: u32 = 0x0c00_3018;

#[derive(Default)]
pub struct BootMachine {
    pub ram: WiiRam,
    hid0: u32,
    hid2: u32,
    wpar: u32,
    hid4: u32,
    l2cr: u32,
    bat: [u32; 32],
    scratch: [u32; 4],
    quantization: [u32; 8],
    // MMCR0, PMC1, PMC2, SIA, MMCR1, PMC3, PMC4.
    performance: [u32; 7],
    clock: TimeBase,
    decrementer: Decrementer,
    interrupt_sources: u32,
    interrupt_mask: u32,
    processor: ProcessorInterface,
    gx: CommandProcessor,
    gx_commands: Option<GxCommands>,
    pixel: PixelEngine,
    ipc: Ipc,
    ios: Option<Ios>,
    memory_interface: MemoryInterface,
    dsp: DspControl,
    aram: Aram,
    audio: AudioInterface,
    audio_dma: AudioDma,
    exi: Exi,
    disc: DiscInterface,
    video: VideoInterface,
    serial: SerialInterface,
}

fn bat_slot(number: u16) -> Option<usize> {
    match number {
        528..=543 => Some(usize::from(number - 528)),
        560..=575 => Some(usize::from(number - 560) + 16),
        _ => None,
    }
}

struct TimeBase {
    started: Instant,
    guest_offset: u64,
    stepped_ticks: Option<u64>,
}

struct Decrementer {
    value: u32,
    written_at: u64,
    next_underflow: u64,
    pending: bool,
}

impl Default for Decrementer {
    fn default() -> Self {
        Self {
            value: u32::MAX,
            written_at: 0,
            next_underflow: 1 << 32,
            pending: false,
        }
    }
}

impl Decrementer {
    fn read(&self, now: u64) -> u32 {
        self.value
            .wrapping_sub(now.wrapping_sub(self.written_at) as u32)
    }

    fn write(&mut self, now: u64, value: u32) {
        self.update(now);
        let old = self.read(now);
        self.pending |= old & 0x8000_0000 == 0 && value & 0x8000_0000 != 0;
        self.value = value;
        self.written_at = now;
        self.next_underflow = u64::from(value) + 1;
    }

    fn update(&mut self, now: u64) {
        let elapsed = now.wrapping_sub(self.written_at);
        if elapsed >= self.next_underflow {
            self.pending = true;
            self.value = self.read(now);
            self.written_at = now;
            self.next_underflow = u64::from(self.value) + 1;
        }
    }

    fn take_interrupt(&mut self, now: u64) -> bool {
        self.update(now);
        std::mem::take(&mut self.pending)
    }
}

impl Default for TimeBase {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            guest_offset: 0,
            stepped_ticks: None,
        }
    }
}

impl TimeBase {
    fn ticks(elapsed: Duration) -> u64 {
        elapsed
            .as_secs()
            .wrapping_mul(TIME_BASE_HZ)
            .wrapping_add(u64::from(elapsed.subsec_nanos()) * TIME_BASE_HZ / 1_000_000_000)
    }

    fn guest_ticks(&self, host_ticks: u64) -> u64 {
        host_ticks.wrapping_add(self.guest_offset)
    }

    fn write_half(&mut self, host_ticks: u64, high: bool, value: u32) {
        let shift = if high { 32 } else { 0 };
        let mask = u64::from(u32::MAX) << shift;
        let updated = (self.guest_ticks(host_ticks) & !mask) | (u64::from(value) << shift);
        self.guest_offset = updated.wrapping_sub(host_ticks);
    }
}

impl BootMachine {
    /// Route CPU reads to RAM or the implemented Wii device registers.
    pub fn read(&mut self, address: u32, bytes: u8) -> Option<u32> {
        let physical = address & 0x3fff_ffff;
        if let Some(register) = CommandProcessor::register(physical) {
            return self.gx.read(register, bytes);
        }
        if let Some(register) = PixelEngine::offset(physical) {
            return self.pixel.read(register, bytes);
        }
        if let Some(register) = VideoInterface::offset(physical) {
            return self.video.read(register, bytes, self.host_time_base());
        }
        if (bytes, physical) == (2, DSP_CONTROL) {
            self.advance_audio_dma();
            return Some(u32::from(self.dsp.read(self.host_time_base())));
        }
        if let Some(value) = self.dsp.mailbox.read(physical, bytes, self.dsp.halted()) {
            return Some(value);
        }
        if let Some(register) = Aram::offset(physical) {
            return self.aram.read(register, bytes);
        }
        if (0x0c00_5030..=0x0c00_503a).contains(&physical) {
            self.advance_audio_dma();
            return self.audio_dma.read(physical, bytes);
        }
        if bytes == 4
            && let Some(register) = AudioInterface::register(physical)
        {
            return Some(self.audio.read(register, self.host_time_base()));
        }
        if bytes == 4
            && let Some(register) = Exi::address(physical)
        {
            return Some(self.exi.read(register));
        }
        if bytes == 4
            && let Some(register) = DiscInterface::register(physical)
        {
            return Some(self.disc.read(register));
        }
        if bytes == 4
            && let Some(register) = SerialInterface::offset(physical)
        {
            return Some(self.serial.read(register));
        }
        let word = match physical & !3 {
            PI_CAUSE => {
                Some(self.active_interrupt_sources(self.host_time_base()) | PI_RESET_BUTTON_UP)
            }
            PI_MASK => Some(self.interrupt_mask),
            register => self.processor.read_word(register),
        };
        let Some(value) = word else {
            if bytes == 4
                && let Some(value) = self.ipc.read(physical, self.disc.is_mounted())
            {
                return Some(value);
            }
            return self
                .memory_interface
                .read(physical, bytes)
                .or_else(|| self.ram.read(address, bytes));
        };
        match (bytes, physical & 3) {
            (4, 0) => Some(value),
            (2, 0) => Some(value >> 16),
            (2, 2) => Some(value & 0xffff),
            _ => None,
        }
    }

    pub fn write(&mut self, address: u32, bytes: u8, value: u32) -> bool {
        let physical = address & 0x3fff_ffff;
        if let Some(register) = CommandProcessor::register(physical) {
            let written = self.gx.write(register, bytes, value);
            if written {
                self.pump_graphics();
            }
            return written;
        }
        if let Some(register) = PixelEngine::offset(physical) {
            return self.pixel.write(register, bytes, value);
        }
        if CommandProcessor::is_pipe(physical) {
            return bytes <= 4 && self.write_graphics_pipe(bytes, u64::from(value));
        }
        if (0x0c00_5030..=0x0c00_503a).contains(&physical) {
            self.advance_audio_dma();
            return self
                .audio_dma
                .write(physical, bytes, value, self.host_time_base());
        }
        if self.dsp.mailbox.write(physical, bytes, value) {
            return true;
        }
        if let Some(register) = Aram::offset(physical) {
            let Some(completed) = self.aram.write(register, bytes, value, &mut self.ram) else {
                return false;
            };
            if completed {
                self.dsp.signal(DspInterrupt::AcceleratorDma);
            }
            return true;
        }
        if let Some(register) = VideoInterface::offset(physical) {
            return self
                .video
                .write(register, bytes, value, self.host_time_base());
        }
        if bytes == 4
            && let Some(register) = AudioInterface::register(physical)
        {
            self.advance_audio_dma();
            self.audio.write(register, value, self.host_time_base());
            return true;
        }
        if bytes == 4
            && let Some(register) = Exi::address(physical)
        {
            return self
                .exi
                .write(register, value, self.host_time_base(), &mut self.ram);
        }
        if bytes == 4
            && let Some(register) = DiscInterface::register(physical)
        {
            return self.disc.write(register, value, &mut self.ram);
        }
        if bytes == 4
            && let Some(register) = SerialInterface::offset(physical)
        {
            return self.serial.write(register, value);
        }
        match (bytes, physical) {
            (4, PI_CAUSE) => self.interrupt_sources &= !value,
            (4, PI_MASK) => self.interrupt_mask = value,
            (4, PI_FIFO_RESET) => {
                if value & 1 != 0 {
                    self.gx.reset_fifo();
                    if let Some(commands) = &mut self.gx_commands {
                        commands.reset_stream();
                    }
                }
            }
            (4, physical) if self.processor.write_word(physical, value) => {}
            (2, DSP_CONTROL) => {
                self.advance_audio_dma();
                if value as u16 & DSP_RESET != 0 {
                    self.audio_dma.reset();
                }
                self.dsp.write(value as u16, self.host_time_base());
            }
            (4, physical) if self.ipc.write(physical, value, &mut self.disc) => {
                if let Some(ios) = &mut self.ios {
                    ios.service(&mut self.ipc, &mut self.ram, &mut self.disc);
                }
            }
            (_, physical)
                if self
                    .memory_interface
                    .write(physical, bytes, value)
                    .is_some() => {}
            _ => return self.ram.write(address, bytes, value),
        }
        true
    }

    pub fn read_wide(&mut self, address: u32, bytes: u8) -> Option<u64> {
        if bytes <= 4 {
            self.read(address, bytes).map(u64::from)
        } else {
            self.ram.read_wide(address, bytes)
        }
    }

    pub fn write_wide(&mut self, address: u32, bytes: u8, value: u64) -> bool {
        if bytes <= 4 {
            self.write(address, bytes, value as u32)
        } else if CommandProcessor::is_pipe(address & 0x3fff_ffff) {
            self.write_graphics_pipe(bytes, value)
        } else {
            self.ram.write_wide(address, bytes, value)
        }
    }

    pub fn set_interrupt_sources(&mut self, sources: u32, active: bool) {
        let sources = sources & !PI_RESET_BUTTON_UP;
        if active {
            self.interrupt_sources |= sources;
        } else {
            self.interrupt_sources &= !sources;
        }
    }

    pub fn external_interrupt_pending(&mut self) -> bool {
        self.active_interrupt_sources(self.host_time_base()) & self.interrupt_mask != 0
    }

    pub fn take_decrementer_interrupt(&mut self) -> bool {
        self.decrementer.take_interrupt(self.host_time_base())
    }

    /// Return the pending PowerPC external or decrementer exception vector.
    /// External interrupts take priority and leave the decrementer latched.
    pub fn pending_interrupt_vector(&mut self) -> Option<u32> {
        self.pending_interrupt_vector_at(self.host_time_base())
    }

    fn pending_interrupt_vector_at(&mut self, now: u64) -> Option<u32> {
        if self.active_interrupt_sources(now) & self.interrupt_mask != 0 {
            Some(0x500)
        } else {
            self.decrementer.take_interrupt(now).then_some(0x900)
        }
    }

    fn advance_audio_dma(&mut self) {
        self.advance_audio_dma_at(None);
    }

    fn advance_audio_dma_at(&mut self, now: Option<u64>) {
        if (self.audio_dma.enabled() || self.audio_dma.has_start_interrupt())
            && self.audio_dma.advance(
                now.unwrap_or_else(|| self.host_time_base()),
                self.audio.dma_blocks_per_second(),
                &self.ram,
            )
        {
            self.dsp.signal(DspInterrupt::AudioDma);
        }
    }

    /// Take the next completed stereo PCM block from the DSP audio DMA.
    pub fn take_audio_pcm(&mut self) -> Option<AudioDmaBlock> {
        self.advance_audio_dma();
        self.take_buffered_audio_pcm()
    }

    /// Drain one completed block without sampling the clock or advancing DMA.
    pub fn take_buffered_audio_pcm(&mut self) -> Option<AudioDmaBlock> {
        self.audio_dma.pop_pcm()
    }

    fn active_interrupt_sources(&mut self, now: u64) -> u32 {
        self.advance_audio_dma_at(Some(now));
        let mut sources = self.interrupt_sources | self.pixel.interrupt_sources();
        if self.ipc.interrupt_pending() {
            sources |= PI_IPC;
        }
        if self.dsp.interrupt_pending() {
            sources |= PI_DSP;
        }
        if self.audio.interrupt_pending(now) {
            sources |= PI_AUDIO;
        }
        if self.exi.interrupt_pending() {
            sources |= PI_EXI;
        }
        if self.disc.interrupt_pending() {
            sources |= PI_DI;
        }
        if self.video.interrupt_pending(now) {
            sources |= PI_VIDEO;
        }
        if self.serial.interrupt_pending() {
            sources |= PI_SERIAL;
        }
        if self.gx.interrupt_pending() {
            sources |= PI_GX;
        }
        sources
    }

    pub fn signal_dsp_interrupt(&mut self, source: DspInterrupt) {
        self.dsp.signal(source);
    }

    /// Fetch the next GX FIFO burst while the command processor is enabled.
    pub fn take_gx_fifo_burst(&mut self) -> Option<[u8; 32]> {
        self.gx.take_burst(&mut self.ram)
    }

    /// Decode graphics setup in the boot probe until an operation needs a renderer.
    pub fn enable_headless_gx(&mut self) {
        self.gx_commands.get_or_insert_with(GxCommands::default);
        self.pump_graphics();
    }

    /// Attach a renderer before decoding draws from the guest FIFO.
    /// A stopped command stream must be reset before it can accept a renderer.
    pub fn install_gx_draw_sink(&mut self, sink: Box<dyn GxDrawSink>) -> bool {
        let commands = self.gx_commands.get_or_insert_with(GxCommands::default);
        if commands.error.is_some() {
            return false;
        }
        commands.set_draw_sink(sink);
        self.pump_graphics();
        true
    }

    pub fn gx_decode_error(&self) -> Option<GxDecodeError> {
        self.gx_commands
            .as_ref()
            .and_then(|commands| commands.error)
    }

    /// Summarize decoded draw packets and display copies when GX decoding is active.
    pub fn gx_activity(&self) -> Option<GxActivity> {
        self.gx_commands.as_ref().map(GxCommands::activity)
    }

    /// Most recent completed GX copy to a packed display buffer in guest RAM.
    pub fn latest_gx_display(&self) -> Option<DisplayBuffer> {
        self.gx_commands.as_ref()?.framebuffer.latest_display
    }

    /// Number of successful GX copies to a display buffer in this machine.
    pub fn gx_display_copies(&self) -> u64 {
        self.gx_commands
            .as_ref()
            .map_or(0, |commands| commands.framebuffer.display_copies)
    }

    /// Capture the current VI-selected display as tightly packed RGBA8.
    ///
    /// Returns the output dimensions and reuses the caller's allocation. This
    /// snapshots the VI registers for the whole image, including both fields
    /// of an ordinary interlaced mode. VI horizontal scaling, XFB horizontal
    /// offsets, and changes to the registers during scanout are pending.
    pub fn capture_vi_rgba(&self, rgba: &mut Vec<u8>) -> Option<(usize, usize)> {
        let (first, second) = self.video.display_fields()?;
        read_display_rgba(&self.ram, first, second, rgba)
    }

    /// Capture the most recent GX copy before the VI selects it for display.
    pub fn capture_gx_copy_rgba(&self, rgba: &mut Vec<u8>) -> Option<(usize, usize)> {
        read_display_rgba(&self.ram, self.latest_gx_display()?, None, rgba)
    }

    fn write_graphics_pipe(&mut self, bytes: u8, value: u64) -> bool {
        let written = self
            .gx
            .write_pipe(bytes, value, &mut self.processor, &mut self.ram);
        if written {
            self.pump_graphics();
        }
        written
    }

    fn pump_graphics(&mut self) {
        if let Some(commands) = &mut self.gx_commands {
            while commands.error.is_none()
                && let Some(burst) = self.gx.take_burst(&mut self.ram)
            {
                commands.push_burst(burst, &mut self.pixel, &mut self.ram);
            }
        }
    }

    /// The DSP ROM accepted a program upload and is waiting for the DSP core to run it.
    pub fn pending_dsp_upload(&self) -> Option<DspProgramUpload> {
        self.dsp.mailbox.pending_upload()
    }

    /// Load external big-endian DSP instruction and coefficient ROM images.
    /// Both files must validate before either image is replaced. The loaded pair
    /// is retained across DSP resets and uploads.
    pub fn load_dsp_roms(
        &mut self,
        irom: impl AsRef<Path>,
        coefficients: impl AsRef<Path>,
    ) -> io::Result<()> {
        let roms = DspRoms::open(irom.as_ref(), coefficients.as_ref())?;
        self.dsp.map_roms(roms);
        Ok(())
    }

    pub fn advance_dsp(&mut self, cycles: u8) {
        let monitor = if self.dsp.monitors_dma_writebacks() {
            let source = self.audio_dma.source_snapshot();
            source.latched.filter(|_| source.enabled).map(|buffer| {
                buffer.physical_address..buffer.physical_address.saturating_add(buffer.bytes())
            })
        } else {
            None
        };
        self.dsp.advance(&mut self.ram, cycles, monitor);
    }

    pub fn dsp_fault(&self) -> Option<DspFault> {
        self.dsp.fault
    }

    pub fn dsp_program_counter(&self) -> Option<u16> {
        self.dsp.program_counter()
    }

    /// Record bounded statistics on writes from the DSP into Wii RAM.
    pub fn enable_dsp_dma_writeback_report(&mut self) {
        self.dsp.enable_dma_writeback_report();
    }

    pub fn dsp_dma_writeback_report(&self) -> Option<&DspDmaWritebackReport> {
        self.dsp.dma_writeback_report()
    }

    pub fn audio_dma_source_snapshot(&self) -> AudioDmaSourceSnapshot {
        self.audio_dma.source_snapshot()
    }

    /// Install locally provided, encoded fonts for the Wii firmware's EXI address ranges.
    pub fn install_exi_fonts(&mut self, japanese: Vec<u8>, western: Vec<u8>) -> bool {
        self.exi.install_fonts(japanese, western)
    }

    /// Drain the most recent guest debug UART bytes received over EXI.
    pub fn take_debug_uart_output(&mut self) -> Vec<u8> {
        self.exi.take_uart_output()
    }

    /// Attach a local read-only WIIRDISC image to the disc interface.
    pub fn mount_disc(&mut self, path: impl AsRef<std::path::Path>) -> std::io::Result<()> {
        self.disc.mount(crate::Disc::open(path)?);
        if let Some(ios) = &mut self.ios {
            ios.clear_save_directory();
        }
        Ok(())
    }

    /// Use an existing host directory for this mounted title's virtual NAND data.
    pub fn set_save_directory(
        &mut self,
        directory: impl AsRef<std::path::Path>,
    ) -> Result<(), crate::SaveError> {
        let title_id = self.disc.title_id().ok_or(crate::SaveError::NotFound)?;
        self.ios
            .get_or_insert_with(Ios::default)
            .set_save_directory(directory.as_ref(), title_id)
    }

    /// Initialize the Wii firmware state for the currently mounted title.
    pub fn initialize_disc_boot(&mut self) -> std::io::Result<()> {
        let firmware = self.disc.boot_firmware()?;
        initialize_firmware(
            &mut RustFirmware {
                machine: self,
                region: firmware.header[3],
            },
            &firmware.header,
            &firmware.table,
            firmware.ios,
        )
    }

    /// Add the arguments from a launcher's OSExec call when starting its secondary DOL.
    pub fn install_disc_boot_arguments(
        &mut self,
        dol: &crate::loader::Dol<'_>,
        arguments: &[&str],
    ) -> std::io::Result<()> {
        if arguments.is_empty() {
            return Ok(());
        }
        let mut info = [0; crate::loader::WII_BI2_SIZE];
        if !self
            .disc
            .read_data(false, crate::loader::DISC_HEADER as u64, &mut info)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Wii disc boot information is unavailable",
            ));
        }
        crate::loader::install_exec_arguments(&mut self.ram, dol, info, arguments)
    }

    /// Set or disconnect a GameCube controller report for one of the four SI ports.
    pub fn set_controller_report(&mut self, port: usize, report: Option<[u8; 8]>) -> bool {
        self.serial.update_report(port, report)
    }

    /// Configure a virtual Wii Remote in one of four zero-based slots.
    ///
    /// Built-in IOS projects enabled slots into SYSCONF and offers them when
    /// Bluetooth page scan is enabled. Input reports are handled separately.
    /// Returns false for an invalid slot or a full Bluetooth event queue.
    pub fn set_wii_remote_enabled(&mut self, slot: usize, enabled: bool) -> bool {
        if slot >= crate::wii_remote_identity::REMOTE_SLOTS {
            return false;
        }
        if !enabled && self.ios.is_none() {
            return true;
        }
        self.ios
            .get_or_insert_with(Ios::default)
            .set_wii_remote_enabled(slot, enabled, &mut self.ipc, &mut self.ram)
    }

    /// Replace the latest host sample for an explicitly enabled remote.
    pub fn set_wii_remote_sample(
        &mut self,
        slot: usize,
        sample: crate::wii_remote_reports::RemoteSample,
    ) -> bool {
        self.ios
            .as_mut()
            .is_some_and(|ios| ios.set_wii_remote_sample(slot, sample))
    }

    /// Advance virtual Wii Remote input at a host service boundary.
    pub fn poll_wii_remotes(&mut self) {
        if self.ios.as_ref().is_some_and(Ios::has_active_wii_remotes) {
            self.poll_wii_remotes_at(self.host_time_base());
        }
    }

    pub(crate) fn poll_wii_remotes_at(&mut self, now: u64) {
        if let Some(ios) = &mut self.ios {
            ios.poll_wii_remotes(now, &mut self.ipc, &mut self.ram);
        }
    }

    /// Returns a bounded snapshot of guest Bluetooth and HID activity.
    pub fn wii_bluetooth_diagnostics(&self) -> WiiBluetoothDiagnostics {
        self.ios
            .as_ref()
            .map(Ios::wii_bluetooth_diagnostics)
            .unwrap_or_default()
    }

    /// Transfer ownership of a pending shared-memory request to the IOS host.
    pub fn take_ipc_request(&mut self) -> Option<u32> {
        self.ipc.take_request()
    }

    /// Use the built-in Rust services to handle IPC requests.
    pub fn enable_ios(&mut self) {
        self.ios.get_or_insert_with(Ios::default);
    }

    /// Publish the request address after IOS has written its result into RAM.
    pub fn queue_ipc_reply(&mut self, address: u32) {
        self.ipc.queue_reply(address);
    }

    /// Monotonic Wii ticks for device timing, independent of guest writes.
    /// A probe can drive this clock from its instruction count.
    pub fn host_time_base(&self) -> u64 {
        self.clock
            .stepped_ticks
            .unwrap_or_else(|| TimeBase::ticks(self.clock.started.elapsed()))
    }

    /// Use an explicit device clock, in Wii time-base ticks, for a repeatable probe.
    /// Set zero before initializing the machine, then advance it between instructions.
    pub fn set_probe_time_base(&mut self, ticks: u64) {
        let previous = self.clock.stepped_ticks.get_or_insert(ticks);
        *previous = (*previous).max(ticks);
    }

    /// Values without a model return None so the CPU can stop at that instruction.
    pub fn read_spr(&self, number: u16) -> Option<u32> {
        match number {
            DEC => Some(self.decrementer.read(self.host_time_base())),
            TBL_READ => Some(self.clock.guest_ticks(self.host_time_base()) as u32),
            TBU_READ => Some((self.clock.guest_ticks(self.host_time_base()) >> 32) as u32),
            SPRG0..=SPRG3 => Some(self.scratch[usize::from(number - SPRG0)]),
            HID0 => Some(self.hid0),
            HID2 => Some(self.hid2),
            WPAR => Some(self.wpar | u32::from(self.gx.gather_pending())),
            HID4 => Some(self.hid4),
            L2CR => Some(self.l2cr),
            936..=942 => Some(self.performance[usize::from(number - 936)]),
            952..=958 => Some(self.performance[usize::from(number - 952)]),
            GQR0..=GQR7 => Some(self.quantization[usize::from(number - GQR0)]),
            _ => bat_slot(number).map(|slot| self.bat[slot]),
        }
    }

    /// Handle the time-base write aliases and boot-machine configuration registers.
    pub fn write_spr(&mut self, number: u16, value: u32) -> bool {
        match number {
            DEC => self.decrementer.write(self.host_time_base(), value),
            TBL_WRITE | TBU_WRITE => {
                self.clock
                    .write_half(self.host_time_base(), number == TBU_WRITE, value);
            }
            SPRG0..=SPRG3 => self.scratch[usize::from(number - SPRG0)] = value,
            HID0 => self.hid0 = value,
            HID2 => self.hid2 = value,
            WPAR => {
                self.wpar = value & !31;
                self.gx.reset_gather_pipe();
            }
            HID4 => self.hid4 = value,
            // RAM is coherent in the boot machine, so invalidation completes
            // immediately and the read-only busy bit stays clear.
            L2CR => self.l2cr = value & !L2_INVALIDATE_IN_PROGRESS,
            952..=954 | 956..=958 => self.performance[usize::from(number - 952)] = value,
            GQR0..=GQR7 => self.quantization[usize::from(number - GQR0)] = value,
            _ => {
                let Some(slot) = bat_slot(number) else {
                    return false;
                };
                // Guests can initialize BAT registers before the fixed boot
                // mappings are replaced with a full translation model.
                self.bat[slot] = value;
            }
        }
        true
    }

    pub fn zero_cache_block(&mut self, address: u32, locked: bool) -> bool {
        if locked {
            let physical = address & 0x3fff_ffff;
            if self.hid2 & HID2_LOCKED_CACHE_ENABLE == 0
                || !(LOCKED_CACHE..LOCKED_CACHE + LOCKED_CACHE_SIZE).contains(&physical)
            {
                return false;
            }
        }
        self.ram.zero_cache_block(address)
    }
}

struct RustFirmware<'a> {
    machine: &'a mut BootMachine,
    region: u8,
}

impl FirmwareMemory for RustFirmware<'_> {
    fn copy(&mut self, address: u32, data: &[u8]) {
        if !data.is_empty() {
            self.machine.ram.copy(address, data);
        }
    }

    fn word(&mut self, address: u32, value: u32) {
        assert!(self.machine.ram.write(address, 4, value));
    }

    fn hardware(&mut self, address: u32, value: u32, bytes: u32) {
        assert!(self.machine.write(address, bytes as u8, value));
    }

    fn settings_raw(&mut self, out: &mut [u8; 0x100]) -> bool {
        *out = crate::sysconf::console_settings(self.region);
        true
    }

    fn pal_video(&mut self, region: u8) -> bool {
        !matches!(region, b'E' | b'J' | b'K' | b'W')
    }

    fn ios_revision(&mut self) -> u32 {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disc_firmware_copies_console_settings_into_low_memory() {
        let mut machine = BootMachine::default();
        for region in [b'P', b'E'] {
            let mut header = [0u8; 0x20];
            header[3] = region;
            assert!(machine.ram.write(0x8000_00f4, 4, 0x817f_3920));
            initialize_firmware(
                &mut RustFirmware {
                    machine: &mut machine,
                    region,
                },
                &header,
                &[],
                56,
            )
            .unwrap();
            assert_eq!(
                machine.ram.read(0x8000_00f4, 4),
                Some(0),
                "a fresh disc boot must discard a prior OSExec argument pointer",
            );
            assert_eq!(
                machine
                    .ram
                    .read_bytes(0x8000_3800, crate::sysconf::CONSOLE_SETTINGS_SIZE),
                Some(crate::sysconf::console_settings(region).as_slice()),
            );
        }
    }

    #[test]
    fn gx_fifo_raises_pixel_interrupts_only_for_completed_commands() {
        let mut machine = BootMachine::default();
        let cp = 0xcc00_0000;
        let pe = 0xcc00_1000;
        let pi = 0xcc00_3000;
        let pipe = 0xcc00_8000;
        machine.enable_headless_gx();
        for (register, value) in [(0x0c, 0x1000), (0x10, 0x1020), (0x14, 0x1000)] {
            assert!(machine.write(pi + register, 4, value));
        }
        for (register, value) in [
            (0x20, 0x1000),
            (0x24, 0x1020),
            (0x34, 0x1000),
            (0x38, 0x1000),
        ] {
            assert!(machine.write(cp + register, 2, value));
        }
        assert!(machine.write(pi + 4, 4, 0x600));
        assert!(machine.write(cp + 2, 2, 0x11));

        let mut first = [0_u8; 32];
        first[..5].copy_from_slice(&[0x61, 0x47, 0x00, 0x12, 0x34]);
        first[29..].copy_from_slice(&[0x61, 0x48, 0x00]);
        for byte in first {
            assert!(machine.write(pipe, 1, u32::from(byte)));
        }
        assert_eq!(machine.read(pe + 0x0e, 2), Some(0x1234));
        assert!(machine.write(pe + 0x0a, 2, 3));
        assert!(!machine.external_interrupt_pending());
        assert!(machine.write(pe + 0x0a, 2, 0));

        let mut second = [0_u8; 32];
        second[..7].copy_from_slice(&[0x56, 0x78, 0x61, 0x45, 0x00, 0x00, 0x02]);
        for byte in second {
            assert!(machine.write(pipe, 1, u32::from(byte)));
        }
        assert_eq!(machine.read(pe + 0x0e, 2), Some(0x5678));
        assert!(!machine.external_interrupt_pending());
        assert!(machine.write(pe + 0x0a, 2, 3));
        assert_eq!(machine.read(pi, 4), Some(PI_RESET_BUTTON_UP | 0x600));
        assert!(machine.external_interrupt_pending());
        assert!(machine.write(pe + 0x0a, 2, 7));
        assert_eq!(machine.read(pe + 0x0a, 2), Some(3));
        assert_eq!(machine.read(pi, 4), Some(PI_RESET_BUTTON_UP | 0x400));
        assert!(machine.write(pe + 0x0a, 2, 11));
        assert!(!machine.external_interrupt_pending());
    }

    #[test]
    fn gx_gather_pipe_transfers_two_bursts_and_wraps_the_linked_fifo() {
        let mut machine = BootMachine::default();
        let cp = 0xcc00_0000;
        let pi = 0xcc00_3000;
        let pipe = 0xcc00_8000;
        for (register, value) in [(0x0c, 0x1000), (0x10, 0x1020), (0x14, 0x1000)] {
            assert!(machine.write(pi + register, 4, value));
        }
        for (register, value) in [
            (0x20, 0x1000),
            (0x24, 0x1020),
            (0x28, 64),
            (0x34, 0x1000),
            (0x38, 0x1000),
        ] {
            assert!(machine.write(cp + register, 2, value));
        }
        assert!(machine.write(pi + 4, 4, 1 << 11));
        assert!(machine.write(cp + 2, 2, 0x15));
        assert!(machine.write(pipe, 1, 0xaa));
        assert_eq!(machine.read_spr(921), Some(1));
        assert!(machine.write_spr(921, 0x0c00_8000));
        assert_eq!(machine.read_spr(921), Some(0x0c00_8000));

        for word in [0x0123_4567_89ab_cdefu64, 0xffee_ddcc_bbaa_9988] {
            for _ in 0..4 {
                assert!(machine.write_wide(pipe, 8, word));
            }
        }
        assert_eq!(machine.read(pi + 0x14, 4), Some(0x1000));
        assert_eq!(machine.read(cp + 0x30, 2), Some(64));
        assert!(machine.external_interrupt_pending());
        assert_eq!(
            machine.take_gx_fifo_burst(),
            Some(
                0x0123_4567_89ab_cdefu64
                    .to_be_bytes()
                    .repeat(4)
                    .try_into()
                    .unwrap()
            )
        );
        assert_eq!(machine.read(cp + 0x38, 2), Some(0x1020));
        assert!(machine.write(cp + 0x3c, 2, 0x1020));
        assert!(machine.write(cp + 2, 2, 0x33));
        assert_eq!(machine.read(cp, 2), Some(0x1d));
        assert!(machine.take_gx_fifo_burst().is_none());
        assert!(machine.write(cp + 2, 2, 0x15));
        assert_eq!(
            machine.take_gx_fifo_burst(),
            Some(
                0xffee_ddcc_bbaa_9988u64
                    .to_be_bytes()
                    .repeat(4)
                    .try_into()
                    .unwrap()
            )
        );
        assert_eq!(machine.read(cp + 0x38, 2), Some(0x1000));
        assert!(machine.write(cp + 4, 2, 1));
        assert!(!machine.external_interrupt_pending());
        assert_eq!(machine.read(cp, 2), Some(0x0c));
    }

    #[test]
    fn exception_scratch_registers_are_independent() {
        let mut machine = BootMachine::default();
        for register in 272..=275 {
            assert!(machine.write_spr(register, u32::from(register) * 3));
        }
        for register in 272..=275 {
            assert_eq!(machine.read_spr(register), Some(u32::from(register) * 3));
        }
        assert!(!machine.write_spr(276, 0));
    }

    #[test]
    fn dsp_reads_boot_and_init_mail_and_records_rom_upload() {
        let mut machine = BootMachine::default();
        let to_dsp = 0xcc00_5000;
        let from_dsp = to_dsp + 4;
        let control = to_dsp + 0xa;

        assert_eq!(machine.read(from_dsp, 4), Some(0));
        assert!(machine.write(control, 2, 0x0800));
        assert_eq!(machine.read(from_dsp, 2), Some(0x8071));
        assert_eq!(machine.read(from_dsp, 2), Some(0x8071));
        assert_eq!(machine.read(from_dsp + 2, 2), Some(0xfeed));
        assert_eq!(machine.read(from_dsp, 2), Some(0x0071));
        assert!(machine.write(control, 2, 0));
        assert!(machine.write(from_dsp, 4, 0xffff_ffff));
        assert_eq!(machine.read(from_dsp, 4), Some(0x8054_4348));
        assert_eq!(machine.read(from_dsp, 4), Some(0x0054_4348));
        assert!(machine.write(control, 2, 0x0801));
        assert_eq!(machine.read(from_dsp, 4), Some(0x8071_feed));

        assert!(machine.write(to_dsp, 2, 0x80f3));
        assert!(machine.write(to_dsp + 2, 2, 0xa001));
        assert_eq!(machine.read(to_dsp, 4), Some(0x00f3_a001));
        for mail in [
            0x8000_4000,
            0x80f3_a002,
            0x0040,
            0x80f3_c002,
            0x0100,
            0x80f3_d001,
            0x0104,
        ] {
            assert!(machine.write(to_dsp, 4, mail));
        }
        assert_eq!(
            machine.pending_dsp_upload(),
            Some(DspProgramUpload {
                source: 0x8000_4000,
                length: 0x40,
                destination: 0x100,
                entry: 0x104,
            })
        );
        assert!(machine.write(to_dsp, 4, 0x0123_4567));
        assert_eq!(machine.read(to_dsp, 4), Some(0x8123_4567));
        assert!(machine.write(control, 2, 0x0801));
        assert_eq!(machine.pending_dsp_upload(), None);
        assert_eq!(machine.read(from_dsp, 4), Some(0x8071_feed));
    }

    #[test]
    fn executes_uploaded_dsp_code_and_delivers_its_mail_interrupt() {
        let mut machine = BootMachine::default();
        let to_dsp = 0xcc00_5000;
        let from_dsp = to_dsp + 4;
        let control = to_dsp + 0xa;
        assert!(machine.write(PI_MASK, 4, PI_DSP));
        assert!(machine.write(control, 2, 0x0900));
        assert_eq!(machine.read(from_dsp, 4), Some(0x8071_feed));

        let source = 0x8000_4000;
        let program: [u16; 14] = [
            0x0092, 0x00ff, // LRI CR, 0xff
            0x16fc, 0x1234, // SI DMBH, 0x1234
            0x16fd, 0x5678, // SI DMBL, 0x5678
            0x16fb, 0x0001, // SI DIRQ, 1
            0x22ff, // LRS AX0.H, CMBL (consume the CPU mail)
            0x1fda, // MRR AC0.M, AX0.H
            0x2efd, // SRS DMBL, AC0.M
            0x16fb, 0x0001, // SI DIRQ, 1
            0x0021, // HALT
        ];
        for (index, word) in program.into_iter().enumerate() {
            assert!(
                machine
                    .ram
                    .write(source + index as u32 * 2, 2, u32::from(word))
            );
        }
        for mail in [
            0x80f3_a001,
            source,
            0x80f3_a002,
            28,
            0x80f3_c002,
            0x0100,
            0x80f3_d001,
            0x0100,
        ] {
            assert!(machine.write(to_dsp, 4, mail));
        }
        assert_eq!(machine.read(from_dsp, 4).unwrap() >> 31, 0);
        machine.advance_dsp(4);
        assert!(machine.external_interrupt_pending());
        assert_eq!(machine.read(from_dsp, 4), Some(0x9234_5678));
        assert!(machine.write(control, 2, 0x0980));
        assert!(!machine.external_interrupt_pending());
        assert!(machine.write(to_dsp, 4, 0x0123_cafe));
        machine.advance_dsp(8);
        assert_eq!(machine.read(to_dsp, 4), Some(0x0123_cafe));
        assert_eq!(machine.read(from_dsp, 4), Some(0x9234_cafe));
        assert!(machine.external_interrupt_pending());
        assert_eq!(machine.dsp_program_counter(), Some(0x10d));
        assert_eq!(machine.dsp_fault(), None);
    }

    #[test]
    fn dsp_rom_pair_feeds_guest_code_and_survives_reset_and_failed_replacement() {
        let directory = crate::nand_save::tests::TestDirectory::new();
        let instructions_path = directory.path().join("dsp_rom.bin");
        let coefficients_path = directory.path().join("dsp_coef.bin");
        let mut instructions = [0_u8; 0x2000];
        let mut coefficients = [0_u8; 0x1000];
        let rom_function = [
            0x0092_u16, 0x00ff, // LRI CR, 0xff.
            0x00de, 0x1801, // LR AC0.M, mirrored DROM word 1.
            0x16fc, 0x5321, // SI DMBH, 0x5321.
            0x2efd, // SRS DMBL, AC0.M.
            0x02df, // RET to IRAM.
        ];
        for (slot, word) in instructions[0x03f2..].chunks_exact_mut(2).zip(rom_function) {
            slot.copy_from_slice(&word.to_be_bytes());
        }
        coefficients[2..4].copy_from_slice(&0xbeef_u16.to_be_bytes());
        std::fs::write(&instructions_path, instructions).unwrap();
        std::fs::write(&coefficients_path, coefficients).unwrap();
        let mut machine = BootMachine::default();
        machine
            .load_dsp_roms(&instructions_path, &coefficients_path)
            .unwrap();

        let source = 0x8000_4000;
        assert!(machine.ram.write(source, 4, 0x02bf_81f9)); // CALL IROM.
        assert!(machine.ram.write(source + 4, 2, 0x0021)); // HALT after return.
        let to_dsp = 0xcc00_5000;
        let control = to_dsp + 0xa;
        let run_upload = |machine: &mut BootMachine| {
            assert!(machine.write(control, 2, 0x0801));
            assert_eq!(machine.read(to_dsp + 4, 4), Some(0x8071_feed));
            for mail in [
                0x80f3_a001,
                source,
                0x80f3_a002,
                6,
                0x80f3_c002,
                0x0100,
                0x80f3_d001,
                0x0100,
            ] {
                assert!(machine.write(to_dsp, 4, mail));
            }
            machine.advance_dsp(16);
            assert_eq!(machine.dsp_fault(), None);
            assert_eq!(machine.dsp_program_counter(), Some(0x0102));
            assert_eq!(machine.read(to_dsp + 4, 4), Some(0xd321_beef));
        };
        run_upload(&mut machine);

        std::fs::write(&instructions_path, [0_u8; 0x2001]).unwrap();
        let oversize = machine
            .load_dsp_roms(&instructions_path, &coefficients_path)
            .unwrap_err();
        assert_eq!(oversize.kind(), io::ErrorKind::InvalidData);
        assert!(oversize.to_string().contains("8192 bytes"));
        std::fs::write(&instructions_path, [0_u8; 0x2000]).unwrap();
        std::fs::write(&coefficients_path, [0_u8; 0x0fff]).unwrap();
        let short = machine
            .load_dsp_roms(&instructions_path, &coefficients_path)
            .unwrap_err();
        assert_eq!(short.kind(), io::ErrorKind::InvalidData);
        assert!(short.to_string().contains("4096 bytes"));
        run_upload(&mut machine);
    }

    #[test]
    fn dsp_computed_stereo_reaches_audio_dma_through_wii_ram() {
        let mut machine = BootMachine::default();
        machine.enable_dsp_dma_writeback_report();
        let to_dsp = 0xcc00_5000;
        let program_source = 0x8000_4000;
        let entry = 0x0100;
        let audio_source = 0x1000_2000; // An aligned block in MEM2.
        let mut program = vec![
            0x0080, 0x02e0, // LRI AR0, DSP stereo buffer.
            0x8a00, 0x8c00, 0x8e00, // M2, CLR15, SET16.
            0x0099, 0x4000, // LRI AX1.L, +0x4000.
            0x009a, 0x4000, // LRI AX0.H, +0x4000.
            0xb000, 0x6e00, // MULX AX0.H, AX1.L; MOVP AC0. AC0.M is +8192.
            0x009a, 0xc000, // LRI AX0.H, -0x4000.
            0xb000, 0x6f00, // MULX AX0.H, AX1.L; MOVP AC1. AC1.M is -8192.
        ];
        for _ in 0..8 {
            program.extend([0x1b1e, 0x1b1f]); // Store AC0.M then AC1.M (right, left).
        }
        program.extend([
            0x16cd,
            0x02e0, // DSP DMA source in data RAM.
            0x16ce,
            (audio_source >> 16) as u16,
            0x16cf,
            audio_source as u16,
            0x16c9,
            1, // DSP data RAM to Wii RAM.
            0x16cb,
            32,     // Start transfer of one stereo block.
            0x0021, // HALT.
        ]);

        assert!(machine.write(to_dsp + 0xa, 2, 0x0900));
        for (index, word) in program.iter().enumerate() {
            assert!(machine.write(program_source + index as u32 * 2, 2, u32::from(*word)));
        }
        for mail in [
            0x80f3_a001,
            program_source,
            0x80f3_a002,
            program.len() as u32 * 2,
            0x80f3_c002,
            u32::from(entry),
            0x80f3_d001,
            u32::from(entry),
        ] {
            assert!(machine.write(to_dsp, 4, mail));
        }
        assert_eq!(machine.ram.read(audio_source, 4), Some(0));
        assert!(machine.audio_dma.write(0x0c00_5030, 4, audio_source, 0));
        assert!(machine.audio_dma.write(0x0c00_5036, 2, 0x8001, 0));
        machine.advance_dsp(64);
        assert_eq!(machine.dsp_fault(), None);
        assert_eq!(
            machine.dsp_program_counter(),
            Some(entry + program.len() as u16 - 1)
        );
        for index in 0..8 {
            assert_eq!(
                machine.ram.read(audio_source + index * 4, 4),
                Some(0x2000_e000)
            );
        }
        let report = machine.dsp_dma_writeback_report().unwrap();
        assert_eq!(
            (
                report.total_transfers,
                report.total_bytes,
                report.total_nonzero_words
            ),
            (1, 32, 16)
        );
        assert_eq!(
            (
                report.overlap_transfers,
                report.overlap_bytes,
                report.overlap_nonzero_words
            ),
            (1, 32, 16)
        );
        let writeback = *report.recent().next().unwrap();

        for (control, blocks_per_second, sample_rate_hz) in
            [(0x40, 4_000, 32_000), (0, 6_000, 48_000)]
        {
            let start = 100_000;
            let block_ticks = TIME_BASE_HZ.div_ceil(blocks_per_second);
            // Inject ticks using the existing device seams so the test never
            // waits on host time. The public audio_handoff test covers MMIO routing.
            machine.audio_dma.reset();
            machine.audio.write(0x0c00_6c00, control, start);
            assert!(machine.audio_dma.write(0x0c00_5030, 4, audio_source, start));
            assert!(machine.audio_dma.write(0x0c00_5036, 2, 0x8001, start));
            let latched = machine.audio_dma_source_snapshot().latched.unwrap();
            assert!(writeback.overlaps(latched.physical_address, latched.bytes()));
            machine.advance_audio_dma_at(Some(start + block_ticks - 1));
            assert_eq!(machine.take_buffered_audio_pcm(), None);
            machine.advance_audio_dma_at(Some(start + block_ticks));
            let block = machine.take_buffered_audio_pcm().unwrap();
            assert_eq!(block.sample_rate_hz, sample_rate_hz);
            assert_eq!(block.frames, [[-8192, 8192]; 8]);
            assert_eq!(machine.take_buffered_audio_pcm(), None);
        }
    }

    #[test]
    fn aram_dma_copies_between_memory_banks_and_signals_completion() {
        let mut machine = BootMachine::default();
        let dsp = 0xcc00_5000;
        assert_eq!(machine.read(dsp + 0x16, 2), Some(1));
        assert!(machine.write(dsp + 0x12, 2, 0x9999));
        assert_eq!(machine.read(dsp + 0x12, 2), Some(0x19));
        assert!(machine.write(PI_MASK, 4, PI_DSP));
        assert!(machine.write(dsp + 0x0a, 2, 0x0844));
        assert!(machine.ram.write(0x8000_1000, 4, 0x1234_5678));
        assert!(machine.write(dsp + 0x20, 4, 0x101f));
        assert!(machine.write(dsp + 0x24, 4, 0x201f));
        assert!(machine.write(dsp + 0x28, 2, 0));
        assert!(!machine.external_interrupt_pending());
        assert!(machine.write(dsp + 0x2a, 2, 0x3f));
        assert_eq!(machine.ram.read(0x9000_2000, 4), Some(0x1234_5678));
        assert_eq!(machine.read(dsp + 0x20, 4), Some(0x1020));
        assert_eq!(machine.read(dsp + 0x28, 4), Some(0));
        assert!(machine.external_interrupt_pending());
        assert!(machine.write(dsp + 0x0a, 2, 0x0864));
        assert!(!machine.external_interrupt_pending());

        assert!(machine.write(dsp + 0x20, 4, 0x3000));
        assert!(machine.write(dsp + 0x24, 4, 0x2000));
        assert!(machine.write(dsp + 0x28, 4, 0x8000_0020));
        assert_eq!(machine.ram.read(0x8000_3000, 4), Some(0x1234_5678));
        assert_eq!(machine.read(dsp + 0x28, 4), Some(0x8000_0000));
        assert!(machine.write(dsp + 0x0a, 2, 0x0864));
        assert!(machine.write(dsp + 0x20, 4, 0x017f_ffe0));
        assert!(machine.write(dsp + 0x24, 4, 0x2000));
        assert!(!machine.write(dsp + 0x28, 4, 0x8000_0040));
        assert_eq!(machine.read(dsp + 0x20, 4), Some(0x017f_ffe0));
        assert_eq!(machine.ram.read(0x817f_ffe0, 4), Some(0));
        assert!(!machine.external_interrupt_pending());
    }

    #[test]
    fn hollywood_startup_registers_accept_initialization_through_both_mirrors() {
        let mut machine = BootMachine::default();
        for offset in [0x180, 0x1cc, 0x1d0] {
            assert!(machine.write(0xcd80_0000 + offset, 4, u32::MAX));
            assert_eq!(machine.read(0xcd00_0000 + offset, 4), Some(0));
        }
        assert_eq!(machine.read(0xcd80_0184, 4), None);
    }

    #[test]
    fn serial_interface_reports_empty_ports_and_transfers_attached_controller_data() {
        let mut machine = BootMachine::default();
        let si = 0xcd00_6400;
        assert!(machine.write(PI_MASK, 4, PI_SERIAL));
        assert!(machine.write(si + 0x34, 4, 0x4000_0305));
        assert_eq!(machine.read(si + 0x34, 4), Some(0xe000_0304));
        assert_eq!(machine.read(si + 0x38, 4), Some(0x0000_0800));
        assert!(machine.external_interrupt_pending());
        assert!(machine.write(si + 0x38, 4, 0x0000_0800));
        assert!(machine.write(si + 0x34, 4, 0xc000_0000));
        assert!(!machine.external_interrupt_pending());

        let report = [0x01, 0x02, 0x80, 0x81, 0x82, 0x83, 5, 6];
        assert!(machine.set_controller_report(2, Some(report)));
        assert!(!machine.set_controller_report(4, Some(report)));
        assert!(machine.write(si + 0x80, 4, 0));
        assert!(machine.write(si + 0x34, 4, 0x4000_0305));
        assert_eq!(machine.read(0xcc00_6480, 4), Some(0x0900_0000));
        assert!(machine.write(si + 0x80, 4, 0x4000_0000));
        assert!(machine.write(si + 0x34, 4, 0xc000_0805));
        assert_eq!(machine.read(si + 0x80, 4), Some(0x0102_8081));
        assert_eq!(machine.read(si + 0x84, 4), Some(0x8283_0506));
        assert!(machine.write(si + 0x34, 4, 0x8800_0000));
        assert!(machine.write(si + 0x30, 4, 0x20));
        assert_eq!(machine.read(si + 0x30, 4), Some(0x20));
        assert!(machine.set_controller_report(2, Some(report)));
        assert!(machine.external_interrupt_pending());
        assert_eq!(machine.read(si + 0x1c, 4), Some(0x0102_8081));
        assert!(!machine.external_interrupt_pending());
        assert!(machine.set_controller_report(2, None));
    }

    #[test]
    fn video_registers_are_accessible_through_the_machine_bus() {
        let mut machine = BootMachine::default();
        assert!(machine.write(0xcc00_206c, 2, 1));
        assert_eq!(machine.read(0xcd00_206c, 4), Some(0x0001_0001));
        assert_eq!(machine.read(0xcc00_206d, 1), Some(1));
        assert!(machine.write(0xcc00_2004, 4, 0x1234_01ad));
        assert_eq!(machine.read(0xcc00_2006, 2), Some(429));
        assert!(!machine.write(0xcc00_2005, 2, 0));
        assert_eq!(machine.read(0xcc00_2004, 4), Some(0x1234_01ad));
    }

    #[test]
    fn vi_scanout_reads_selected_ram_and_interleaves_fields_in_display_order() {
        let mut machine = BootMachine::default();
        let vi = 0xcc00_2000;
        for pair in 0..8 {
            assert!(machine.ram.write(0x1000_2000 + pair * 4, 4, 0x1080_1080));
            assert!(machine.ram.write(0x1000_2040 + pair * 4, 4, 0xeb80_eb80));
        }
        assert!(machine.write(vi, 2, 0x11)); // One active line, one equalization pulse.
        assert!(machine.write(vi + 0x48, 2, 0x0101)); // 16 pixels per row, 32-byte stride.
        assert!(machine.write(vi + 0x1c, 4, 0x1080_0100));
        assert!(machine.write(vi + 0x24, 4, 0x0080_0102));
        assert!(machine.write(vi + 2, 2, 5)); // Enabled, top only.
        let mut rgba = Vec::new();
        assert_eq!(machine.capture_vi_rgba(&mut rgba), Some((16, 1)));
        assert_eq!(rgba, [0, 0, 0, 255].repeat(16));
        assert_eq!(machine.capture_gx_copy_rgba(&mut rgba), None);

        assert!(machine.write(vi + 0x0c, 4, 1)); // Odd field begins a half-line later.
        assert!(machine.write(vi + 2, 2, 1));
        assert_eq!(machine.capture_vi_rgba(&mut rgba), Some((16, 2)));
        assert_eq!(rgba[..64], [255; 64]);
        assert_eq!(rgba[64..], [0, 0, 0, 255].repeat(16));

        assert!(machine.write(vi + 2, 2, 0));
        assert_eq!(machine.capture_vi_rgba(&mut rgba), None);
        assert_eq!(rgba.len(), 128);
    }

    #[test]
    fn exi_uart_accepts_wii_initialization_and_serial_output() {
        let mut machine = BootMachine::default();
        let status = 0xcd00_6800;
        let control = status + 12;
        let data = status + 16;
        for (command, payload) in [
            (0xb000_0000, 0xf200_0000),
            (0xb000_0000, 0xf300_0000),
            (0xb000_0100, 0x6869_0d00),
            (0xa001_0000, 0x2e00_0000),
        ] {
            assert!(machine.write(status, 4, 0));
            assert!(machine.write(status, 4, 0x140));
            assert!(machine.write(data, 4, command));
            assert!(machine.write(control, 4, 0x35));
            assert!(machine.write(data, 4, payload));
            assert!(machine.write(control, 4, 0x35));
        }
        assert_eq!(machine.take_debug_uart_output(), b"hi\r.");
        assert!(machine.take_debug_uart_output().is_empty());
    }

    #[test]
    fn disc_interface_routes_inquiry_dma_and_reports_drive_errors() {
        let mut machine = BootMachine::default();
        let di = 0xcd00_6000;
        assert_eq!(machine.read(di + 0x24, 4), Some(1));
        assert!(!machine.write(di + 0x24, 4, 0));
        assert_eq!(machine.read(di + 4, 4), Some(1));
        assert!(machine.write(PI_MASK, 4, PI_DI));
        assert!(machine.write(di, 4, 0x0a));
        assert!(machine.write(di + 8, 4, 0x1200_0000));
        assert!(machine.write(di + 0x14, 4, 0x1000_101f));
        assert!(machine.write(di + 0x18, 4, 0x3f));
        assert!(machine.write(di + 0x1c, 4, 3));
        assert_eq!(machine.ram.read(0x9000_1000, 4), Some(2));
        assert_eq!(machine.ram.read(0x9000_1004, 4), Some(0x2006_0526));
        assert_eq!(machine.read(di + 0x14, 4), Some(0x1000_1020));
        assert_eq!(machine.read(di + 0x18, 4), Some(0));
        assert_eq!(machine.read(di + 0x1c, 4), Some(2));
        assert!(machine.external_interrupt_pending());
        assert!(machine.write(0xcc00_6000, 4, 0x1a));
        assert!(!machine.external_interrupt_pending());

        assert!(machine.write(di + 8, 4, 0xa800_0040));
        assert!(machine.write(di + 0x18, 4, 0x20));
        assert!(machine.write(di + 0x1c, 4, 3));
        assert_eq!(machine.read(di, 4), Some(0x0e));
        assert_eq!(machine.read(di + 0x18, 4), Some(0x20));
        assert!(machine.external_interrupt_pending());
        assert!(machine.write(di + 8, 4, 0xe000_0000));
        assert!(machine.write(di + 0x1c, 4, 1));
        assert_eq!(machine.read(di + 0x20, 4), Some(0x0102_3a00));
    }

    #[test]
    fn exi_routes_rtc_transactions_and_transfer_interrupts() {
        let mut machine = BootMachine::default();
        let channel = 0xcd00_6800;
        let control = channel + 0x0c;
        let data = channel + 0x10;
        assert_eq!(machine.read(channel, 4), Some(0));
        assert!(machine.write(PI_MASK, 4, PI_EXI));

        assert!(machine.write(channel, 4, 0x104));
        assert!(machine.write(data, 4, 0xa000_0000)); // RTC write command
        assert!(machine.write(control, 4, 0x35));
        assert!(machine.external_interrupt_pending());
        assert!(machine.write(data, 4, 0x1234_5678));
        assert!(machine.write(control, 4, 0x35));
        assert!(machine.write(channel, 4, 0x00c));
        assert!(!machine.external_interrupt_pending());
        assert!(machine.write(channel, 4, 0x104));
        assert!(machine.write(data, 4, 0x2000_0000)); // RTC read command
        assert!(machine.write(control, 4, 0x35));
        assert!(machine.write(control, 4, 0x31));
        let clock = machine.read(0xcc00_6810, 4).unwrap();
        assert!(clock.wrapping_sub(0x1234_5678) < 60);
        assert_eq!(machine.read(control, 4), Some(0x30));
        assert_eq!(machine.read(channel, 4), Some(0x10c));
        assert!(machine.write(channel, 4, 0x10c));
        assert!(!machine.external_interrupt_pending());

        assert!(machine.write(channel + 4, 4, 0x9000_1003));
        assert!(machine.write(channel + 8, 4, 0x3f));
        assert_eq!(machine.read(channel + 4, 4), Some(0x1000_1000));
        assert!(machine.write(control, 4, 0x03));
        assert_eq!(machine.ram.read(0x9000_1013, 1), Some(0x2c));
        assert!(machine.write(channel + 4, 4, 0x13ff_ffe0));
        assert!(machine.write(channel + 8, 4, 0x40));
        assert!(!machine.write(control, 4, 0x03));
        assert_eq!(machine.read(control, 4), Some(0x02));

        assert!(machine.write(channel, 4, 0));
        assert!(machine.write(channel, 4, 0x100));
        assert!(machine.write(data, 4, 0x1fcf00 << 6));
        assert!(machine.write(control, 4, 0x35));
        assert!(!machine.write(control, 4, 0x31));
        assert!(machine.install_exi_fonts(vec![0x42], b"Yay0".to_vec()));
        assert!(machine.write(control, 4, 0x31));
        assert_eq!(machine.read(data, 4), Some(u32::from_be_bytes(*b"Yay0")));
    }

    #[test]
    fn audio_interface_uses_the_same_registers_through_both_bus_mirrors() {
        let mut machine = BootMachine::default();
        assert_eq!(machine.read(0xcd00_6c00, 4), Some(0x40));
        assert!(machine.write(0xcd00_6c04, 4, 0xabcd_2040));
        assert_eq!(machine.read(0xcc00_6c04, 4), Some(0x2040));
        assert!(machine.write(0xcc00_6c08, 4, 22));
        assert_eq!(machine.read(0xcd00_6c08, 4), Some(22));
        assert!(!machine.write(0xcd00_6c08, 2, 0));
    }

    #[test]
    fn dsp_interrupt_flags_are_independent_of_enables_and_clear_on_write() {
        let mut machine = BootMachine::default();
        let dsp = 0xcc00_500a;
        assert!(machine.write(PI_MASK, 4, PI_DSP));
        machine.signal_dsp_interrupt(DspInterrupt::AudioDma);
        machine.signal_dsp_interrupt(DspInterrupt::Mailbox);
        assert!(!machine.external_interrupt_pending());
        assert_eq!(machine.read(dsp, 2), Some(0x088c));
        assert!(machine.write(dsp, 2, 0x0914));
        assert!(machine.external_interrupt_pending());
        assert!(machine.write(dsp, 2, 0x091c));
        assert!(machine.external_interrupt_pending());
        assert_eq!(machine.read(dsp, 2), Some(0x0994));
        assert!(machine.write(dsp, 2, 0x0994));
        assert!(!machine.external_interrupt_pending());
        assert_eq!(machine.read(dsp, 2), Some(0x0914));
    }

    #[test]
    fn memory_interface_routes_halfwords_and_valid_word_pairs() {
        let mut machine = BootMachine::default();
        assert!(machine.write(0xcc00_401c, 2, 0xffff_001f));
        assert_eq!(machine.read(0x0c00_401c, 4), Some(0x001f_0000));
        assert!(machine.write(0xcc00_4004, 4, 0x1234_5678));
        assert_eq!(machine.read(0xcc00_4004, 2), Some(0x1234));
        assert_eq!(machine.read(0xcc00_4006, 2), Some(0x5678));
        assert!(machine.write(0xcc00_4010, 2, 0xff));
        assert!(!machine.write(0xcc00_4010, 4, 0));
        assert_eq!(machine.read(0xcc00_4010, 2), Some(0xff));
        assert_eq!(machine.read(0xcc00_4012, 2), None);
        assert_eq!(machine.read(0xcc00_401d, 2), None);
    }

    #[test]
    fn processor_interface_reset_code_and_fifo_registers_follow_bus_width() {
        let mut machine = BootMachine::default();
        let pi = 0xcc00_3000;
        assert_eq!(machine.read(pi + 0x24, 4), Some(0));
        assert!(machine.write(pi + 0x24, 4, 0x1234_5678));
        assert_eq!(machine.read(pi + 0x24, 2), Some(0x1234));
        assert_eq!(machine.read(pi + 0x26, 2), Some(0x5678));
        assert!(!machine.write(pi + 0x26, 2, 0x1234));
        assert_eq!(machine.read(0x0c00_3024, 4), Some(0x1234_5678));

        for offset in [0x0c, 0x10, 0x14] {
            assert!(machine.write(pi + offset, 4, 0xf000_123f));
            assert_eq!(machine.read(pi + offset, 4), Some(0x1000_1220));
        }
        assert_eq!(machine.read(pi + 0x2c, 4), Some(0x2465_00b1));
        assert!(!machine.write(pi + 0x2c, 4, 0));
        assert!(machine.write(pi + 0x30, 4, u32::MAX));
        assert_eq!(machine.read(pi + 0x30, 4), Some(0x07ff_ffff));
    }

    #[test]
    fn processor_interface_masks_and_acknowledges_interrupt_sources() {
        let mut machine = BootMachine::default();
        let cause = 0xcc00_3000;
        let mask = 0xcc00_3004;
        assert_eq!(machine.read(cause, 4), Some(PI_RESET_BUTTON_UP));
        machine.set_interrupt_sources(0x1080, true);
        assert!(!machine.external_interrupt_pending());
        assert!(machine.write(PI_MASK, 4, 0x1080));
        assert!(machine.external_interrupt_pending());
        assert_eq!(machine.read_wide(mask, 4), Some(0x1080));
        assert_eq!(machine.read(cause, 2), Some(1));
        assert_eq!(machine.read(cause + 2, 2), Some(0x1080));
        assert!(!machine.write(mask + 2, 2, 0));
        assert!(!machine.write_wide(cause, 8, u64::MAX));
        assert!(machine.write(cause, 4, PI_RESET_BUTTON_UP | 0x1000));
        assert_eq!(machine.read(cause, 4), Some(PI_RESET_BUTTON_UP | 0x80));
        assert!(machine.external_interrupt_pending());
        machine.set_interrupt_sources(0x80, false);
        assert!(!machine.external_interrupt_pending());
        assert_eq!(machine.read(mask, 4), Some(0x1080));
        assert_eq!(machine.read(mask + 1, 2), None);
        assert_eq!(machine.read(0xcc00_3008, 4), None);
    }

    #[test]
    fn ipc_mirrors_exchange_requests_and_gate_the_processor_interrupt() {
        let mut machine = BootMachine::default();
        let ipc = 0xcd00_0000;
        let mirror = 0xcd80_0000;
        let ipc_flag = 0x4000_0000;
        let request = 0x0020_0120;
        let next = 0x0020_01c0;

        assert_eq!(machine.read(ipc + 0x34, 4), Some(ipc_flag));
        assert_eq!(machine.read(ipc + 0x34, 2), None);
        assert!(machine.write(PI_MASK, 4, PI_IPC));
        assert!(machine.write(ipc + 0x34, 4, 0));
        assert!(machine.write(ipc, 4, request));
        assert!(machine.write(mirror + 4, 4, 0x31));
        assert_eq!(machine.read(ipc + 4, 4), Some(0x31));
        assert!(!machine.write(ipc + 4, 4, 1));
        assert_eq!(machine.take_ipc_request(), Some(request));
        assert_eq!(machine.take_ipc_request(), None);
        assert_eq!(machine.read(ipc + 4, 4), Some(0x32));
        assert_eq!(machine.read(mirror + 0x30, 4), Some(ipc_flag));
        assert!(!machine.external_interrupt_pending());

        assert!(machine.write(mirror + 0x34, 4, ipc_flag));
        assert!(machine.external_interrupt_pending());
        assert!(machine.write(ipc + 0x30, 4, ipc_flag));
        assert!(machine.external_interrupt_pending());
        machine.queue_ipc_reply(request);
        machine.queue_ipc_reply(next);
        assert_eq!(machine.read(ipc + 8, 4), Some(0));
        assert!(machine.write(ipc + 4, 4, 0x32));
        assert_eq!(machine.read(mirror + 8, 4), Some(0));
        assert!(machine.write(mirror + 0x30, 4, ipc_flag));
        assert_eq!(machine.read(mirror + 8, 4), Some(request));
        assert_eq!(machine.read(ipc + 4, 4), Some(0x34));
        assert!(machine.write(ipc + 4, 4, 0x34));
        assert_eq!(machine.read(ipc + 8, 4), Some(request));
        assert!(machine.write(mirror + 0x30, 4, ipc_flag));
        assert_eq!(machine.read(ipc + 8, 4), Some(next));
        assert!(machine.write(ipc, 4, next + 0x40));
        assert!(machine.write(ipc + 4, 4, 0x31));
        assert_eq!(machine.take_ipc_request(), None);
        assert!(machine.write(ipc + 4, 4, 0x34));
        assert_eq!(machine.take_ipc_request(), None);
        assert!(machine.external_interrupt_pending());
        assert!(machine.write(mirror + 0x30, 4, ipc_flag));
        assert!(!machine.external_interrupt_pending());
        assert_eq!(machine.take_ipc_request(), Some(next + 0x40));
    }

    #[test]
    fn rust_ios_opens_stm_and_holds_event_requests_until_released() {
        let mut machine = BootMachine::default();
        machine.enable_ios();
        let ipc = 0xcd00_0000;
        let ipc_flag = 0x4000_0000;
        let submit = |machine: &mut BootMachine, request, args: [u32; 8]| {
            for (index, value) in args.into_iter().enumerate() {
                assert!(machine.ram.write(request + index as u32 * 4, 4, value));
            }
            assert!(machine.write(ipc, 4, request));
            assert!(machine.write(ipc + 4, 4, 0x31));
            assert_eq!(machine.read(ipc + 4, 4), Some(0x32));
            assert!(machine.write(ipc + 4, 4, 0x32));
            assert!(machine.write(ipc + 0x30, 4, ipc_flag));
        };
        let receive = |machine: &mut BootMachine, request, command, result| {
            assert_eq!(machine.read(ipc + 4, 4), Some(0x34));
            assert_eq!(machine.read(ipc + 8, 4), Some(request));
            assert_eq!(machine.ram.read(request, 4), Some(8));
            assert_eq!(machine.ram.read(request + 4, 4), Some(result));
            assert_eq!(machine.ram.read(request + 8, 4), Some(command));
            assert!(machine.write(ipc + 4, 4, 0x34));
            assert!(machine.write(ipc + 0x30, 4, ipc_flag));
        };
        for (path, name, fd) in [
            (0x1000, b"/dev/stm/immediate\0".as_slice(), 3),
            (0x1040, b"/dev/stm/eventhook\0".as_slice(), 4),
        ] {
            machine
                .ram
                .dma_bytes(path, name.len())
                .unwrap()
                .copy_from_slice(name);
            submit(&mut machine, 0x1100, [1, 0, 0, path, 0, 0, 0, 0]);
            receive(&mut machine, 0x1100, 1, fd);
        }
        assert!(machine.ram.write(0x1200, 4, u32::MAX));
        submit(&mut machine, 0x1120, [6, 0, 4, 0x1000, 0, 0, 0x1200, 4]);
        assert_eq!(machine.read(ipc + 4, 4), Some(0x30));
        assert_eq!(machine.ram.read(0x1120, 4), Some(6));
        submit(&mut machine, 0x1140, [6, 0, 3, 0x3002, 0, 0, 0, 0]);
        receive(&mut machine, 0x1120, 6, 0);
        assert_eq!(machine.ram.read(0x1200, 4), Some(0));
        receive(&mut machine, 0x1140, 6, 0);
    }

    #[test]
    fn probe_clock_drives_devices_without_using_the_guest_time_base_offset() {
        let mut machine = BootMachine::default();
        machine.set_probe_time_base(0);
        assert_eq!(machine.host_time_base(), 0);
        machine.set_probe_time_base(100);
        assert!(machine.write_spr(TBL_WRITE, 900));
        assert!(machine.write_spr(DEC, 3));
        machine.set_probe_time_base(103);
        machine.set_probe_time_base(102);
        assert_eq!(machine.host_time_base(), 103);
        assert_eq!(machine.read_spr(TBL_READ), Some(903));
        assert_eq!(machine.read_spr(DEC), Some(0));
        assert!(!machine.take_decrementer_interrupt());
        machine.set_probe_time_base(104);
        assert_eq!(machine.pending_interrupt_vector(), Some(0x900));
        assert_eq!(machine.read_spr(TBL_READ), Some(904));
        assert_eq!(machine.pending_interrupt_vector(), None);
    }

    #[test]
    fn decrementer_latches_one_exception_when_the_sign_bit_turns_on() {
        let mut timer = Decrementer::default();
        timer.write(10, 3);
        assert_eq!(timer.read(13), 0);
        assert!(!timer.take_interrupt(13));
        assert_eq!(timer.read(14), u32::MAX);
        assert!(timer.take_interrupt(14));
        assert!(!timer.take_interrupt(15));
        assert!(timer.take_interrupt(14 + (1 << 32)));

        timer.write(20 + (1 << 32), 9);
        timer.write(21 + (1 << 32), 0x8000_0000);
        timer.write(22 + (1 << 32), 0x7fff_ffff);
        assert!(timer.take_interrupt(22 + (1 << 32)));
        assert!(!timer.take_interrupt(23 + (1 << 32)));
    }

    #[test]
    fn interrupt_poll_prioritizes_external_and_preserves_the_decrementer() {
        let mut machine = BootMachine::default();
        machine.decrementer.write(10, 3);
        machine.interrupt_mask = PI_EXI;
        assert_eq!(machine.pending_interrupt_vector_at(13), None);
        machine.set_interrupt_sources(PI_EXI, true);
        assert_eq!(machine.pending_interrupt_vector_at(14), Some(0x500));
        machine.set_interrupt_sources(PI_EXI, false);
        assert_eq!(machine.pending_interrupt_vector_at(15), Some(0x900));
        assert_eq!(machine.pending_interrupt_vector_at(15), None);
    }

    #[test]
    fn guest_time_base_preserves_the_other_half_and_wraps() {
        assert_eq!(TimeBase::ticks(Duration::from_millis(1500)), 91_125_000);
        assert_eq!(TimeBase::ticks(Duration::from_nanos(16)), 0);
        assert_eq!(TimeBase::ticks(Duration::from_nanos(17)), 1);
        let mut clock = TimeBase::default();
        let host = 0x0000_0001_0000_1000;
        clock.write_half(host, true, u32::MAX);
        assert_eq!(clock.guest_ticks(host), 0xffff_ffff_0000_1000);
        clock.write_half(host + 3, false, u32::MAX - 1);
        assert_eq!(clock.guest_ticks(host + 3), u64::MAX - 1);
        assert_eq!(clock.guest_ticks(host + 5), 0);
        clock.write_half(host + 8, false, 0);
        assert_eq!(clock.guest_ticks(host + 8), 0);
        assert_eq!(clock.guest_ticks(host + 12), 4);
    }
}
