// SPDX-License-Identifier: GPL-3.0-or-later
//! Instruction execution for programs uploaded to the Wii audio DSP.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read};
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

use crate::{
    dsp_mailbox::{DspMailbox, DspProgramUpload},
    memory::WiiRam,
};

const RAM_WORDS: usize = 0x1000;
const IROM_WORDS: usize = 0x1000;
const COEFFICIENT_ROM_WORDS: usize = 0x0800;
const CR: usize = 0x12;
const SR: usize = 0x13;
const PRODL: usize = 0x14;
const PRODM: usize = 0x15;
const PRODH: usize = 0x16;
const PRODM2: usize = 0x17;
const ACM: usize = 0x1e;
const CALL_STACK: usize = 0;
const DATA_STACK: usize = 1;
const LOOP_END_STACK: usize = 2;
const LOOP_COUNT_STACK: usize = 3;
const SR_CARRY: u16 = 1;
const SR_OVERFLOW: u16 = 2;
const SR_ZERO: u16 = 4;
const SR_SIGN: u16 = 8;
const SR_WIDE: u16 = 0x10;
const SR_TOP_EQUAL: u16 = 0x20;
const SR_LOGIC_ZERO: u16 = 0x40;
const SR_STICKY: u16 = 0x80;
const SR_INT_ENABLE: u16 = 0x0200;
const SR_MUL_MODIFY: u16 = 0x2000;
const SR_40_BIT: u16 = 0x4000;
const SR_MUL_UNSIGNED: u16 = 0x8000;
const ACCUMULATOR_MASK: i64 = (1 << 40) - 1;
const DMA_CONTROL: u16 = 0xffc9;
const DMA_LENGTH: u16 = 0xffcb;
const DMA_DSP_ADDRESS: u16 = 0xffcd;
const DMA_CPU_HIGH: u16 = 0xffce;
const DMA_CPU_LOW: u16 = 0xffcf;
const DMA_MASK: u16 = 0xffef;
const ACCELERATOR_SAMPLE: u16 = 0xffdd;
const ACCELERATOR_SAMPLE_END_VECTOR: u16 = 0x000a;
const RECENT_DMA_TRANSFERS: usize = 64;
const SAMPLE_TRACE_FORMAT_LIMIT: usize = 8;

/// A completed DSP data RAM writeback to Wii physical memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DspDmaWriteback {
    pub pc: u16,
    pub dsp_word: u16,
    pub physical_address: u32,
    pub bytes: u16,
    /// Number of nonzero 16-bit words in this entire transfer.
    pub nonzero_words: u16,
    /// Bytes written inside the range monitored when this transfer occurred.
    pub overlap_bytes: u16,
    /// Transfer words with a nonzero byte inside that intersection.
    pub overlap_nonzero_words: u16,
}

impl DspDmaWriteback {
    pub fn overlaps(&self, physical_address: u32, bytes: u32) -> bool {
        let start = u64::from(self.physical_address);
        let other_start = u64::from(physical_address);
        self.bytes != 0
            && bytes != 0
            && start < other_start + u64::from(bytes)
            && other_start < start + u64::from(self.bytes)
    }
}

/// A completed transfer from Wii physical memory into the DSP.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DspDmaRead {
    pub pc: u16,
    pub dsp_word: u16,
    pub physical_address: u32,
    pub bytes: u16,
    pub nonzero_words: u16,
    /// True for instruction RAM transfers and false for data RAM transfers.
    pub instruction_memory: bool,
}

/// Counts of ACDSAMP accesses, including attempts that faulted or were stopped.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DspSampleReadStats {
    pub reads: u64,
    pub nonzero: u64,
    pub stopped: u64,
    pub faults: u64,
    pub first_pc: Option<u16>,
    pub first_nonzero_pc: Option<u16>,
}

impl DspSampleReadStats {
    fn record(&mut self, pc: u16, stopped: bool, sample: Option<u16>) {
        self.reads += 1;
        self.first_pc.get_or_insert(pc);
        match sample {
            None => self.faults += 1,
            Some(_) if stopped => self.stopped += 1,
            Some(0) => {}
            Some(_) => {
                self.nonzero += 1;
                self.first_nonzero_pc.get_or_insert(pc);
            }
        }
    }
}

/// Cumulative diagnostics since tracing was enabled for this DSP core.
#[derive(Debug)]
pub struct DspDmaWritebackReport {
    pub total_transfers: u64,
    pub total_bytes: u64,
    pub total_nonzero_words: u64,
    /// Totals across all ranges monitored during this trace session.
    pub overlap_transfers: u64,
    pub overlap_bytes: u64,
    pub overlap_nonzero_words: u64,
    pub total_read_transfers: u64,
    pub total_read_bytes: u64,
    pub total_read_nonzero_words: u64,
    monitored_range: Option<Range<u32>>,
    recent: VecDeque<DspDmaWriteback>,
    recent_reads: VecDeque<DspDmaRead>,
    sample_reads: DspSampleReadStats,
    sample_formats: Vec<(u16, DspSampleReadStats)>,
    unlisted_sample_format_reads: u64,
}

impl DspDmaWritebackReport {
    fn new() -> Self {
        Self {
            total_transfers: 0,
            total_bytes: 0,
            total_nonzero_words: 0,
            overlap_transfers: 0,
            overlap_bytes: 0,
            overlap_nonzero_words: 0,
            total_read_transfers: 0,
            total_read_bytes: 0,
            total_read_nonzero_words: 0,
            monitored_range: None,
            recent: VecDeque::with_capacity(RECENT_DMA_TRANSFERS),
            recent_reads: VecDeque::with_capacity(RECENT_DMA_TRANSFERS),
            sample_reads: DspSampleReadStats::default(),
            sample_formats: Vec::with_capacity(SAMPLE_TRACE_FORMAT_LIMIT),
            unlisted_sample_format_reads: 0,
        }
    }

    /// The most recent 64 transfers, oldest first. Totals include evicted entries.
    pub fn recent(&self) -> impl DoubleEndedIterator<Item = &DspDmaWriteback> + ExactSizeIterator {
        self.recent.iter()
    }

    /// The most recent 64 reads, oldest first. Totals include evicted entries.
    pub fn recent_reads(&self) -> impl DoubleEndedIterator<Item = &DspDmaRead> + ExactSizeIterator {
        self.recent_reads.iter()
    }

    pub fn sample_reads(&self) -> &DspSampleReadStats {
        &self.sample_reads
    }

    /// Exact FORMAT values for the first eight distinct formats, in access order.
    pub fn sample_formats(&self) -> impl ExactSizeIterator<Item = (u16, &DspSampleReadStats)> {
        self.sample_formats
            .iter()
            .map(|(format, stats)| (*format, stats))
    }

    /// Accesses included in aggregate totals for formats without a separate entry.
    pub fn unlisted_sample_format_reads(&self) -> u64 {
        self.unlisted_sample_format_reads
    }

    fn record_sample_read(&mut self, pc: u16, format: u16, stopped: bool, sample: Option<u16>) {
        self.sample_reads.record(pc, stopped, sample);
        if let Some((_, stats)) = self
            .sample_formats
            .iter_mut()
            .find(|(key, _)| *key == format)
        {
            stats.record(pc, stopped, sample);
        } else if self.sample_formats.len() < SAMPLE_TRACE_FORMAT_LIMIT {
            let mut stats = DspSampleReadStats::default();
            stats.record(pc, stopped, sample);
            self.sample_formats.push((format, stats));
        } else {
            self.unlisted_sample_format_reads += 1;
        }
    }

    fn record_read(&mut self, entry: DspDmaRead) {
        self.total_read_transfers += 1;
        self.total_read_bytes += u64::from(entry.bytes);
        self.total_read_nonzero_words += u64::from(entry.nonzero_words);
        if self.recent_reads.len() == RECENT_DMA_TRANSFERS {
            self.recent_reads.pop_front();
        }
        self.recent_reads.push_back(entry);
    }

    fn record(&mut self, mut entry: DspDmaWriteback, written: &[u8]) {
        self.total_transfers += 1;
        self.total_bytes += u64::from(entry.bytes);
        self.total_nonzero_words += u64::from(entry.nonzero_words);
        if let Some(range) = &self.monitored_range {
            let base = entry.physical_address;
            let start = base.max(range.start);
            let end = (base + u32::from(entry.bytes)).min(range.end);
            if start < end {
                let offset = (start - base) as usize;
                let overlap = &written[offset..(end - base) as usize];
                // Keep the transfer's word alignment for partial intersections.
                let (leading, aligned) = overlap.split_at(offset & 1);
                let nonzero = leading.iter().filter(|&&byte| byte != 0).count()
                    + aligned
                        .chunks(2)
                        .filter(|word| word.iter().any(|&byte| byte != 0))
                        .count();
                entry.overlap_bytes = overlap.len() as u16;
                entry.overlap_nonzero_words = nonzero as u16;
                self.overlap_transfers += 1;
                self.overlap_bytes += u64::from(entry.overlap_bytes);
                self.overlap_nonzero_words += u64::from(entry.overlap_nonzero_words);
            }
        }
        if self.recent.len() == RECENT_DMA_TRANSFERS {
            self.recent.pop_front();
        }
        self.recent.push_back(entry);
    }
}
type ExtensionWrites = [Option<(usize, u16)>; 4];

#[derive(Clone, Copy)]
enum AddressStep {
    Hold,
    Decrement,
    Increment,
    Index,
}

impl AddressStep {
    fn decode(value: u16) -> Self {
        match value & 3 {
            0 => Self::Hold,
            1 => Self::Decrement,
            2 => Self::Increment,
            _ => Self::Index,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DspFault {
    Upload(DspProgramUpload),
    InstructionAddress(u16),
    Opcode {
        pc: u16,
        opcode: u16,
    },
    Data {
        pc: u16,
        address: u16,
    },
    Accelerator {
        pc: u16,
        format: u16,
        sample_address: u32,
    },
    Dma {
        pc: u16,
        cpu_address: u32,
        dsp_address: u16,
        bytes: u16,
        control: u16,
    },
}

impl std::fmt::Display for DspFault {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::Upload(upload) => write!(formatter, "invalid DSP upload {upload:?}"),
            Self::InstructionAddress(pc) => {
                write!(formatter, "unmapped DSP instruction at {pc:#06x}")
            }
            Self::Opcode { pc, opcode } => write!(
                formatter,
                "unsupported DSP opcode {opcode:#06x} at DSP PC {pc:#06x}"
            ),
            Self::Data { pc, address } => write!(
                formatter,
                "unsupported DSP data address {address:#06x} at DSP PC {pc:#06x}"
            ),
            Self::Accelerator {
                pc,
                format,
                sample_address,
            } => write!(
                formatter,
                "unsupported DSP accelerator sample at DSP PC {pc:#06x}, format {format:#06x}, sample address {sample_address:#010x}"
            ),
            Self::Dma {
                pc,
                cpu_address,
                dsp_address,
                bytes,
                control,
            } => write!(
                formatter,
                "unsupported DSP DMA at DSP PC {pc:#06x}, Wii RAM {cpu_address:#010x}, DSP RAM {dsp_address:#06x}, {bytes} bytes, control {control:#06x}"
            ),
        }
    }
}

pub(crate) struct DspRoms {
    instructions: Box<[u16]>,
    coefficients: Box<[u16]>,
}

impl DspRoms {
    pub(crate) fn open(irom: &Path, coefficients: &Path) -> io::Result<Self> {
        Ok(Self {
            instructions: Self::read_image(irom, IROM_WORDS)?,
            coefficients: Self::read_image(coefficients, COEFFICIENT_ROM_WORDS)?,
        })
    }

    fn read_image(path: &Path, words: usize) -> io::Result<Box<[u16]>> {
        let expected = words * 2;
        let mut bytes = Vec::with_capacity(expected + 1);
        let context = |error: io::Error| {
            io::Error::new(error.kind(), format!("DSP ROM {}: {error}", path.display()))
        };
        File::open(path)
            .map_err(context)?
            .take((expected + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(context)?;
        if bytes.len() != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "DSP ROM {} must contain exactly {expected} bytes",
                    path.display()
                ),
            ));
        }
        Ok(bytes
            .chunks_exact(2)
            .map(|word| u16::from_be_bytes([word[0], word[1]]))
            .collect())
    }
}

pub(crate) struct DspCore {
    instructions: Box<[u16]>,
    data: Box<[u16]>,
    roms: Option<Arc<DspRoms>>,
    registers: [u16; 32],
    stacks: [DspStack; 4],
    accumulators: [i64; 2],
    dma: DspDma,
    accelerator: DspAccelerator,
    pub(crate) pc: u16,
    pub(crate) halted: bool,
    pub(crate) interrupt: bool,
}

impl DspCore {
    pub(crate) fn map_roms(&mut self, roms: Arc<DspRoms>) {
        self.roms = Some(roms);
    }

    pub(crate) fn enable_dma_writeback_report(&mut self) {
        self.dma
            .writebacks
            .get_or_insert_with(DspDmaWritebackReport::new);
    }

    pub(crate) fn dma_writeback_report(&self) -> Option<&DspDmaWritebackReport> {
        self.dma.writebacks.as_ref()
    }

    /// Change the end-exclusive Wii physical range monitored for future writes.
    /// A disabled report ignores this setting. Trace totals survive range changes.
    pub(crate) fn set_dma_writeback_monitor(&mut self, range: Option<Range<u32>>) {
        if let Some(report) = &mut self.dma.writebacks {
            report.monitored_range = range;
        }
    }

    pub(crate) fn load(upload: DspProgramUpload, ram: &WiiRam) -> Result<Self, DspFault> {
        let length = usize::from(upload.length);
        let start = usize::from(upload.destination);
        let end = start + length / 2;
        if length == 0
            || length % 2 != 0
            || end > RAM_WORDS
            || usize::from(upload.entry) >= RAM_WORDS
        {
            return Err(DspFault::Upload(upload));
        }
        let program = ram
            .read_bytes(upload.source, length)
            .ok_or(DspFault::Upload(upload))?;
        let mut instructions = vec![0; RAM_WORDS].into_boxed_slice();
        for (slot, bytes) in instructions[start..end]
            .iter_mut()
            .zip(program.chunks_exact(2))
        {
            *slot = u16::from_be_bytes([bytes[0], bytes[1]]);
        }
        let mut registers = [0; 32];
        registers[8..12].fill(u16::MAX); // Address wrap registers at reset.
        registers[SR] = SR_INT_ENABLE;
        Ok(Self {
            instructions,
            data: vec![0; RAM_WORDS].into_boxed_slice(),
            roms: None,
            registers,
            stacks: std::array::from_fn(|_| DspStack::default()),
            accumulators: [0; 2],
            dma: DspDma::default(),
            accelerator: DspAccelerator::default(),
            pc: upload.entry,
            halted: false,
            interrupt: false,
        })
    }

    pub(crate) fn step(&mut self, mail: &mut DspMailbox, ram: &mut WiiRam) -> Result<(), DspFault> {
        if self.accelerator.sample_end_pending && self.registers[SR] & SR_INT_ENABLE != 0 {
            self.accelerator.sample_end_pending = false;
            self.stacks[CALL_STACK].push(self.pc);
            self.stacks[DATA_STACK].push(self.registers[SR]);
            self.registers[SR] &= !SR_INT_ENABLE;
            self.pc = ACCELERATOR_SAMPLE_END_VECTOR;
        }
        let pc = self.pc;
        let opcode = self.fetch()?;
        self.execute(pc, opcode, mail, ram)?;
        if self.stacks[LOOP_COUNT_STACK].top != 0
            && self.stacks[LOOP_END_STACK].top == pc
            && self.pc == pc.wrapping_add(instruction_words(opcode))
        {
            self.finish_loop_iteration();
        }
        Ok(())
    }

    fn fetch(&mut self) -> Result<u16, DspFault> {
        let value = self.read_instruction(self.pc)?;
        self.pc = self.pc.wrapping_add(1);
        Ok(value)
    }

    fn read_instruction(&self, address: u16) -> Result<u16, DspFault> {
        let word = match address {
            0x0000..=0x0fff => Some(self.instructions[usize::from(address)]),
            0x8000..=0x8fff => self
                .roms
                .as_ref()
                .map(|roms| roms.instructions[usize::from(address & 0x0fff)]),
            _ => None,
        };
        word.ok_or(DspFault::InstructionAddress(address))
    }

    fn execute(
        &mut self,
        pc: u16,
        op: u16,
        mail: &mut DspMailbox,
        ram: &mut WiiRam,
    ) -> Result<(), DspFault> {
        let reg = usize::from(op & 0x1f);
        let acc = usize::from((op >> 8) & 1);
        let unsupported = DspFault::Opcode { pc, opcode: op };
        match op {
            0 => {}
            0x0004..=0x000b => {
                let address = usize::from(op & 3);
                self.registers[address] =
                    self.advance_address(address, AddressStep::decode(op >> 2));
            }
            0x0010..=0x001f => {
                let address = usize::from(op & 3);
                let index = usize::from((op >> 2) & 3);
                self.registers[address] =
                    self.advance_indexed_address(address, self.registers[4 + index] as i16);
            }
            0x0021 => {
                self.halted = true;
                self.pc = pc;
            }
            0x0040..=0x007f => {
                let count = self.read_register(reg);
                self.start_loop(count, op & 0x20 != 0)?;
            }
            0x0400..=0x05ff => {
                let immediate = i64::from(op as i8) << 16;
                self.add_to_accumulator(acc, immediate);
            }
            0x0600..=0x07ff => {
                let immediate = i64::from(op as i8) << 16;
                self.subtract_with_flags(self.accumulators[acc], immediate);
            }
            0x0800..=0x0fff => {
                let destination = 0x18 + usize::from((op >> 8) & 7);
                self.load_register(destination, (op as i8 as i16) as u16);
            }
            0x1000..=0x11ff => self.start_loop(op & 0xff, op & 0x0100 != 0)?,
            0x1200..=0x13ff => self.set_flag(1 << ((op & 7) + 6), op & 0x100 != 0),
            0x1400..=0x15ff => {
                let value = self.accumulators[acc];
                let amount = op & 0x3f;
                let right_amount = (0x40 - amount) & 0x3f;
                let result = match op & 0x00c0 {
                    0x0040 => (value & ACCUMULATOR_MASK) >> right_amount,
                    0x00c0 => value >> right_amount,
                    _ => value << amount,
                };
                self.store_arithmetic_result(acc, sign_40(result));
            }
            0x0270..=0x027f => {
                if !self.condition(op & 15) {
                    self.skip_instruction()?;
                }
            }
            0x0290..=0x029f | 0x02b0..=0x02bf => {
                let target = self.fetch()?;
                if self.condition(op & 15) {
                    if op & 0x20 != 0 {
                        self.stacks[CALL_STACK].push(self.pc);
                    }
                    self.pc = target;
                }
            }
            0x02d0..=0x02df | 0x02f0..=0x02ff => {
                if self.condition(op & 15) {
                    if op & 0x20 != 0 {
                        self.registers[SR] = self.stacks[DATA_STACK].pop();
                    }
                    self.pc = self.stacks[CALL_STACK].pop();
                }
            }
            0x1600..=0x16ff => {
                let address = (op as i8 as i16) as u16;
                let value = self.fetch()?;
                self.write_data(pc, address, value, mail, ram)?;
            }
            0x1700..=0x17ff => {
                if self.condition(op & 15) {
                    if op & 0x10 != 0 {
                        self.stacks[CALL_STACK].push(self.pc);
                    }
                    self.pc = self.registers[usize::from((op >> 5) & 7)];
                }
            }
            0x1800..=0x1bff => {
                let address_register = usize::from((op >> 5) & 3);
                let address = self.registers[address_register];
                if op & 0x0200 == 0 {
                    let value = self.read_data(pc, address, mail, ram)?;
                    self.load_register(reg, value);
                } else {
                    let value = self.read_register(reg);
                    self.write_data(pc, address, value, mail, ram)?;
                }
                self.registers[address_register] =
                    self.advance_address(address_register, AddressStep::decode(op >> 7));
            }
            0x1c00..=0x1fff => {
                let value = self.read_register(reg);
                let destination = usize::from((op >> 5) & 0x1f);
                self.load_register(destination, value);
            }
            0x2000..=0x27ff => {
                let address = self.short_address(op);
                let value = self.read_data(pc, address, mail, ram)?;
                self.load_register(0x18 + usize::from((op >> 8) & 7), value);
            }
            0x2c00..=0x2fff => {
                let value = self.read_register(0x1c + usize::from((op >> 8) & 3));
                self.write_data(pc, self.short_address(op), value, mail, ram)?;
            }
            0x3000..=0x3fff => {
                let middle = (self.accumulators[acc] >> 16) as u16;
                let other = (self.accumulators[1 - acc] >> 16) as u16;
                let high = self.registers[0x1a + usize::from((op >> 9) & 1)];
                let result = match op & 0xfe80 {
                    0x3000 | 0x3200 => middle ^ high,
                    0x3400 | 0x3600 => middle & high,
                    0x3800 | 0x3a00 => middle | high,
                    0x3080 => middle ^ other,
                    0x3280 => !middle,
                    0x3c00 => middle & other,
                    0x3e00 => middle | other,
                    _ => return Err(unsupported),
                };
                let writes = self.memory_extension(pc, op & 0x7f, mail, ram)?;
                self.set_middle_logic_result(acc, result);
                self.apply_extension(writes);
            }
            0x4800..=0x4fff => {
                let writes = self.memory_extension(pc, op, mail, ram)?;
                let right = match op & 0x0600 {
                    0x0400 => self.accumulators[1 - acc],
                    0x0600 => self.product(),
                    _ => self.secondary_accumulator(usize::from((op >> 9) & 1)),
                };
                self.add_to_accumulator(acc, right);
                self.apply_extension(writes);
            }
            0x5000..=0x57ff => {
                let writes = self.memory_extension(pc, op, mail, ram)?;
                let source = 0x18 + usize::from((op >> 9) & 3);
                let operand = i64::from(self.registers[source] as i16) << 16;
                self.accumulators[acc] = self.subtract_with_flags(self.accumulators[acc], operand);
                self.apply_extension(writes);
            }
            0x5800..=0x5bff => {
                let writes = self.memory_extension(pc, op, mail, ram)?;
                let operand = self.secondary_accumulator(usize::from((op >> 9) & 1));
                self.accumulators[acc] = self.subtract_with_flags(self.accumulators[acc], operand);
                self.apply_extension(writes);
            }
            0x5c00..=0x5dff => {
                let writes = self.memory_extension(pc, op, mail, ram)?;
                self.accumulators[acc] =
                    self.subtract_with_flags(self.accumulators[acc], self.accumulators[1 - acc]);
                self.apply_extension(writes);
            }
            0x6800..=0x6bff => {
                let writes = self.memory_extension(pc, op, mail, ram)?;
                let value = self.secondary_accumulator(usize::from((op >> 9) & 1));
                self.store_arithmetic_result(acc, value);
                self.apply_extension(writes);
            }
            0x6e00..=0x6fff => {
                let writes = self.memory_extension(pc, op, mail, ram)?;
                let product = self.product();
                self.accumulators[acc] = sign_40(product);
                self.result_flags(
                    product,
                    false,
                    false,
                    product != i64::from(product as i32),
                    product >> 30,
                );
                self.apply_extension(writes);
            }
            0x7800..=0x7bff => {
                let writes = self.memory_extension(pc, op, mail, ram)?;
                let amount = if op & 0x0200 == 0 { 0x1_0000 } else { 1 };
                self.accumulators[acc] = self.subtract_with_flags(self.accumulators[acc], amount);
                self.apply_extension(writes);
            }
            0x7c00..=0x7dff => {
                let writes = self.memory_extension(pc, op, mail, ram)?;
                self.accumulators[acc] = self.subtract_with_flags(0, self.accumulators[acc]);
                self.apply_extension(writes);
            }
            0x8000..=0x80ff | 0x8800..=0x88ff => {
                let writes = self.memory_extension(pc, op, mail, ram)?;
                self.apply_extension(writes);
            }
            0x8100..=0x81ff | 0x8900..=0x89ff | 0xb100..=0xb1ff | 0xb900..=0xb9ff => {
                let writes = self.memory_extension(pc, op, mail, ram)?;
                let accumulator = &mut self.accumulators[usize::from((op >> 11) & 1)];
                if op & 0x2000 == 0 {
                    *accumulator = 0; // CLR. TST only sets the flags.
                }
                let result = *accumulator;
                self.result_flags(
                    result,
                    false,
                    false,
                    result != i64::from(result as i32),
                    result >> 30,
                );
                self.apply_extension(writes);
            }
            0x8200..=0x82ff => {
                let writes = self.memory_extension(pc, op, mail, ram)?;
                let [left, right] = self.accumulators;
                self.subtract_with_flags(left, right);
                self.apply_extension(writes);
            }
            0x8400..=0x84ff => {
                let writes = self.memory_extension(pc, op, mail, ram)?;
                // The two middle words sum to 0x1_0000, cancelling the signed
                // high word. AX can read these individual register values.
                self.registers[PRODL..=PRODM2].copy_from_slice(&[0, 0xfff0, 0x00ff, 0x0010]);
                self.apply_extension(writes);
            }
            0x8500..=0x85ff => {
                let writes = self.memory_extension(pc, op, mail, ram)?;
                let product = self.product();
                self.result_flags(
                    product,
                    false,
                    false,
                    product != i64::from(product as i32),
                    product >> 30,
                );
                self.apply_extension(writes);
            }
            0x8a00..=0x8fff => {
                let writes = self.memory_extension(pc, op, mail, ram)?;
                self.apply_extension(writes); // The transfer sees the previous arithmetic mode.
                let (flag, enabled) = match op >> 8 {
                    0x8a | 0x8b => (SR_MUL_MODIFY, op >> 8 == 0x8b),
                    0x8c | 0x8d => (SR_MUL_UNSIGNED, op >> 8 == 0x8d),
                    _ => (SR_40_BIT, op >> 8 == 0x8f),
                };
                self.set_flag(flag, enabled);
            }
            0x9100..=0x91ff | 0x9900..=0x99ff => {
                let writes = self.memory_extension(pc, op, mail, ram)?;
                let index = usize::from((op >> 11) & 1);
                self.store_arithmetic_result(index, self.accumulators[index] >> 16);
                self.apply_extension(writes);
            }
            _ if op & 0xf700 == 0x9000 || matches!(op & 0xf600, 0x9200 | 0x9400 | 0x9600) => {
                let writes = self.memory_extension(pc, op, mail, ram)?;
                let index = usize::from((op >> 11) & 1);
                let low = i64::from(self.registers[0x18 + index] as i16);
                let high = i64::from(self.registers[0x1a + index] as i16);
                let scale = if self.registers[SR] & SR_MUL_MODIFY == 0 {
                    2
                } else {
                    1
                };
                match op & 0x0600 {
                    0x0000 => {} // MUL affects only the product.
                    0x0200 => {
                        self.store_arithmetic_result(acc, sign_40(round_product(self.product())))
                    }
                    0x0400 => self.store_arithmetic_result(
                        acc,
                        sign_40(self.accumulators[acc] + self.product()),
                    ),
                    _ => self.store_arithmetic_result(acc, sign_40(self.product())),
                }
                self.write_product(low * high * scale);
                self.apply_extension(writes);
            }
            0xa100..=0xa1ff | 0xa900..=0xa9ff => {
                let writes = self.memory_extension(pc, op, mail, ram)?;
                let index = usize::from((op >> 11) & 1);
                let result = sign_40(self.accumulators[index].abs());
                self.store_arithmetic_result(index, result);
                self.apply_extension(writes);
            }
            0xe000..=0xe3ff => {
                let writes = self.memory_extension(pc, op, mail, ram)?;
                let left_index = 0x18 + 2 * usize::from((op >> 9) & 1);
                let right_index = 0x19 + 2 * usize::from((op >> 8) & 1);
                let left = i64::from(self.registers[left_index] as i16);
                let right = i64::from(self.registers[right_index] as i16);
                let scale = if self.registers[SR] & SR_MUL_MODIFY == 0 {
                    2
                } else {
                    1
                };
                self.write_product(self.product() + left * right * scale);
                self.apply_extension(writes);
            }
            0xf000..=0xf1ff | 0xf400..=0xf5ff => {
                let writes = self.memory_extension(pc, op, mail, ram)?;
                let value = self.accumulators[acc];
                let result = if op & 0x0400 == 0 {
                    sign_40(value << 16)
                } else {
                    (value & ACCUMULATOR_MASK) >> 16
                };
                self.store_arithmetic_result(acc, result);
                self.apply_extension(writes);
            }
            0xf800..=0xfbff => {
                let writes = self.memory_extension(pc, op, mail, ram)?;
                let product = self.product();
                let rounded = round_product(product);
                let ax = self.secondary_accumulator(usize::from((op >> 9) & 1));
                let result = sign_40(rounded + (ax & !0xffff));
                self.accumulators[acc] = result;
                self.result_flags(
                    result,
                    (product as u64) > (result as u64),
                    false,
                    result != i64::from(result as i32),
                    result >> 30,
                );
                self.apply_extension(writes);
            }
            _ if op & 0xffe0 == 0x0080 => {
                let value = self.fetch()?;
                self.load_register(reg, value);
            }
            _ if op & 0xffe0 == 0x00c0 => {
                let address = self.fetch()?;
                let value = self.read_data(pc, address, mail, ram)?;
                self.load_register(reg, value);
            }
            _ if op & 0xffe0 == 0x00e0 => {
                let address = self.fetch()?;
                let value = self.read_register(reg);
                self.write_data(pc, address, value, mail, ram)?;
            }
            _ if op & 0xfeff == 0x0200 => {
                let immediate = i64::from(self.fetch()? as i16) << 16;
                self.add_to_accumulator(acc, immediate);
            }
            _ if op & 0xfef0 == 0x0210 => {
                let register = usize::from(op & 3);
                let value = self.read_instruction(self.registers[register])?;
                self.load_register(ACM + acc, value);
                self.registers[register] =
                    self.advance_address(register, AddressStep::decode(op >> 2));
            }
            _ if op & 0xe700 == 0xa000 || matches!(op & 0xe600, 0xa400 | 0xa600) => {
                let writes = self.memory_extension(pc, op, mail, ram)?;
                let sr = self.registers[SR];
                let operand = |index: usize, high: bool| {
                    let value = self.registers[0x18 + index + 2 * usize::from(high)];
                    if !high && sr & SR_MUL_UNSIGNED != 0 {
                        i64::from(value)
                    } else {
                        i64::from(value as i16)
                    }
                };
                let left = operand(0, op & 0x1000 != 0);
                let right = operand(1, op & 0x0800 != 0);
                let scale = if sr & SR_MUL_MODIFY == 0 { 2 } else { 1 };
                if op & 0x0400 != 0 {
                    let previous = self.product();
                    let result = if op & 0x0200 == 0 {
                        self.accumulators[acc] + previous // MULXAC
                    } else {
                        previous // MULXMV
                    };
                    self.store_arithmetic_result(acc, sign_40(result));
                }
                self.write_product(left * right * scale);
                self.apply_extension(writes);
            }
            _ if op & 0xe700 == 0xc000 || op & 0xe600 == 0xc400 => {
                let writes = self.memory_extension(pc, op, mail, ram)?;
                let source = usize::from((op >> 12) & 1);
                let secondary = usize::from((op >> 11) & 1);
                // Multiplication uses the raw signed middle word even in SET40 mode.
                let middle = i64::from((self.accumulators[source] >> 16) as i16);
                let high = i64::from(self.registers[0x1a + secondary] as i16);
                let scale = if self.registers[SR] & SR_MUL_MODIFY == 0 {
                    2
                } else {
                    1
                };
                if op & 0x0400 != 0 {
                    let sum = sign_40(self.accumulators[acc] + self.product());
                    self.store_arithmetic_result(acc, sum);
                }
                self.write_product(middle * high * scale);
                self.apply_extension(writes);
            }
            _ if op & 0xe700 == 0xc100 => {
                let writes = self.memory_extension(pc, op, mail, ram)?;
                let left = self.accumulators[usize::from((op >> 11) & 1)];
                let right =
                    i64::from(self.registers[0x1a + usize::from((op >> 12) & 1)] as i16) << 16;
                self.subtract_with_flags(left, right);
                self.apply_extension(writes);
            }
            _ if op & 0xfeff == 0x0280 => {
                let immediate = i64::from(self.fetch()? as i16) << 16;
                self.subtract_with_flags(self.accumulators[acc], immediate);
            }
            _ if matches!(op & 0xfeff, 0x02a0 | 0x02c0) => {
                let immediate = self.fetch()?;
                let result = ((self.accumulators[acc] >> 16) as u16) & immediate;
                self.set_flag(
                    SR_LOGIC_ZERO,
                    result == if op & 0x40 != 0 { immediate } else { 0 },
                );
            }
            _ if matches!(op & 0xfeff, 0x0220 | 0x0240 | 0x0260) => {
                let immediate = self.fetch()?;
                let middle = (self.accumulators[acc] >> 16) as u16;
                let result = match op & 0x0060 {
                    0x0020 => middle ^ immediate,
                    0x0040 => middle & immediate,
                    _ => middle | immediate,
                };
                self.set_middle_logic_result(acc, result);
            }
            _ => return Err(unsupported),
        }
        Ok(())
    }

    fn skip_instruction(&mut self) -> Result<(), DspFault> {
        let opcode = self.read_instruction(self.pc)?;
        self.pc = self.pc.wrapping_add(instruction_words(opcode));
        Ok(())
    }

    fn start_loop(&mut self, count: u16, block: bool) -> Result<(), DspFault> {
        let end = if block { self.fetch()? } else { self.pc };
        if count == 0 {
            self.pc = end;
            return self.skip_instruction();
        }
        self.stacks[CALL_STACK].push(self.pc);
        self.stacks[LOOP_END_STACK].push(end);
        self.stacks[LOOP_COUNT_STACK].push(count);
        Ok(())
    }

    fn finish_loop_iteration(&mut self) {
        self.stacks[LOOP_COUNT_STACK].top -= 1;
        if self.stacks[LOOP_COUNT_STACK].top != 0 {
            self.pc = self.stacks[CALL_STACK].top;
        } else {
            self.stacks[CALL_STACK].pop();
            self.stacks[LOOP_END_STACK].pop();
            self.stacks[LOOP_COUNT_STACK].pop();
        }
    }

    fn memory_extension(
        &mut self,
        pc: u16,
        opcode: u16,
        mail: &mut DspMailbox,
        ram: &mut WiiRam,
    ) -> Result<ExtensionWrites, DspFault> {
        let extension = opcode as u8;
        let address_register = usize::from(extension & 3);
        let address = self.registers[address_register];
        let step = if extension & 4 == 0 {
            AddressStep::Increment
        } else {
            AddressStep::Index
        };
        let advance = || {
            Some((
                address_register,
                self.advance_address(address_register, step),
            ))
        };
        match extension {
            0..=3 => Ok([None; 4]),
            4..=15 => {
                let address_step = match extension >> 2 {
                    1 => AddressStep::Decrement,
                    2 => AddressStep::Increment,
                    _ => AddressStep::Index,
                };
                Ok([
                    Some((
                        address_register,
                        self.advance_address(address_register, address_step),
                    )),
                    None,
                    None,
                    None,
                ])
            }
            0x10..=0x1f => {
                let source = 0x1c + usize::from(extension & 3);
                let destination = 0x18 + usize::from((extension >> 2) & 3);
                Ok([
                    Some((destination, self.read_register(source))),
                    None,
                    None,
                    None,
                ])
            }
            0x20..=0x3f => {
                let next = advance();
                let value = self.read_register(0x1c + usize::from((extension >> 3) & 3));
                self.write_data(pc, address, value, mail, ram)?;
                Ok([None, next, None, None])
            }
            0x40..=0x7f => {
                let next = advance();
                let destination = 0x18 + usize::from((extension >> 3) & 7);
                let value = self.read_data(pc, address, mail, ram)?;
                Ok([Some((destination, value)), next, None, None])
            }
            0x80..=0xbf => {
                let ar0 = self.registers[0];
                let ar3 = self.registers[3];
                let (load_address, store_address) = if extension & 2 == 0 {
                    (ar0, ar3)
                } else {
                    (ar3, ar0)
                };
                let source = ACM + usize::from(extension & 1);
                let destination = 0x18 + usize::from((extension >> 4) & 3);
                let stored = self.read_register(source);
                self.write_data(pc, store_address, stored, mail, ram)?;
                let loaded = self.read_data(pc, load_address, mail, ram)?;
                let ar3_step = if extension & 8 == 0 {
                    AddressStep::Increment
                } else {
                    AddressStep::Index
                };
                Ok([
                    Some((destination, loaded)),
                    Some((0, self.advance_address(0, step))),
                    Some((3, self.advance_address(3, ar3_step))),
                    None,
                ])
            }
            0xc0..=0xff => {
                let select = usize::from((extension >> 4) & 1);
                let (source, first, second) = if address_register == 3 {
                    (
                        usize::from((extension >> 5) & 1),
                        0x1a + select,
                        0x18 + select,
                    )
                } else {
                    (
                        address_register,
                        0x18 + usize::from((extension >> 5) & 1) * 2,
                        0x19 + select * 2,
                    )
                };
                let left_address = self.registers[source];
                let ar3 = self.registers[3];
                // The two read ports share the first address on the same 1 Kiword bank.
                let right_address = if left_address >> 10 == ar3 >> 10 {
                    left_address
                } else {
                    ar3
                };
                let left = self.read_data(pc, left_address, mail, ram)?;
                let right = self.read_data(pc, right_address, mail, ram)?;
                let next_ar3 = if extension & 8 == 0 {
                    AddressStep::Increment
                } else {
                    AddressStep::Index
                };
                Ok([
                    Some((first, left)),
                    Some((second, right)),
                    Some((source, self.advance_address(source, step))),
                    Some((3, self.advance_address(3, next_ar3))),
                ])
            }
        }
    }

    fn apply_extension(&mut self, writes: ExtensionWrites) {
        for (register, value) in writes.into_iter().flatten() {
            self.load_register(register, value);
        }
    }

    fn add_to_accumulator(&mut self, index: usize, right: i64) {
        let left = self.accumulators[index];
        let result = sign_40(left + right);
        self.accumulators[index] = result;
        self.result_flags(
            result,
            (left as u64) > (result as u64),
            ((left ^ result) & (right ^ result)) < 0,
            result != i64::from(result as i32),
            result >> 30,
        );
    }

    fn subtract_with_flags(&mut self, left: i64, right: i64) -> i64 {
        let result = sign_40(left - right);
        self.result_flags(
            result,
            (left as u64) >= (result as u64),
            ((left ^ result) & (-right ^ result)) < 0,
            result != i64::from(result as i32),
            result >> 30,
        );
        result
    }

    fn secondary_accumulator(&self, index: usize) -> i64 {
        let high = u32::from(self.registers[0x1a + index]);
        let low = u32::from(self.registers[0x18 + index]);
        i64::from(((high << 16) | low) as i32)
    }

    fn product(&self) -> i64 {
        let high = i64::from(self.registers[PRODH] as i8) << 32;
        let middle = i64::from(self.registers[PRODM]) + i64::from(self.registers[PRODM2]);
        high + (middle << 16) + i64::from(self.registers[PRODL])
    }

    fn write_product(&mut self, value: i64) {
        self.registers[PRODL] = value as u16;
        self.registers[PRODM] = (value >> 16) as u16;
        self.registers[PRODH] = (value >> 32) as u16 & 0xff;
        self.registers[PRODM2] = 0;
    }

    fn store_arithmetic_result(&mut self, index: usize, result: i64) {
        self.accumulators[index] = result;
        self.result_flags(
            result,
            false,
            false,
            result != i64::from(result as i32),
            result >> 30,
        );
    }

    fn advance_address(&self, register: usize, step: AddressStep) -> u16 {
        let address = u32::from(self.registers[register]);
        let wrap = u32::from(self.registers[register + 8]);
        let limit = (wrap | 1) << 1;
        match step {
            AddressStep::Hold => address as u16,
            AddressStep::Decrement => {
                let next = address + wrap;
                (if ((next ^ address) & limit) > wrap {
                    next.wrapping_sub(wrap + 1)
                } else {
                    next
                }) as u16
            }
            AddressStep::Increment => {
                let next = address + 1;
                (if (next ^ address) > limit {
                    next.wrapping_sub(wrap + 1)
                } else {
                    next
                }) as u16
            }
            AddressStep::Index => {
                self.advance_indexed_address(register, self.registers[register + 4] as i16)
            }
        }
    }

    fn advance_indexed_address(&self, register: usize, step: i16) -> u16 {
        let address = u32::from(self.registers[register]);
        let wrap = u32::from(self.registers[register + 8]);
        let limit = (wrap | 1) << 1;
        let offset = i32::from(step) as u32;
        let next = address.wrapping_add(offset);
        let changed = (next ^ address ^ offset) & limit;
        if step >= 0 && changed > wrap {
            next.wrapping_sub(wrap + 1) as u16
        } else if step < 0 && ((next.wrapping_add(wrap + 1) ^ next) & changed) <= wrap {
            next.wrapping_add(wrap + 1) as u16
        } else {
            next as u16
        }
    }

    fn short_address(&self, opcode: u16) -> u16 {
        (self.registers[CR] << 8) | (opcode & 0xff)
    }

    fn read_data(
        &mut self,
        pc: u16,
        address: u16,
        mail: &mut DspMailbox,
        ram: &WiiRam,
    ) -> Result<u16, DspFault> {
        match address {
            0x1000..=0x1fff => self
                .roms
                .as_ref()
                .map(|roms| roms.coefficients[usize::from(address & 0x07ff)])
                .ok_or(DspFault::Data { pc, address }),
            DMA_CONTROL => Ok(self.dma.control),
            DMA_LENGTH => Ok(0), // Transfers complete synchronously.
            DMA_DSP_ADDRESS => Ok(self.dma.dsp_address),
            DMA_CPU_HIGH => Ok((self.dma.cpu_address >> 16) as u16),
            DMA_CPU_LOW => Ok(self.dma.cpu_address as u16),
            DMA_MASK => Ok(self.dma.mask),
            ACCELERATOR_SAMPLE => {
                let stopped = self.accelerator.reads_stopped;
                let sample = self.accelerator.read_sample(ram);
                let format = self.accelerator.format;
                if let Some(report) = &mut self.dma.writebacks {
                    report.record_sample_read(pc, format, stopped, sample);
                }
                sample.ok_or(DspFault::Accelerator {
                    pc,
                    format,
                    sample_address: self.accelerator.current,
                })
            }
            0xfffc..=0xffff => Ok(mail.dsp_read(address as u8)),
            _ => self
                .data
                .get(usize::from(address))
                .copied()
                .or_else(|| self.accelerator.read_config(address))
                .ok_or(DspFault::Data { pc, address }),
        }
    }

    fn write_data(
        &mut self,
        pc: u16,
        address: u16,
        value: u16,
        mail: &mut DspMailbox,
        ram: &mut WiiRam,
    ) -> Result<(), DspFault> {
        match address {
            DMA_CONTROL => self.dma.control = value & !4,
            DMA_LENGTH => {
                self.dma
                    .transfer(pc, value, ram, &mut self.data, &mut self.instructions)?
            }
            DMA_DSP_ADDRESS => self.dma.dsp_address = value,
            DMA_CPU_HIGH => {
                self.dma.cpu_address = (self.dma.cpu_address & 0xffff) | (u32::from(value) << 16)
            }
            DMA_CPU_LOW => {
                self.dma.cpu_address = (self.dma.cpu_address & 0xffff_0000) | u32::from(value)
            }
            DMA_MASK => self.dma.mask = value,
            0xfffb => self.interrupt |= value & 1 != 0,
            0xfffc..=0xffff => mail.dsp_write(address as u8, value),
            _ => {
                if let Some(word) = self.data.get_mut(usize::from(address)) {
                    *word = value;
                } else if !self.accelerator.write_config(address, value) {
                    return Err(DspFault::Data { pc, address });
                }
            }
        }
        Ok(())
    }

    fn read_register(&mut self, reg: usize) -> u16 {
        match reg {
            0x0c..=0x0f => self.stacks[reg - 0x0c].pop(),
            0x10..=0x11 => (self.accumulators[reg - 0x10] >> 32) as u16,
            0x1c..=0x1d => self.accumulators[reg - 0x1c] as u16,
            0x1e..=0x1f => {
                let value = self.accumulators[reg - ACM];
                if self.registers[SR] & SR_40_BIT != 0 && value != i64::from(value as i32) {
                    if value < 0 { 0x8000 } else { 0x7fff }
                } else {
                    (value >> 16) as u16
                }
            }
            _ => self.registers[reg],
        }
    }

    fn load_register(&mut self, reg: usize, value: u16) {
        match reg {
            0x0c..=0x0f => self.stacks[reg - 0x0c].push(value),
            0x10..=0x11 => {
                let acc = &mut self.accumulators[reg - 0x10];
                *acc = (*acc & 0xffff_ffff) | (i64::from(value as i8) << 32);
            }
            CR | PRODH => self.registers[reg] = value & 0xff,
            SR => self.registers[SR] = value & !0x100,
            0x1c..=0x1d => {
                let acc = &mut self.accumulators[reg - 0x1c];
                *acc = (*acc & !0xffff) | i64::from(value);
            }
            0x1e..=0x1f => {
                let acc = &mut self.accumulators[reg - ACM];
                *acc = if self.registers[SR] & SR_40_BIT != 0 {
                    i64::from(value as i16) << 16
                } else {
                    (*acc & !0xffff_0000) | (i64::from(value) << 16)
                };
            }
            _ => self.registers[reg] = value,
        }
    }

    fn set_flag(&mut self, bit: u16, enabled: bool) {
        self.registers[SR] = (self.registers[SR] & !bit) | if enabled { bit } else { 0 };
    }

    fn set_middle_logic_result(&mut self, acc: usize, middle: u16) {
        let result = (self.accumulators[acc] & !0xffff_0000) | (i64::from(middle) << 16);
        self.accumulators[acc] = result;
        self.result_flags(
            i64::from(middle as i16),
            false,
            false,
            result != i64::from(result as i32),
            i64::from(middle >> 14),
        );
    }

    fn result_flags(&mut self, result: i64, carry: bool, overflow: bool, wide: bool, top: i64) {
        self.registers[SR] &= !0x3f;
        self.set_flag(SR_CARRY, carry);
        if overflow {
            self.registers[SR] |= SR_OVERFLOW | SR_STICKY;
        }
        self.set_flag(SR_ZERO, result == 0);
        self.set_flag(SR_SIGN, result < 0);
        self.set_flag(SR_WIDE, wide);
        self.set_flag(SR_TOP_EQUAL, matches!(top & 3, 0 | 3));
    }

    fn condition(&self, condition: u16) -> bool {
        let flags = self.registers[SR];
        let zero = flags & SR_ZERO != 0;
        let less = (flags & SR_SIGN != 0) != (flags & SR_OVERFLOW != 0);
        let condition_b = flags & (SR_WIDE | SR_TOP_EQUAL) == 0 || zero;
        match condition {
            0 => !less,
            1 => less,
            2 => !less && !zero,
            3 => less || zero,
            4 => !zero,
            5 => zero,
            6 => flags & SR_CARRY == 0,
            7 => flags & SR_CARRY != 0,
            8 => flags & SR_WIDE == 0,
            9 => flags & SR_WIDE != 0,
            10 => !condition_b,
            11 => condition_b,
            12 => flags & SR_LOGIC_ZERO == 0,
            13 => flags & SR_LOGIC_ZERO != 0,
            14 => flags & SR_OVERFLOW != 0,
            _ => true,
        }
    }
}

fn sign_40(value: i64) -> i64 {
    (value << 24) >> 24
}

fn round_product(product: i64) -> i64 {
    // Round to the nearest middle word, with ties to even. Dolphin
    // reports occasional one-unit hardware differences in that word.
    let rounding = 0x7fff + ((product >> 16) & 1);
    (product + rounding) & !0xffff
}

// A skipped instruction still consumes its immediate or address word.
fn instruction_words(opcode: u16) -> u16 {
    if matches!(opcode & 0xffe0, 0x0060 | 0x0080 | 0x00c0 | 0x00e0)
        || matches!(opcode & 0xff00, 0x1100 | 0x1600)
        || matches!(opcode & 0xfff0, 0x0290 | 0x02b0)
        || matches!(
            opcode & 0xfeff,
            0x0200 | 0x0220 | 0x0240 | 0x0260 | 0x0280 | 0x02a0 | 0x02c0
        )
    {
        2
    } else {
        1
    }
}

#[derive(Default)]
struct DspStack {
    top: u16,
    saved: [u16; 32],
    pointer: usize,
}

impl DspStack {
    fn push(&mut self, value: u16) {
        self.pointer = (self.pointer + 1) % self.saved.len();
        self.saved[self.pointer] = std::mem::replace(&mut self.top, value);
    }

    fn pop(&mut self) -> u16 {
        let value = std::mem::replace(&mut self.top, self.saved[self.pointer]);
        self.pointer = self.pointer.wrapping_sub(1) % self.saved.len();
        value
    }
}

#[derive(Default)]
struct DspAccelerator {
    coefficients: [i16; 16],
    format: u16,
    start: u32,
    end: u32,
    current: u32,
    pred_scale: u16,
    yn1: i16,
    yn2: i16,
    gain: i16,
    input: u16,
    reads_stopped: bool,
    sample_end_pending: bool,
}

impl DspAccelerator {
    const START_END_MASK: u32 = 0x3fff_ffff;
    const CURRENT_MASK: u32 = 0xbfff_ffff;

    fn read_sample(&mut self, ram: &WiiRam) -> Option<u16> {
        if self.reads_stopped {
            return Some(0);
        }
        if self.format == 0 {
            self.read_adpcm(ram)
        } else {
            self.read_pcm(ram)
        }
    }

    fn read_pcm(&mut self, ram: &WiiRam) -> Option<u16> {
        let shift = match self.format & !3 {
            0x0008 => 11,
            0x0018 => 0,
            0x0028 => 16,
            _ => return None,
        };
        let raw = match self.format & 3 {
            // The accelerator zero-extends the byte before applying signed gain.
            1 => ram.read(Self::aram_address(self.current), 1)? as i16,
            2 => ram.read(Self::aram_address(self.current.wrapping_mul(2)), 2)? as i16,
            _ => return None,
        };
        let predictor = usize::from(self.pred_scale >> 4) * 2;
        let scaled =
            |coefficient: i16, sample: i16| (i64::from(coefficient) * i64::from(sample)) >> shift;
        let decoded = (scaled(self.gain, raw)
            + scaled(self.coefficients[predictor], self.yn1)
            + scaled(self.coefficients[predictor + 1], self.yn2)) as i16;

        self.advance_sample(
            decoded,
            self.current.wrapping_add(1),
            self.current == self.end,
        );
        Some(decoded as u16)
    }

    fn read_adpcm(&mut self, ram: &WiiRam) -> Option<u16> {
        let packed = ram.read(Self::aram_address(self.current >> 1), 1)? as u8;
        let nibble = if self.current & 1 == 0 {
            packed >> 4
        } else {
            packed & 0x0f
        };
        let residual = i64::from(((nibble << 4) as i8) >> 4);
        let predictor = usize::from(self.pred_scale >> 4) * 2;
        let history = (0x400
            + i64::from(self.coefficients[predictor]) * i64::from(self.yn1)
            + i64::from(self.coefficients[predictor + 1]) * i64::from(self.yn2))
            >> 11;
        let decoded = ((residual << (self.pred_scale & 0x0f)) + history)
            .clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16;

        let next = self.current.wrapping_add(1);
        // End markers in the header slot loop without raising sample overflow.
        let aligned_end = self.end & !0x0f;
        let ended = self.current == self.end;
        let (next, ended) = match self.end & 0x0f {
            0 | 1 if next == aligned_end => (self.start + u32::from(self.end & 1 == 0), false),
            _ if next & 0x0f == 0 => {
                let header = ram.read(Self::aram_address(next >> 1), 1)? as u16;
                self.pred_scale = header & 0x7f;
                (next.wrapping_add(2), ended)
            }
            _ => (next, ended),
        };
        self.advance_sample(decoded, next, ended);
        Some(decoded as u16)
    }

    fn advance_sample(&mut self, decoded: i16, next: u32, ended: bool) {
        self.yn2 = self.yn1;
        self.yn1 = decoded;
        if ended {
            self.current = self.start;
            self.reads_stopped = true;
            self.sample_end_pending = true;
        } else {
            self.current = next & Self::CURRENT_MASK;
        }
    }

    fn aram_address(byte_address: u32) -> u32 {
        // Wii ARAM selects MEM1 or MEM2 using bit 28 of the byte address.
        if byte_address & 0x1000_0000 == 0 {
            byte_address & 0x01ff_ffff
        } else {
            0x1000_0000 | (byte_address & 0x03ff_ffff)
        }
    }

    fn read_config(&self, address: u16) -> Option<u16> {
        let shift = Self::half_shift(address);
        match address {
            0xffa0..=0xffaf => Some(self.coefficients[usize::from(address - 0xffa0)] as u16),
            0xffd1 => Some(self.format),
            0xffd4..=0xffd5 => Some((self.start >> shift) as u16),
            0xffd6..=0xffd7 => Some((self.end >> shift) as u16),
            0xffd8..=0xffd9 => Some((self.current >> shift) as u16),
            0xffda => Some(self.pred_scale),
            0xffdb => Some(self.yn1 as u16),
            0xffdc => Some(self.yn2 as u16),
            0xffde => Some(self.gain as u16),
            0xffdf => Some(self.input),
            _ => None,
        }
    }

    fn write_config(&mut self, address: u16, value: u16) -> bool {
        match address {
            0xffa0..=0xffaf => self.coefficients[usize::from(address - 0xffa0)] = value as i16,
            0xffd1 => self.format = value,
            0xffd4..=0xffd5 => {
                Self::write_half(&mut self.start, address, value, Self::START_END_MASK)
            }
            0xffd6..=0xffd7 => {
                Self::write_half(&mut self.end, address, value, Self::START_END_MASK)
            }
            0xffd8..=0xffd9 => {
                Self::write_half(&mut self.current, address, value, Self::CURRENT_MASK)
            }
            0xffda => self.pred_scale = value & 0x7f,
            0xffdb => self.yn1 = value as i16,
            0xffdc => {
                self.yn2 = value as i16;
                self.reads_stopped = false;
            }
            0xffde => self.gain = value as i16,
            0xffdf => self.input = value,
            _ => return false,
        }
        true
    }

    fn half_shift(address: u16) -> u16 {
        16 * (1 - (address & 1))
    }

    fn write_half(target: &mut u32, address: u16, value: u16, mask: u32) {
        let shift = Self::half_shift(address);
        *target = ((*target & !(0xffff << shift)) | (u32::from(value) << shift)) & mask;
    }
}

#[derive(Default)]
struct DspDma {
    control: u16,
    cpu_address: u32,
    dsp_address: u16,
    mask: u16,
    writebacks: Option<DspDmaWritebackReport>,
}

impl DspDma {
    fn transfer(
        &mut self,
        pc: u16,
        bytes: u16,
        ram: &mut WiiRam,
        data: &mut [u16],
        instructions: &mut [u16],
    ) -> Result<(), DspFault> {
        if bytes == 0 || self.mask != 0 {
            return Ok(());
        }
        let fault = DspFault::Dma {
            pc,
            cpu_address: self.cpu_address,
            dsp_address: self.dsp_address,
            bytes,
            control: self.control,
        };
        let data_to_cpu = self.control & 3 == 1;
        let memory = match self.control & 3 {
            0 | 1 => data,
            2 => instructions,
            _ => return Err(fault),
        };
        let bytes = usize::from(bytes);
        let start = usize::from(self.dsp_address);
        if bytes & 1 != 0 {
            return Err(fault);
        }
        let words = memory.get_mut(start..start + bytes / 2).ok_or(fault)?;
        if data_to_cpu {
            let target = ram.dma_bytes(self.cpu_address, bytes).ok_or(fault)?;
            for (out, word) in target.chunks_exact_mut(2).zip(words.iter()) {
                out.copy_from_slice(&word.to_be_bytes());
            }
            if let Some(report) = &mut self.writebacks {
                report.record(
                    DspDmaWriteback {
                        pc,
                        dsp_word: self.dsp_address,
                        physical_address: self.cpu_address & 0x3fff_ffff,
                        bytes: bytes as u16,
                        nonzero_words: words.iter().filter(|&&word| word != 0).count() as u16,
                        overlap_bytes: 0,
                        overlap_nonzero_words: 0,
                    },
                    target,
                );
            }
        } else {
            let input = ram.read_bytes(self.cpu_address, bytes).ok_or(fault)?;
            for (word, input) in words.iter_mut().zip(input.chunks_exact(2)) {
                *word = u16::from_be_bytes([input[0], input[1]]);
            }
            if let Some(report) = &mut self.writebacks {
                report.record_read(DspDmaRead {
                    pc,
                    dsp_word: self.dsp_address,
                    physical_address: self.cpu_address & 0x3fff_ffff,
                    bytes: bytes as u16,
                    nonzero_words: words.iter().filter(|&&word| word != 0).count() as u16,
                    instruction_memory: self.control & 3 == 2,
                });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires the local free DSP ROM pair in WII_RECOMP_DSP_ROM_DIR"]
    fn local_dsp_irom_mixes_fixed_volume_mono_and_stereo() {
        let directory = std::path::PathBuf::from(
            std::env::var_os("WII_RECOMP_DSP_ROM_DIR").expect("set WII_RECOMP_DSP_ROM_DIR"),
        );
        let roms = Arc::new(
            DspRoms::open(
                &directory.join("dsp_rom.bin"),
                &directory.join("dsp_coef.bin"),
            )
            .unwrap(),
        );
        let mut ram = WiiRam::default();
        let inputs = [0x0100_u16, 0x0180];
        let accumulation = [0x0300_u16, 0x0600];
        let outputs = [0x0500_u16, accumulation[1]];
        let gains = [0x4000_u16, 0xc000];
        let samples = [[-32_768_i16, -1, 1, 32_767], [32_767, 1, -1, -32_768]];
        let existing = |channel, index| {
            if channel == 0 {
                31 + index
            } else {
                -71 + 2 * index
            }
        };
        // Unsigned Q16 volume times signed input, rounded toward negative infinity.
        let contribution = |channel: usize, index: usize| {
            (i32::from(samples[channel][index % 4]) * i32::from(gains[channel])).div_euclid(65_536)
        };

        for (routine, channels) in [(0x81f9, 1), (0x80e7, 2)] {
            assert!(ram.write(0x0100, 4, 0x02bf_0000 | routine)); // CALL actual IROM.
            assert!(ram.write(0x0104, 2, 0x0021)); // HALT after return to IRAM.
            let mut core = DspCore::load(
                DspProgramUpload {
                    source: 0x0100,
                    length: 6,
                    destination: 0,
                    entry: 0,
                },
                &ram,
            )
            .unwrap();
            core.map_roms(Arc::clone(&roms));
            core.registers[SR] = SR_40_BIT | SR_MUL_MODIFY | SR_MUL_UNSIGNED;
            core.registers[..6].copy_from_slice(&[
                inputs[0],
                0x0200,
                accumulation[0],
                outputs[0],
                inputs[1],
                accumulation[1],
            ]);
            // Fixed-gain IROM routines skip these deliberately nonzero deltas.
            core.data[0x0200..0x0204].copy_from_slice(&[gains[0], 0x0123, gains[1], 0xfedc]);
            for channel in 0..2 {
                for index in 0..32 {
                    core.data[usize::from(inputs[channel]) + index] =
                        samples[channel][index % 4] as u16;
                    let offset = usize::from(accumulation[channel]) + index * 2;
                    let value = existing(channel, index as i32);
                    core.data[offset] = (value >> 16) as u16;
                    core.data[offset + 1] = value as u16;
                }
                core.data[usize::from(outputs[channel]) + 64] = 0x4567;
            }

            let mut mail = DspMailbox::default();
            for _ in 0..640 {
                core.step(&mut mail, &mut ram).unwrap();
                if core.halted {
                    break;
                }
            }
            assert!(core.halted, "IROM routine {routine:#06x} did not return");
            assert_eq!(core.pc, 2);
            for (channel, output) in outputs.into_iter().take(channels).enumerate() {
                for index in 0..32 {
                    let offset = usize::from(output) + index * 2;
                    let actual = (i32::from(core.data[offset] as i16) << 16)
                        | i32::from(core.data[offset + 1]);
                    let expected = existing(channel, index as i32) + contribution(channel, index);
                    assert_eq!(
                        actual, expected,
                        "IROM {routine:#06x}, channel {channel}, sample {index}"
                    );
                }
                assert_eq!(core.data[usize::from(output) + 64], 0x4567);
            }
            let last = channels - 1;
            assert_eq!(
                core.registers[..4],
                [
                    inputs[last] + 32,
                    0x0200 + 2 * channels as u16,
                    accumulation[last] + 64,
                    outputs[last] + 64
                ]
            );
            assert_eq!(core.registers[0x18], contribution(0, 31) as u16);
            let ax1_high = if channels == 1 {
                outputs[0] + 64
            } else {
                contribution(1, 31) as u16
            };
            assert_eq!(core.registers[0x1b], ax1_high);
        }
    }

    #[test]
    fn dsp_rom_address_spaces_stay_read_only_and_require_mapped_images() {
        let mut ram = WiiRam::default();
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 2,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        assert_eq!(
            core.read_instruction(0x8000),
            Err(DspFault::InstructionAddress(0x8000))
        );
        let coefficient_write_fault = DspFault::Data {
            pc: 0,
            address: 0x17ff,
        };
        assert_eq!(
            core.read_data(0, 0x17ff, &mut mail, &ram),
            Err(coefficient_write_fault)
        );

        core.map_roms(Arc::new(DspRoms {
            instructions: vec![0x0021; IROM_WORDS].into_boxed_slice(),
            coefficients: vec![0xcdef; COEFFICIENT_ROM_WORDS].into_boxed_slice(),
        }));
        assert_eq!(core.read_instruction(0x8fff), Ok(0x0021));
        assert_eq!(
            core.read_instruction(0x9000),
            Err(DspFault::InstructionAddress(0x9000))
        );
        assert_eq!(
            core.write_data(0, 0x17ff, 0xffff, &mut mail, &mut ram),
            Err(coefficient_write_fault)
        );
        assert_eq!(core.read_data(0, 0x17ff, &mut mail, &ram), Ok(0xcdef));
        assert_eq!(core.read_data(0, 0x1fff, &mut mail, &ram), Ok(0xcdef));
        core.dma.control = 2;
        core.dma.dsp_address = 0x8000;
        assert!(matches!(
            core.write_data(0, DMA_LENGTH, 2, &mut mail, &mut ram),
            Err(DspFault::Dma { .. })
        ));
        assert_eq!(core.read_instruction(0x8000), Ok(0x0021));
    }

    #[test]
    fn accelerator_trace_counts_stopped_reads_and_faults_without_recording_samples() {
        let mut ram = WiiRam::default();
        let mut mail = DspMailbox::default();
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 2,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        core.accelerator.format = 0x000a;
        core.accelerator.gain = 0x0800;
        core.accelerator.current = 0x200;
        core.accelerator.start = 0x200;
        core.accelerator.end = 0x202;
        assert!(ram.write(0x404, 2, 0x8102));
        assert_eq!(
            core.read_data(0x082e, ACCELERATOR_SAMPLE, &mut mail, &ram),
            Ok(0)
        );
        assert!(core.dma_writeback_report().is_none());

        core.enable_dma_writeback_report();
        assert_eq!(
            core.read_data(0x082f, ACCELERATOR_SAMPLE, &mut mail, &ram),
            Ok(0)
        );
        assert_eq!(
            core.read_data(0x0830, ACCELERATOR_SAMPLE, &mut mail, &ram),
            Ok(0x8102)
        );
        assert_eq!(
            core.read_data(0x0831, ACCELERATOR_SAMPLE, &mut mail, &ram),
            Ok(0)
        );
        assert!(core.accelerator.write_config(0xffdc, 0));
        core.accelerator.format = 0x1177;
        assert_eq!(
            core.read_data(0x0832, ACCELERATOR_SAMPLE, &mut mail, &ram),
            Err(DspFault::Accelerator {
                pc: 0x0832,
                format: 0x1177,
                sample_address: 0x200
            })
        );
        let report = core.dma_writeback_report().unwrap();
        assert_eq!(
            *report.sample_reads(),
            DspSampleReadStats {
                reads: 4,
                nonzero: 1,
                stopped: 1,
                faults: 1,
                first_pc: Some(0x082f),
                first_nonzero_pc: Some(0x0830),
            }
        );
        let mut formats = report.sample_formats();
        let (format, pcm) = formats.next().unwrap();
        assert_eq!(format, 0x000a);
        assert_eq!(
            (pcm.reads, pcm.nonzero, pcm.stopped, pcm.faults),
            (3, 1, 1, 0)
        );
        let (format, unsupported) = formats.next().unwrap();
        assert_eq!(format, 0x1177);
        assert_eq!(unsupported.faults, 1);
        assert_eq!(unsupported.first_pc, Some(0x0832));
        assert_eq!(unsupported.first_nonzero_pc, None);
        assert_eq!(formats.len(), 0);
        assert_eq!(report.unlisted_sample_format_reads(), 0);
    }

    #[test]
    fn accelerator_trace_keeps_aggregate_totals_after_the_format_table_fills() {
        let mut report = DspDmaWritebackReport::new();
        for format in 0..10 {
            report.record_sample_read(0x100, format, false, None);
        }
        report.record_sample_read(0x101, 0, false, Some(1));
        assert_eq!(report.sample_reads().reads, 11);
        assert_eq!(report.sample_reads().faults, 10);
        assert_eq!(report.sample_reads().first_nonzero_pc, Some(0x101));
        assert_eq!(report.unlisted_sample_format_reads(), 2);
        assert_eq!(report.sample_formats().len(), SAMPLE_TRACE_FORMAT_LIMIT);
        assert_eq!(report.sample_formats().next().unwrap().1.reads, 2);
    }

    #[test]
    fn ax_voice_setup_programs_accelerator_configuration_with_hardware_masks() {
        let mut ram = WiiRam::default();
        let mut configuration = vec![
            (0xffd1, 0xa5ca, 0xa5ca),
            (0xffd4, 0xffff, 0x3fff),
            (0xffd5, 0x1234, 0x1234),
            (0xffd6, 0xc123, 0x0123),
            (0xffd7, 0xa5a5, 0xa5a5),
            (0xffd8, 0xffff, 0xbfff),
            (0xffd9, 0xfedc, 0xfedc),
        ];
        configuration.extend((0..16_u16).map(|index| {
            let value = 0x8001 + index * 17;
            (0xffa0 + index, value, value)
        }));
        configuration.extend([
            (0xffde, 0x8000, 0x8000),
            (0xffda, 0xffc5, 0x0045),
            (0xffdb, 0xdead, 0xdead),
            (0xffdc, 0xbeef, 0xbeef),
            (0xffdf, 0xf00d, 0xf00d),
        ]);

        let mut program = vec![0x0092, 0x00ff, 0x0082, 0x0200];
        for &(address, _, _) in &configuration {
            // AX's 08df–0913 prefix uses LRRI AC0.M and SRS through CR=0xff.
            program.extend([0x195e, 0x2e00 | (address & 0xff)]);
        }
        for (index, word) in program.iter().copied().enumerate() {
            assert!(ram.write(0x100 + index as u32 * 2, 2, u32::from(word)));
        }
        let upload = DspProgramUpload {
            source: 0x100,
            length: program.len() as u16 * 2,
            destination: 0x08dc,
            entry: 0x08dc,
        };
        let mut core = DspCore::load(upload, &ram).unwrap();
        let mut mail = DspMailbox::default();
        for (slot, &(_, value, _)) in configuration.iter().enumerate() {
            core.data[0x200 + slot] = value;
        }
        for _ in 0..2 + 2 * configuration.len() {
            core.step(&mut mail, &mut ram).unwrap();
        }
        assert_eq!(core.pc, 0x08dc + program.len() as u16);
        assert_eq!(usize::from(core.registers[2]), 0x200 + configuration.len());
        for &(address, _, expected) in &configuration {
            assert_eq!(
                core.read_data(core.pc, address, &mut mail, &ram),
                Ok(expected),
                "{address:#06x}"
            );
        }
        assert_eq!(core.accelerator.start, 0x3fff_1234);
        assert_eq!(core.accelerator.end, 0x0123_a5a5);
        assert_eq!(core.accelerator.current, 0xbfff_fedc);
        assert_eq!(core.accelerator.coefficients[0], -32_767);
        assert_eq!(core.accelerator.gain, i16::MIN);

        for address in [0xffd2, 0xffd3] {
            let fault = Err(DspFault::Data {
                pc: core.pc,
                address,
            });
            assert_eq!(core.read_data(core.pc, address, &mut mail, &ram), fault);
            assert_eq!(
                core.write_data(core.pc, address, 0x1234, &mut mail, &mut ram),
                fault.map(|_| ())
            );
        }
        let mut reset = DspCore::load(upload, &ram).unwrap();
        for &(address, _, _) in &configuration {
            assert_eq!(reset.read_data(reset.pc, address, &mut mail, &ram), Ok(0));
        }
    }

    #[test]
    fn ax_sample_read_loops_after_the_last_pcm16_word_and_vectors_when_enabled() {
        let mut ram = WiiRam::default();
        let mut mail = DspMailbox::default();
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 2,
                destination: 0,
                entry: 0x082e,
            },
            &ram,
        )
        .unwrap();
        // AX reads AX0.H through AR2 at PC 0x082e.
        core.instructions[0x082e..0x0832].fill(0x185a);
        core.instructions[0x000a] = 0x16dc; // SI @0xffdc, #0, reseed YN2.
        core.instructions[0x000b] = 0;
        core.instructions[0x000c] = 0x02ff; // RTI.
        core.registers[2] = ACCELERATOR_SAMPLE;
        core.registers[SR] &= !SR_INT_ENABLE;
        // ARAM mirrors MEM2 and selects it with the byte address's bit 28.
        for (address, value) in [
            (0xffd1, 0x000a),
            (0xffd4, 0x0a00),
            (0xffd5, 0x0120),
            (0xffd6, 0x0a00),
            (0xffd7, 0x0121),
            (0xffd8, 0x0a00),
            (0xffd9, 0x0120),
            (0xffde, 0x0800),
        ] {
            core.write_data(core.pc, address, value, &mut mail, &mut ram)
                .unwrap();
        }
        assert!(ram.write(0x1000_0240, 2, 0x1234));
        assert!(ram.write(0x1000_0242, 2, 0x817f));
        core.step(&mut mail, &mut ram).unwrap();
        assert_eq!(core.registers[0x1a], 0x1234);
        assert_eq!(core.accelerator.current, 0x0a00_0121);
        core.step(&mut mail, &mut ram).unwrap();
        assert_eq!(core.registers[0x1a], 0x817f);
        assert_eq!(core.accelerator.yn1, 0x817f_u16 as i16);
        assert_eq!(core.accelerator.yn2, 0x1234);
        assert_eq!(core.accelerator.current, 0x0a00_0120);
        core.step(&mut mail, &mut ram).unwrap();
        assert_eq!(core.registers[0x1a], 0);
        assert!(core.accelerator.sample_end_pending);
        assert_eq!(core.accelerator.current, 0x0a00_0120);

        core.registers[SR] |= SR_INT_ENABLE | SR_CARRY;
        core.step(&mut mail, &mut ram).unwrap();
        assert_eq!(core.pc, 0x000c);
        assert_eq!(core.registers[SR], SR_CARRY);
        assert_eq!(core.accelerator.yn2, 0);
        assert!(!core.accelerator.sample_end_pending);
        core.step(&mut mail, &mut ram).unwrap();
        assert_eq!(core.pc, 0x0831);
        assert_eq!(core.registers[SR], SR_INT_ENABLE | SR_CARRY);
        core.step(&mut mail, &mut ram).unwrap();
        assert_eq!(core.registers[0x1a], 0x1234);
    }

    #[test]
    fn pcm16_uses_signed_gain_and_predictor_and_faults_without_mapped_samples() {
        let mut ram = WiiRam::default();
        assert!(ram.write(0x0000_0240, 2, 0xfff3));
        let mut accelerator = DspAccelerator {
            format: 0x000a,
            current: 0x8100_0120, // MEM1 byte address mirrors to 0x240.
            pred_scale: 0x20,
            yn1: -5,
            yn2: 3,
            gain: -1024,
            ..DspAccelerator::default()
        };
        accelerator.coefficients[4] = 1024;
        accelerator.coefficients[5] = -2048;
        // Each product is shifted independently: 6 - 3 - 3.
        assert_eq!(accelerator.read_sample(&ram), Some(0));
        assert_eq!((accelerator.yn1, accelerator.yn2), (0, -5));
        assert_eq!(accelerator.current, 0x8100_0121);
        accelerator.current = 0x00c0_0000; // Unbacked MEM1 above the real 24 MiB.
        assert_eq!(accelerator.read_sample(&ram), None);
        assert_eq!(accelerator.current, 0x00c0_0000);
        assert_eq!((accelerator.yn1, accelerator.yn2), (0, -5));
        accelerator.format = 0x0003; // Invalid accelerator sample width.
        accelerator.current = 0x0120;
        assert_eq!(accelerator.read_sample(&ram), None);
        assert_eq!(accelerator.current, 0x0120);
    }

    #[test]
    fn pcm8_uses_byte_addresses_zero_extension_and_the_configured_gain() {
        let mut ram = WiiRam::default();
        assert!(ram.write(0x1000_1235, 1, 0xf3));
        assert!(ram.write(0x1000_1236, 1, 0x81));
        let mut accelerator = DspAccelerator {
            format: 0x0019,
            start: 0x1400_1235,
            end: 0x1400_1236,
            current: 0x1400_1235,
            gain: 1,
            ..DspAccelerator::default()
        };
        assert_eq!(accelerator.read_sample(&ram), Some(0x00f3));
        assert_eq!(accelerator.current, 0x1400_1236);
        accelerator.gain = 0x0100;
        assert_eq!(accelerator.read_sample(&ram), Some(0x8100));
        assert_eq!(accelerator.current, 0x1400_1235);
        assert_eq!((accelerator.yn1, accelerator.yn2), (-32_512, 0x00f3));
        assert!(accelerator.sample_end_pending);
        assert_eq!(accelerator.read_sample(&ram), Some(0));
    }

    #[test]
    fn adpcm_decodes_high_then_low_nibble_with_signed_prediction_and_history() {
        let mut ram = WiiRam::default();
        assert!(ram.write(0x1000_0101, 1, 0x3e));
        let mut accelerator = DspAccelerator {
            start: 0x2000_0202,
            current: 0x2000_0202,
            end: 0x2000_0203,
            pred_scale: 0x21,
            yn1: 3,
            yn2: -2,
            ..DspAccelerator::default()
        };
        accelerator.coefficients[4] = 1024;
        accelerator.coefficients[5] = -2048;
        assert_eq!(accelerator.read_sample(&ram), Some(10));
        assert_eq!(accelerator.current, 0x2000_0203);
        assert_eq!(accelerator.read_sample(&ram), Some(0xfffe));
        assert_eq!((accelerator.yn1, accelerator.yn2), (-2, 10));
        assert_eq!(accelerator.current, 0x2000_0202);
        assert!(accelerator.sample_end_pending);
        assert_eq!(accelerator.read_sample(&ram), Some(0));
    }

    #[test]
    fn adpcm_reads_the_next_frame_header_and_saturates_both_extremes() {
        let mut ram = WiiRam::default();
        for (address, byte) in [(0x107, 0x07), (0x108, 0x3f), (0x109, 0x80)] {
            assert!(ram.write(address, 1, byte));
        }
        let mut accelerator = DspAccelerator {
            start: 0x0202,
            current: 0x020f,
            end: 0x023f,
            pred_scale: 0x0f,
            ..DspAccelerator::default()
        };
        assert_eq!(accelerator.read_sample(&ram), Some(0x7fff));
        assert_eq!(accelerator.pred_scale, 0x3f);
        assert_eq!(accelerator.current, 0x0212);
        assert_eq!(accelerator.read_sample(&ram), Some(0x8000));
        assert_eq!((accelerator.yn1, accelerator.yn2), (i16::MIN, i16::MAX));
        assert_eq!(accelerator.current, 0x0213);
        assert!(!accelerator.sample_end_pending);

        accelerator.current = 0x020f;
        accelerator.end = 0x020f;
        accelerator.pred_scale = 0x0f;
        assert_eq!(accelerator.read_sample(&ram), Some(0x7fff));
        assert_eq!(accelerator.pred_scale, 0x3f);
        assert_eq!(accelerator.current, 0x0202);
        assert!(accelerator.sample_end_pending);
    }

    #[test]
    fn adpcm_header_end_markers_loop_without_loading_a_header_or_raising_overflow() {
        let mut ram = WiiRam::default();
        assert!(ram.write(0x107, 1, 0x03));
        assert!(ram.write(0x108, 1, 0x7f));
        for (end, next) in [(0x0210, 0x0203), (0x0211, 0x0202)] {
            let mut accelerator = DspAccelerator {
                start: 0x0202,
                current: 0x020f,
                end,
                pred_scale: 0x21,
                yn1: 17,
                ..DspAccelerator::default()
            };
            assert_eq!(accelerator.read_sample(&ram), Some(6));
            assert_eq!(accelerator.current, next);
            assert_eq!(accelerator.pred_scale, 0x21);
            assert_eq!((accelerator.yn1, accelerator.yn2), (6, 17));
            assert!(!accelerator.sample_end_pending);
            assert!(!accelerator.reads_stopped);
        }
    }

    #[test]
    fn resort_subax_subtracts_the_full_signed_ax_and_uses_40_bit_status() {
        let mut ram = WiiRam::default();
        assert!(ram.write(0x100, 2, 0x5a00)); // Resort cubic SRC at DSP PC 0x0749.
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 2,
                destination: 0x0749,
                entry: 0x0749,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        let modes = SR_40_BIT | SR_MUL_UNSIGNED | SR_LOGIC_ZERO;
        for (left, operand, expected, flags) in [
            (0x1_0000, -0x1_8001_i32, 0x2_8001, SR_TOP_EQUAL),
            (0x1_0001, 0x1_0001, 0, SR_CARRY | SR_ZERO | SR_TOP_EQUAL),
            (
                0x7f_ffff_ffff,
                -1,
                -0x80_0000_0000,
                SR_SIGN | SR_OVERFLOW | SR_STICKY | SR_WIDE | SR_TOP_EQUAL,
            ),
        ] {
            core.pc = 0x0749;
            core.registers[SR] = modes;
            core.accumulators = [left, 123];
            core.registers[0x19] = operand as u16;
            core.registers[0x1b] = (operand >> 16) as u16;
            core.step(&mut mail, &mut ram).unwrap();
            assert_eq!(core.pc, 0x074a);
            assert_eq!(core.accumulators, [expected, 123]);
            assert_eq!(core.registers[SR], modes | flags);
        }
    }

    #[test]
    fn subax_and_parallel_move_both_use_the_previous_register_values() {
        let mut ram = WiiRam::default();
        assert!(ram.write(0x100, 2, 0x5919)); // SUBAX AC1, AX0 + MV AX0.H, AC1.L.
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 2,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        core.accumulators = [123, 0x2_0042];
        core.registers[0x18] = 0x0013;
        core.registers[0x1a] = 1;

        core.step(&mut mail, &mut ram).unwrap();
        assert_eq!(core.accumulators, [123, 0x1_002f]);
        assert_eq!(core.registers[0x1a], 0x0042);
        assert_eq!(core.registers[SR], SR_INT_ENABLE | SR_CARRY | SR_TOP_EQUAL);
    }

    #[test]
    fn ax_voice_subr_sign_extends_the_register_and_addarn_uses_selected_signed_indices() {
        let mut ram = WiiRam::default();
        assert!(ram.write(0x100, 4, 0x5000_001f));
        assert!(ram.write(0x104, 4, 0x5758_0016));
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 8,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        let modes = SR_40_BIT | SR_STICKY | SR_LOGIC_ZERO;
        core.registers[SR] = modes | SR_CARRY | SR_OVERFLOW;
        core.registers[0x18] = 0x8000;
        core.registers[3] = 0x0203;
        core.registers[7] = 2;
        core.registers[11] = 3;

        core.step(&mut mail, &mut ram).unwrap(); // 0825 SUBR AC0, AX0.L (0x5000).
        assert_eq!(core.accumulators[0], 0x8000_0000);
        assert_eq!(core.registers[SR], modes | SR_WIDE);
        core.step(&mut mail, &mut ram).unwrap(); // 082b ADDARN AR3, IX3 (0x001f).
        assert_eq!(core.registers[3], 0x0201);
        assert_eq!(core.registers[7], 2);
        assert_eq!(core.registers[SR], modes | SR_WIDE);

        core.registers[0] = 0x200;
        core.registers[0x1b] = 1;
        core.accumulators[1] = 0x1_0000;
        core.data[0x200] = 0x8000;
        core.step(&mut mail, &mut ram).unwrap(); // SUBR AC1, AX1.H with AX1.H reloaded in parallel.
        assert_eq!(core.accumulators[1], 0);
        assert_eq!(core.registers[0x1b], 0x8000);
        assert_eq!(
            core.registers[SR],
            modes | SR_CARRY | SR_ZERO | SR_TOP_EQUAL
        );

        core.registers[2] = 0x0300;
        core.registers[5] = 0xffff;
        core.registers[6] = 7;
        core.registers[10] = 3;
        core.step(&mut mail, &mut ram).unwrap(); // ADDARN AR2, IX1, not IX2.
        assert_eq!(core.pc, 4);
        assert_eq!(core.registers[2], 0x0303);
        assert_eq!(
            core.registers[SR],
            modes | SR_CARRY | SR_ZERO | SR_TOP_EQUAL
        );
    }

    #[test]
    fn dma_read_trace_counts_aux_input_and_bounds_recent_data_and_instruction_reads() {
        let mut ram = WiiRam::default();
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 2,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        let source = 0x1000_2000;
        assert!(ram.write(source, 4, 0x0000_1234));
        assert!(ram.write(source + 4, 4, 0xffff_0000));
        core.dma.cpu_address = source | 0x8000_0000;
        core.dma.dsp_address = 0x0820;
        core.write_data(0x0690, DMA_LENGTH, 0x0480, &mut mail, &mut ram)
            .unwrap();
        assert!(core.dma_writeback_report().is_none());

        core.enable_dma_writeback_report();
        core.write_data(0x0690, DMA_LENGTH, 0x0480, &mut mail, &mut ram)
            .unwrap();
        assert_eq!(&core.data[0x0820..0x0824], &[0, 0x1234, 0xffff, 0]);
        let first = core
            .dma_writeback_report()
            .unwrap()
            .recent_reads()
            .next()
            .copied();
        assert_eq!(
            first,
            Some(DspDmaRead {
                pc: 0x0690,
                dsp_word: 0x0820,
                physical_address: source,
                bytes: 0x0480,
                nonzero_words: 2,
                instruction_memory: false,
            })
        );

        core.dma.cpu_address = source | 0xc000_0000;
        core.dma.dsp_address = 0x0300;
        core.dma.control = 2;
        for pc in 1..=65_u16 {
            core.write_data(0x0690 + pc, DMA_LENGTH, 8, &mut mail, &mut ram)
                .unwrap();
        }
        assert_eq!(&core.instructions[0x0300..0x0304], &[0, 0x1234, 0xffff, 0]);
        core.write_data(0x1700, DMA_LENGTH, 0, &mut mail, &mut ram)
            .unwrap();
        core.dma.mask = 1;
        core.write_data(0x1701, DMA_LENGTH, 8, &mut mail, &mut ram)
            .unwrap();
        core.dma.mask = 0;
        core.dma.cpu_address = 0x3fff_ffff;
        assert!(
            core.write_data(0x1702, DMA_LENGTH, 8, &mut mail, &mut ram)
                .is_err()
        );

        let report = core.dma_writeback_report().unwrap();
        assert_eq!(report.total_transfers, 0);
        assert_eq!(report.total_read_transfers, 66);
        assert_eq!(report.total_read_bytes, 0x0480 + 65 * 8);
        assert_eq!(report.total_read_nonzero_words, 66 * 2);
        assert_eq!(report.recent_reads().len(), 64);
        assert_eq!(report.recent_reads().next().unwrap().pc, 0x0692);
        assert_eq!(
            report.recent_reads().next_back().copied(),
            Some(DspDmaRead {
                pc: 0x0690 + 65,
                dsp_word: 0x0300,
                physical_address: source,
                bytes: 8,
                nonzero_words: 2,
                instruction_memory: true,
            })
        );
    }

    #[test]
    fn pal_dec_wraps_the_full_accumulator_and_stores_the_pre_instruction_middle_word() {
        let mut ram = WiiRam::default();
        assert!(ram.write(0x100, 4, 0x7a00_7b39));
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 4,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        let modes = SR_40_BIT | SR_MUL_MODIFY | SR_LOGIC_ZERO;
        for (value, result, flags) in [
            (0x1_0000, 0xffff, SR_CARRY | SR_TOP_EQUAL),
            (1, 0, SR_CARRY | SR_ZERO | SR_TOP_EQUAL),
            (0, -1, SR_SIGN | SR_TOP_EQUAL),
            (
                -0x80_0000_0000,
                0x7f_ffff_ffff,
                SR_CARRY | SR_OVERFLOW | SR_STICKY | SR_WIDE | SR_TOP_EQUAL,
            ),
        ] {
            core.pc = 0;
            core.accumulators = [value, 0x1_0000];
            core.registers[SR] = modes | SR_CARRY | SR_OVERFLOW;
            core.step(&mut mail, &mut ram).unwrap(); // Exact PAL DEC AC0 (0x7a00).
            assert_eq!(core.pc, 1);
            assert_eq!(core.accumulators, [result, 0x1_0000]);
            assert_eq!(core.registers[SR], modes | flags);
        }

        core.registers[1] = 0x200;
        core.step(&mut mail, &mut ram).unwrap(); // DEC AC1 with parallel AC1.M store.
        assert_eq!(core.pc, 2);
        assert_eq!(core.accumulators, [0x7f_ffff_ffff, 0xffff]);
        assert_eq!(core.data[0x200], 1);
        assert_eq!(core.registers[1], 0x201);
        assert_eq!(
            core.registers[SR],
            modes | SR_CARRY | SR_TOP_EQUAL | SR_STICKY
        );
    }

    #[test]
    fn ax_mulc_and_mulcac_use_signed_raw_operands_and_the_old_product() {
        let mut ram = WiiRam::default();
        assert!(ram.write(0x100, 4, 0xd000_d400));
        assert!(ram.write(0x104, 4, 0xdc31_d431));
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 8,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        let source = 0x12_fffe_34cd; // Raw AC1.M is -2, despite saturated reads yielding 0x7fff.
        core.accumulators = [0x7f_ffff_0002, source];
        core.registers[0x1a] = 0x8001;
        core.registers[0x1b] = 0x8000;
        core.registers[1] = 0x200;
        let modes = SR_MUL_MODIFY | SR_MUL_UNSIGNED | SR_40_BIT | SR_STICKY | SR_LOGIC_ZERO;
        let initial = modes | SR_CARRY | SR_OVERFLOW;
        core.registers[SR] = initial;

        core.step(&mut mail, &mut ram).unwrap(); // MULC AC1.M, AX0.H (0xd000).
        assert_eq!(core.product(), 65_534);
        assert_eq!(&core.registers[PRODL..=PRODM2], &[0xfffe, 0, 0, 0]);
        assert_eq!(core.accumulators, [0x7f_ffff_0002, source]);
        assert_eq!(core.registers[SR], initial);

        core.step(&mut mail, &mut ram).unwrap(); // MULCAC AC1.M, AX0.H, AC0 (0xd400).
        assert_eq!(core.accumulators, [-0x80_0000_0000, source]);
        assert_eq!(core.product(), 65_534);
        assert_eq!(core.registers[SR], modes | SR_SIGN | SR_WIDE | SR_TOP_EQUAL);

        core.accumulators[0] = -0x1_0000;
        core.step(&mut mail, &mut ram).unwrap(); // MULCAC with AX1.H and parallel AC0.M store.
        assert_eq!(core.accumulators, [-2, source]);
        assert_eq!(core.product(), 65_536);
        assert_eq!(core.data[0x200], 0xffff);
        assert_eq!(core.registers[1], 0x201);
        assert_eq!(core.registers[SR], modes | SR_SIGN | SR_TOP_EQUAL);

        core.registers[SR] &= !SR_MUL_MODIFY; // M2 doubles the new product only.
        core.step(&mut mail, &mut ram).unwrap(); // The second PAL loop form (0xd431).
        assert_eq!(core.pc, 4);
        assert_eq!(core.accumulators, [65_534, source]);
        assert_eq!(core.product(), 131_068);
        assert_eq!(&core.registers[PRODL..=PRODM2], &[0xfffc, 1, 0, 0]);
        assert_eq!(core.data[0x201], 0xffff);
        assert_eq!(core.registers[1], 0x202);
        assert_eq!(core.registers[SR], (modes & !SR_MUL_MODIFY) | SR_TOP_EQUAL);
    }

    #[test]
    fn pal_subtracts_the_other_40_bit_accumulator_and_preserves_parallel_inputs() {
        let mut ram = WiiRam::default();
        assert!(ram.write(0x100, 4, 0x5d00_5d39));
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 4,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        let modes = SR_MUL_MODIFY | SR_40_BIT | SR_LOGIC_ZERO;
        for (left, right, expected, flags) in [
            (-1, -1, 0, SR_CARRY | SR_ZERO | SR_TOP_EQUAL),
            (0, 1, -1, SR_SIGN | SR_TOP_EQUAL),
            (0x1_0001, 0x1_0000, 1, SR_CARRY | SR_TOP_EQUAL),
            (
                -0x80_0000_0000,
                1,
                0x7f_ffff_ffff,
                SR_CARRY | SR_OVERFLOW | SR_STICKY | SR_WIDE | SR_TOP_EQUAL,
            ),
            (
                0x7f_ffff_ffff,
                -1,
                -0x80_0000_0000,
                SR_OVERFLOW | SR_STICKY | SR_SIGN | SR_WIDE | SR_TOP_EQUAL,
            ),
        ] {
            core.pc = 0;
            core.accumulators = [right, left];
            core.registers[SR] = modes | SR_CARRY | SR_OVERFLOW;
            core.step(&mut mail, &mut ram).unwrap(); // PAL SUB AC1, AC0 (0x5d00).
            assert_eq!(core.pc, 1);
            assert_eq!(core.accumulators, [right, expected]);
            assert_eq!(core.registers[SR], modes | flags);
        }

        core.accumulators = [0x1_0001, 0x3_beef];
        core.registers[1] = 0x200;
        core.step(&mut mail, &mut ram).unwrap(); // The store sees the pre-subtraction AC1.M.
        assert_eq!(core.pc, 2);
        assert_eq!(core.accumulators, [0x1_0001, 0x2_beee]);
        assert_eq!(
            core.registers[SR],
            modes | SR_CARRY | SR_STICKY | SR_TOP_EQUAL
        );
        assert_eq!(core.data[0x200], 3);
        assert_eq!(core.registers[1], 0x201);
    }

    #[test]
    fn ax_stereo_staging_saturates_and_interleaves_right_then_left() {
        const ENTRY: u16 = 0x07a4;
        const FRAMES: usize = 96;
        const RIGHT: usize = 0x00c0;
        const LEFT: usize = 0;
        const STAGING: usize = 0x0400;
        const CASES: [(i32, i32, [u16; 2]); 6] = [
            (0x1234, -0x4321, [0x1234, 0xbcdf]),
            (32_767, -32_768, [0x7fff, 0x8000]),
            (32_768, -32_769, [0x7fff, 0x8000]),
            (-32_769, 32_768, [0x8000, 0x7fff]),
            (-75_000, 85_000, [0x8000, 0x7fff]),
            (-1, 0, [0xffff, 0]),
        ];
        let mut ram = WiiRam::default();
        // Exact instruction encodings from AX stereo staging, with synthetic
        // sample data supplied separately below.
        let program = [
            0x0081, 0x0400, // LRI AR1, staging.
            0x0083, 0x0000, // LRI AR3, left channel.
            0x0082, 0x00c0, // LRI AR2, right channel.
            0x8f00, 0x8100, // SET40 and clear AC0.
            0x1160, 0x07b3, // BLOOPI 96.
            0x8972, 0x195c, 0xf07b, 0x197d, 0xf131, 0x8139,
        ];
        for (index, word) in program.iter().copied().enumerate() {
            assert!(ram.write(0x100 + index as u32 * 2, 2, word));
        }
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: program.len() as u16 * 2,
                destination: ENTRY,
                entry: ENTRY,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        for frame in 0..FRAMES {
            let (right, left, _) = CASES[frame % CASES.len()];
            for (sample, bank) in [(right, RIGHT), (left, LEFT)] {
                core.data[bank + 2 * frame] = (sample >> 16) as u16;
                core.data[bank + 2 * frame + 1] = sample as u16;
            }
        }
        core.data[STAGING - 1] = 0xdead;
        core.data[STAGING + FRAMES * 2] = 0xbeef;

        // Six setup instructions and six instructions per stereo frame.
        for _ in 0..6 + FRAMES * 6 {
            core.step(&mut mail, &mut ram).unwrap();
        }
        assert_eq!(core.pc, 0x07b4);
        assert_eq!(&core.registers[1..4], &[0x04c0, 0x0180, 0x00c0]);
        assert_eq!(core.data[STAGING - 1], 0xdead);
        assert_eq!(core.data[STAGING + FRAMES * 2], 0xbeef);
        for (frame, packed) in core.data[STAGING..STAGING + FRAMES * 2]
            .chunks_exact(2)
            .enumerate()
        {
            assert_eq!(packed, CASES[frame % CASES.len()].2, "frame {frame}");
        }
    }

    #[test]
    fn dma_writeback_intersections_follow_buffer_changes_and_count_only_written_overlap() {
        let mut ram = WiiRam::default();
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 2,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        let first = 0x1000_2000;
        let second = first + 32;
        core.data[0x200..0x204].copy_from_slice(&[0x8000, 0x00ff, 0x0044, 0x5000]);
        core.dma.control = 1;
        core.dma.dsp_address = 0x200;
        core.dma.cpu_address = first | 0x8000_0000;

        core.set_dma_writeback_monitor(Some(first..first + 8));
        core.enable_dma_writeback_report();
        core.write_data(1, DMA_LENGTH, 8, &mut mail, &mut ram)
            .unwrap();
        assert_eq!(core.dma_writeback_report().unwrap().overlap_transfers, 0);

        core.set_dma_writeback_monitor(Some(first + 1..first + 5));
        core.write_data(2, DMA_LENGTH, 8, &mut mail, &mut ram)
            .unwrap();
        assert_eq!(ram.read(first, 4), Some(0x8000_00ff));
        // Only the middle complete word has an in-range nonzero byte.
        let partial = *core
            .dma_writeback_report()
            .unwrap()
            .recent()
            .next_back()
            .unwrap();
        assert_eq!(
            (partial.overlap_bytes, partial.overlap_nonzero_words),
            (4, 1)
        );

        core.set_dma_writeback_monitor(Some(second..second + 4));
        core.write_data(3, DMA_LENGTH, 8, &mut mail, &mut ram)
            .unwrap();
        core.dma.cpu_address = second | 0xc000_0000;
        core.write_data(4, DMA_LENGTH, 8, &mut mail, &mut ram)
            .unwrap();
        core.set_dma_writeback_monitor(None);
        core.write_data(5, DMA_LENGTH, 8, &mut mail, &mut ram)
            .unwrap();

        let report = core.dma_writeback_report().unwrap();
        assert_eq!(report.total_transfers, 5);
        assert_eq!(report.overlap_transfers, 2);
        assert_eq!(report.overlap_bytes, 8);
        assert_eq!(report.overlap_nonzero_words, 3);
        let entries: Vec<_> = report
            .recent()
            .map(|entry| (entry.pc, entry.overlap_bytes, entry.overlap_nonzero_words))
            .collect();
        assert_eq!(
            entries,
            [(1, 0, 0), (2, 4, 1), (3, 0, 0), (4, 4, 2), (5, 0, 0)]
        );
    }

    #[test]
    fn pal_lsl16_wraps_to_40_bits_and_keeps_parallel_store_inputs() {
        let mut ram = WiiRam::default();
        assert!(ram.write(0x100, 4, 0xf000_f139));
        assert!(ram.write(0x104, 2, 0xf500));
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 6,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        let preserved = SR_STICKY | SR_40_BIT | SR_LOGIC_ZERO;
        for (value, result, flags) in [
            (0x12_3456_789a, 0x56_789a_0000, SR_WIDE),
            (-1, -0x1_0000, SR_SIGN | SR_TOP_EQUAL),
            (0x01_0000_0000, 0, SR_ZERO | SR_TOP_EQUAL),
        ] {
            core.pc = 0;
            core.accumulators = [value, -0x1_2345];
            core.registers[SR] = preserved | SR_CARRY | SR_OVERFLOW;
            core.step(&mut mail, &mut ram).unwrap(); // PAL LSL16 AC0 (0xf000).
            assert_eq!(core.pc, 1);
            assert_eq!(core.accumulators, [result, -0x1_2345]);
            assert_eq!(core.registers[SR], preserved | flags);
        }

        core.registers[1] = 0x200;
        core.step(&mut mail, &mut ram).unwrap(); // LSL16 AC1 with a parallel store.
        assert_eq!(core.accumulators[1], -0x01_2345_0000);
        assert_eq!(core.data[0x200], 0xfffe);
        assert_eq!(core.registers[1], 0x201);
        assert_eq!(
            core.registers[SR],
            preserved | SR_SIGN | SR_WIDE | SR_TOP_EQUAL
        );

        core.step(&mut mail, &mut ram).unwrap(); // LSR16 zero-fills the 40-bit word.
        assert_eq!(core.accumulators[1], 0x00fe_dcbb);
        assert_eq!(core.registers[SR], preserved | SR_TOP_EQUAL);
    }

    #[test]
    fn pal_abs_wraps_at_the_signed_40_bit_limit_and_preserves_parallel_inputs() {
        let mut ram = WiiRam::default();
        assert!(ram.write(0x100, 4, 0xa100_a939));
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 4,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        let preserved = SR_STICKY | SR_LOGIC_ZERO | SR_40_BIT;

        for (value, magnitude, flags) in [
            (0, 0, SR_ZERO | SR_TOP_EQUAL),
            (-0x1_2345, 0x1_2345, SR_TOP_EQUAL),
            (0x8000_0001, 0x8000_0001, SR_WIDE),
            (
                -0x80_0000_0000,
                -0x80_0000_0000,
                SR_SIGN | SR_WIDE | SR_TOP_EQUAL,
            ),
        ] {
            core.pc = 0;
            core.registers[SR] = preserved | SR_CARRY | SR_OVERFLOW | SR_SIGN;
            core.accumulators = [value, -0x1_2345];
            core.step(&mut mail, &mut ram).unwrap(); // PAL ABS AC0, 0xa100.
            assert_eq!(core.pc, 1);
            assert_eq!(core.accumulators, [magnitude, -0x1_2345]);
            assert_eq!(core.registers[SR], preserved | flags);
        }

        core.registers[1] = 0x200;
        core.step(&mut mail, &mut ram).unwrap(); // ABS AC1 with a parallel store.
        assert_eq!(core.pc, 2);
        assert_eq!(core.accumulators, [-0x80_0000_0000, 0x1_2345]);
        assert_eq!(core.data[0x200], 0xfffe);
        assert_eq!(core.registers[1], 0x201);
        assert_eq!(core.registers[SR], preserved | SR_TOP_EQUAL);
    }

    #[test]
    fn dma_writeback_report_counts_only_completed_writes_and_keeps_the_latest_entries() {
        let mut ram = WiiRam::default();
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 2,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        let dsp_word = 0x0200;
        core.data[0x200..0x204].copy_from_slice(&[0, 0xffff, 0, 1]);
        core.dma.control = 1;
        core.dma.dsp_address = dsp_word;
        core.dma.cpu_address = 0x9000_1000;
        core.write_data(0x1000, DMA_LENGTH, 8, &mut mail, &mut ram)
            .unwrap();
        assert!(core.dma_writeback_report().is_none());

        core.enable_dma_writeback_report();
        for index in 0..(RECENT_DMA_TRANSFERS + 2) as u16 {
            core.dma.cpu_address = 0x9000_1000 + u32::from(index) * 32;
            core.write_data(index, DMA_LENGTH, 8, &mut mail, &mut ram)
                .unwrap();
            assert_eq!(ram.read(core.dma.cpu_address + 4, 4), Some(1));
        }
        assert!(
            core.write_data(0x1700, DMA_LENGTH, 3, &mut mail, &mut ram)
                .is_err()
        );
        core.dma.mask = 1;
        core.write_data(0x1702, DMA_LENGTH, 8, &mut mail, &mut ram)
            .unwrap();
        core.dma.mask = 0;
        core.dma.control = 0;
        core.write_data(0x1704, DMA_LENGTH, 8, &mut mail, &mut ram)
            .unwrap();
        core.enable_dma_writeback_report();

        let report = core.dma_writeback_report().unwrap();
        assert_eq!(report.total_transfers, 66);
        assert_eq!(report.total_bytes, 66 * 8);
        assert_eq!(report.total_nonzero_words, 66 * 2);
        assert_eq!(report.recent().len(), 64);
        assert_eq!(report.recent().next().unwrap().pc, 2);
        let last = report.recent().next_back().unwrap();
        assert_eq!(
            *last,
            DspDmaWriteback {
                pc: 65,
                dsp_word,
                physical_address: 0x1000_1000 + 65 * 32,
                bytes: 8,
                nonzero_words: 2,
                overlap_bytes: 0,
                overlap_nonzero_words: 0,
            }
        );
        assert!(last.overlaps(last.physical_address + 7, 1));
        assert!(!last.overlaps(last.physical_address + 8, 1));
        assert!(!last.overlaps(last.physical_address + 4, 0));
    }

    #[test]
    fn pal_decm_keeps_low_bits_and_stores_the_previous_middle_word_in_parallel() {
        let mut ram = WiiRam::default();
        assert!(ram.write(0x100, 4, 0x7800_7939));
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 4,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        let modes = SR_LOGIC_ZERO | SR_MUL_MODIFY;
        for (original, result, flags) in [
            (0x0000_beef, -0x4111, SR_SIGN | SR_TOP_EQUAL),
            (0x0001_0000, 0, SR_CARRY | SR_ZERO | SR_TOP_EQUAL),
            (
                -0x80_0000_0000,
                0x7f_ffff_0000,
                SR_CARRY | SR_OVERFLOW | SR_STICKY | SR_WIDE | SR_TOP_EQUAL,
            ),
        ] {
            core.accumulators = [original, 0x2_beef];
            core.registers[SR] = modes | SR_CARRY | SR_OVERFLOW;
            core.pc = 0;
            core.step(&mut mail, &mut ram).unwrap();
            assert_eq!(core.pc, 1);
            assert_eq!(core.accumulators, [result, 0x2_beef]);
            assert_eq!(core.registers[SR], modes | flags);
        }

        core.registers[1] = 0x200;
        core.step(&mut mail, &mut ram).unwrap();
        assert_eq!(core.accumulators, [0x7f_ffff_0000, 0x1_beef]);
        assert_eq!(core.data[0x200], 2);
        assert_eq!(core.registers[1], 0x201);
        assert_eq!(
            core.registers[SR],
            modes | SR_CARRY | SR_STICKY | SR_TOP_EQUAL
        );
    }

    #[test]
    fn ax_immediate_additions_sign_extend_and_keep_the_accumulator_low_word() {
        let mut ram = WiiRam::default();
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 4,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        let modes = SR_MUL_UNSIGNED | SR_40_BIT | SR_LOGIC_ZERO;
        for (opcode, immediate, old, result, flags) in [
            (0x0300, Some(0x0c40), 0xbeef, 0x0c40_beef, SR_TOP_EQUAL), // PAL 0319/05f2
            (
                0x05e0,
                None,
                0x0c40_beef,
                0x0c20_beef,
                SR_CARRY | SR_TOP_EQUAL,
            ), // PAL 04c5
            (
                0x0480,
                None,
                0x0080_0000,
                0,
                SR_CARRY | SR_ZERO | SR_TOP_EQUAL,
            ), // PAL 0651
            (
                0x0200,
                Some(0x8000),
                0x8000_002a,
                42,
                SR_CARRY | SR_TOP_EQUAL,
            ),
            (
                0x0401,
                None,
                0x7f_ffff_ffff,
                -0x7f_ffff_0001,
                SR_OVERFLOW | SR_SIGN | SR_WIDE | SR_TOP_EQUAL,
            ),
            (
                0x0300,
                Some(0xffff),
                -0x80_0000_0000,
                0x7f_ffff_0000,
                SR_CARRY | SR_OVERFLOW | SR_WIDE | SR_TOP_EQUAL,
            ),
        ] {
            let index = usize::from((opcode >> 8) & 1);
            core.accumulators = [0x1234; 2];
            core.accumulators[index] = old;
            core.registers[SR] = modes | SR_STICKY | SR_OVERFLOW | SR_SIGN;
            core.pc = 0;
            core.instructions[0] = opcode;
            core.instructions[1] = immediate.unwrap_or_default();
            core.step(&mut mail, &mut ram).unwrap();
            assert_eq!(core.pc, if immediate.is_some() { 2 } else { 1 });
            assert_eq!(core.accumulators[index], result, "{opcode:#06x}");
            assert_eq!(core.accumulators[1 - index], 0x1234);
            assert_eq!(
                core.registers[SR],
                modes | SR_STICKY | flags,
                "{opcode:#06x}"
            );
        }
    }

    #[test]
    fn conditional_skip_consumes_both_words_of_addi() {
        let mut ram = WiiRam::default();
        assert!(ram.write(0x100, 4, 0x0275_0300));
        assert!(ram.write(0x104, 4, 0x0c40_05e0));
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 8,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        core.accumulators[1] = 0x0020_0123;
        core.registers[SR] &= !SR_ZERO;
        core.step(&mut mail, &mut ram).unwrap(); // IFZ skips ADDI and its operand.
        assert_eq!(core.pc, 3);
        assert_eq!(core.accumulators[1], 0x0020_0123);
        core.step(&mut mail, &mut ram).unwrap(); // ADDIS AC1, -32.
        assert_eq!(core.pc, 4);
        assert_eq!(core.accumulators[1], 0x123);
    }

    #[test]
    fn ax_maddx_keeps_both_operands_signed_before_the_parallel_load() {
        let mut ram = WiiRam::default();
        assert!(ram.write(0x100, 4, 0xe2e1_e200));
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 4,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        let accumulators = [0x1234_5678, -0x7654_3210];
        core.accumulators = accumulators;
        let flags = SR_MUL_UNSIGNED | SR_40_BIT | SR_STICKY | SR_CARRY | SR_OVERFLOW;
        core.registers[SR] = flags;
        core.registers[PRODL..=PRODM2].copy_from_slice(&[1, 0xfff0, 0xff, 0x10]);
        core.registers[0x1a] = 0xfffe;
        core.registers[0x19] = 0x8001;
        core.registers[1] = 0x200;
        core.registers[3] = 0x620;
        core.data[0x200] = 5;
        core.data[0x620] = 4;

        core.step(&mut mail, &mut ram).unwrap(); // PAL MADDX with dual load.
        assert_eq!(core.pc, 1);
        assert_eq!(core.product(), 1 + 2 * (-2 * -32_767));
        assert_eq!(&core.registers[PRODL..=PRODM2], &[0xfffd, 1, 0, 0]);
        assert_eq!(core.registers[SR], flags);
        assert_eq!(core.registers[0x1a], 5);
        assert_eq!(core.registers[0x19], 4);
        assert_eq!(core.registers[1], 0x201);
        assert_eq!(core.registers[3], 0x621);

        let unscaled = flags | SR_MUL_MODIFY;
        core.registers[SR] = unscaled;
        core.write_product(0x7f_ffff_ffff);
        core.step(&mut mail, &mut ram).unwrap(); // M0 scale, wrap signed 40 bits.
        assert_eq!(core.product(), -0x80_0000_0000 + 19);
        assert_eq!(&core.registers[PRODL..=PRODM2], &[19, 0, 0x80, 0]);
        assert_eq!(core.registers[SR], unscaled);
        assert_eq!(core.accumulators, accumulators);
    }

    #[test]
    fn moves_and_adds_raw_product_partials_using_the_pal_opcodes() {
        let mut ram = WiiRam::default();
        assert!(ram.write(0x100, 4, 0x6f33_4f00));
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 4,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        let raw_product = [1, 0xfff0, 0xff, 0x10]; // +1 via both middle words.
        core.registers[PRODL..=PRODM2].copy_from_slice(&raw_product);
        core.accumulators = [0x1234_5678, -1];
        core.registers[3] = 0x200;
        let modes = SR_MUL_MODIFY | SR_40_BIT | SR_LOGIC_ZERO;
        core.registers[SR] = modes | SR_CARRY | SR_OVERFLOW | SR_SIGN;

        core.step(&mut mail, &mut ram).unwrap(); // MOVP AC1, with a parallel store.
        assert_eq!(core.pc, 1);
        assert_eq!(core.accumulators, [0x1234_5678, 1]);
        assert_eq!(core.registers[SR], modes | SR_TOP_EQUAL);
        assert_eq!(core.data[0x200], 0x1234);
        assert_eq!(core.registers[3], 0x201);

        core.accumulators[1] = -1;
        core.step(&mut mail, &mut ram).unwrap(); // ADDP AC1, no signed overflow.
        assert_eq!(core.pc, 2);
        assert_eq!(core.accumulators[1], 0);
        assert_eq!(
            core.registers[SR],
            modes | SR_CARRY | SR_ZERO | SR_TOP_EQUAL
        );

        core.pc = 1;
        core.accumulators[1] = 0x7f_ffff_ffff;
        core.step(&mut mail, &mut ram).unwrap(); // ADDP wraps the signed 40-bit sum.
        assert_eq!(core.accumulators[1], -0x80_0000_0000);
        assert_eq!(
            core.registers[SR],
            modes | SR_OVERFLOW | SR_STICKY | SR_SIGN | SR_WIDE | SR_TOP_EQUAL
        );
        assert_eq!(core.accumulators[0], 0x1234_5678);
        assert_eq!(&core.registers[PRODL..=PRODM2], &raw_product);
    }

    #[test]
    fn ax_dar_wraps_the_history_read_pointer_before_copying_samples() {
        let mut ram = WiiRam::default();
        let program = [
            0x0004, 0x0082, 0x032e, 0x189f, 0x1adf, 0x189f, 0x1adf, 0x189f, 0x1adf, 0x189f, 0x1adf,
        ];
        for (index, opcode) in program.into_iter().enumerate() {
            assert!(ram.write(0x100 + index as u32 * 2, 2, opcode));
        }
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: program.len() as u16 * 2,
                destination: 0x083b,
                entry: 0x083b,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        let status = SR_INT_ENABLE | SR_40_BIT | SR_STICKY | SR_LOGIC_ZERO | SR_CARRY;
        core.registers[SR] = status;
        core.registers[0] = 0x0d04;
        core.registers[8] = 3;
        core.data[0x0d04..=0x0d07].copy_from_slice(&[0x1234, 0x5678, 0xabcd, 0xef01]);
        core.step(&mut mail, &mut ram).unwrap(); // DAR AR0.
        assert_eq!(core.registers[0], 0x0d07);
        assert_eq!(core.registers[SR], status);

        for _ in 0..9 {
            core.step(&mut mail, &mut ram).unwrap();
        }
        assert_eq!(
            &core.data[0x032b..=0x032e],
            &[0x1234, 0x5678, 0xabcd, 0xef01]
        );
        assert_eq!(core.registers[0], 0x0d07);
        assert_eq!(core.registers[2], 0x032a);
        assert_eq!(core.registers[SR], status);
    }

    #[test]
    fn dar_and_iar_only_change_the_selected_address_register() {
        let mut ram = WiiRam::default();
        for (index, opcode) in (0x0004..=0x000b).enumerate() {
            assert!(ram.write(0x100 + index as u32 * 2, 2, opcode));
        }
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 16,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        let mut expected = [0x0100, 0x0201, 0x0302, 0x0403];
        core.registers[..4].copy_from_slice(&expected);
        core.registers[8..12].copy_from_slice(&[3, u16::MAX, 3, u16::MAX]);
        let status = SR_INT_ENABLE | SR_OVERFLOW | SR_SIGN;
        core.registers[SR] = status;
        for (index, value) in [0x0103, 0x0200, 0x0301, 0x0402].into_iter().enumerate() {
            core.step(&mut mail, &mut ram).unwrap();
            expected[index] = value;
            assert_eq!(core.registers[..4], expected);
            assert_eq!(core.registers[SR], status);
        }
        for (index, value) in [0x0100, 0x0201, 0x0302, 0x0403].into_iter().enumerate() {
            core.step(&mut mail, &mut ram).unwrap();
            expected[index] = value;
            assert_eq!(core.registers[..4], expected);
            assert_eq!(core.registers[SR], status);
        }
    }

    #[test]
    fn iar_skips_the_volume_delta_after_lrri() {
        let mut ram = WiiRam::default();
        // Read the volume through AR1, then skip the delta as in the mono mixer.
        assert!(ram.write(0x100, 4, 0x1939_0009));
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 4,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        core.registers[1] = 0x0202;
        core.registers[9] = 3;
        core.data[0x0202] = 0x7fff;
        core.data[0x0203] = 0x0123;
        core.step(&mut mail, &mut ram).unwrap();
        assert_eq!(core.registers[0x19], 0x7fff);
        assert_eq!(core.registers[1], 0x0203);
        core.step(&mut mail, &mut ram).unwrap();
        assert_eq!(core.registers[0x19], 0x7fff);
        assert_eq!(core.registers[1], 0x0200);
    }

    #[test]
    fn ax_voice_same_register_multiply_reads_operands_before_parallel_loads() {
        let mut ram = WiiRam::default();
        let program = [0x80c3, 0x90c3, 0x97c3, 0x95c3, 0x9500];
        for (index, opcode) in program.into_iter().enumerate() {
            assert!(ram.write(0x100 + index as u32 * 2, 2, opcode));
        }
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 10,
                destination: 0x0832,
                entry: 0x0832,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        core.registers[0] = 0x200;
        core.registers[3] = 0x600;
        core.registers[SR] = SR_INT_ENABLE | SR_MUL_UNSIGNED | SR_STICKY | SR_CARRY;
        core.data[0x200..0x204].copy_from_slice(&[3, (-4_i16) as u16, 6, (-8_i16) as u16]);
        core.data[0x600..0x604].copy_from_slice(&[(-2_i16) as u16, 5, 7, 9]);
        core.accumulators[1] = 79;

        core.step(&mut mail, &mut ram).unwrap(); // NX + LDAX
        core.step(&mut mail, &mut ram).unwrap(); // MUL + LDAX
        assert_eq!((core.product(), core.accumulators[1]), (-12, 79));
        assert_eq!(
            core.registers[SR],
            SR_INT_ENABLE | SR_MUL_UNSIGNED | SR_STICKY | SR_CARRY
        );
        core.step(&mut mail, &mut ram).unwrap(); // MULMV + LDAX
        assert_eq!((core.product(), core.accumulators[1]), (-40, -12));
        assert_eq!(
            core.registers[SR],
            SR_INT_ENABLE | SR_MUL_UNSIGNED | SR_STICKY | SR_SIGN | SR_TOP_EQUAL
        );
        core.step(&mut mail, &mut ram).unwrap(); // MULAC + LDAX
        assert_eq!((core.product(), core.accumulators[1]), (84, -52));
        core.step(&mut mail, &mut ram).unwrap(); // MULAC
        assert_eq!((core.product(), core.accumulators[1]), (-144, 32));
        assert_eq!(
            core.registers[SR],
            SR_INT_ENABLE | SR_MUL_UNSIGNED | SR_STICKY | SR_TOP_EQUAL
        );
        assert_eq!((core.registers[0], core.registers[3]), (0x204, 0x604));
    }

    #[test]
    fn same_register_mulmvz_rounds_the_old_product_and_multiplies_ax1_without_doubling() {
        let mut ram = WiiRam::default();
        assert!(ram.write(0x100, 2, 0x9b00));
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 2,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        core.registers[0x19] = 0xfffd;
        core.registers[0x1b] = 4;
        core.registers[SR] = SR_MUL_MODIFY | SR_MUL_UNSIGNED;
        core.accumulators[0] = 9;
        for (product, rounded) in [
            (0x2_8000, 0x2_0000),
            (0x3_8000, 0x4_0000),
            (-0x1_8000, -0x2_0000),
        ] {
            core.pc = 0;
            core.write_product(product);
            core.step(&mut mail, &mut ram).unwrap();
            assert_eq!(core.accumulators, [9, rounded]);
            assert_eq!(core.product(), -12);
        }
    }

    #[test]
    fn ax_mulx_accumulates_or_moves_the_previous_product_before_parallel_loads() {
        let mut ram = WiiRam::default();
        assert!(ram.write(0x100, 4, 0xa830_ac38));
        assert!(ram.write(0x104, 2, 0xb651));
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 6,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        let modes = SR_MUL_MODIFY | SR_MUL_UNSIGNED | SR_40_BIT | SR_STICKY | SR_LOGIC_ZERO;
        let initial_status = modes | SR_CARRY | SR_OVERFLOW;
        core.registers[SR] = initial_status;
        core.registers[0x18..0x1c].copy_from_slice(&[0xffff, 0x8001, 0xfffe, 0xfffd]);
        core.registers[0] = 0x200;
        core.registers[1] = 0x300;
        core.data[0x300] = 0x1234;
        core.accumulators = [0x3_1234, 0x6_789a];

        core.step(&mut mail, &mut ram).unwrap(); // a830 MULX, parallel AC0.M store.
        assert_eq!(core.product(), -196_605);
        assert_eq!(&core.registers[PRODL..=PRODM2], &[3, 0xfffd, 0xff, 0]);
        assert_eq!(core.registers[SR], initial_status);
        assert_eq!(core.accumulators, [0x3_1234, 0x6_789a]);
        assert_eq!(core.data[0x200], 3);

        // A noncanonical old product of +1 with carry between its partials.
        core.registers[PRODL..=PRODM2].copy_from_slice(&[1, 0xfff0, 0xff, 0x10]);
        core.accumulators[0] = 0x7f_ffff_ffff;
        core.step(&mut mail, &mut ram).unwrap(); // ac38 MULXAC, parallel AC1.M store.
        assert_eq!(core.accumulators, [-0x80_0000_0000, 0x6_789a]);
        assert_eq!(core.product(), -196_605);
        assert_eq!(core.registers[SR], modes | SR_SIGN | SR_WIDE | SR_TOP_EQUAL);
        assert_eq!(core.data[0x201], 6);
        assert_eq!(core.registers[0], 0x202);

        core.step(&mut mail, &mut ram).unwrap(); // b651 MULXMV, parallel AX0.H load.
        assert_eq!(core.pc, 3);
        assert_eq!(core.accumulators, [-196_605, 0x6_789a]);
        assert_eq!(core.product(), -65_538);
        assert_eq!(&core.registers[PRODL..=PRODM2], &[0xfffe, 0xfffe, 0xff, 0]);
        assert_eq!(core.registers[SR], modes | SR_SIGN | SR_TOP_EQUAL);
        assert_eq!(core.registers[0x1a], 0x1234);
        assert_eq!(core.registers[1], 0x301);
    }

    #[test]
    fn mulx_treats_low_halves_as_unsigned_only_in_set15_and_applies_m2_scaling() {
        let mut ram = WiiRam::default();
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 2,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        core.registers[0x18..0x1c].copy_from_slice(&[0xffff, 0x8001, 0xfffe, 0xfffd]);

        for (unsigned_mode, factors) in [
            (0, [32_767, 3, 65_534, 6]),
            (SR_MUL_UNSIGNED, [0x8000_7fff, -196_605, -65_538, 6]),
        ] {
            for (scale_mode, scale) in [(SR_MUL_MODIFY, 1), (0, 2)] {
                for (choice, factor) in factors.into_iter().enumerate() {
                    let opcode = 0xa000 | ((choice as u16) << 11);
                    let status = unsigned_mode | scale_mode | SR_STICKY | SR_CARRY;
                    core.registers[SR] = status;
                    core.registers[PRODM2] = 0x1234;
                    core.instructions[0] = opcode;
                    core.pc = 0;
                    core.step(&mut mail, &mut ram).unwrap();
                    assert_eq!(
                        core.product(),
                        factor * scale,
                        "{opcode:#06x} SR {status:#06x}"
                    );
                    assert_eq!(core.registers[PRODM2], 0);
                    assert_eq!(core.registers[SR], status);
                }
            }
        }
    }

    #[test]
    fn ax_addpaxz_runs_pal_parallel_load_and_store_variants() {
        let mut ram = WiiRam::default();
        assert!(ram.write(0x100, 4, 0xf858_fba0));
        assert!(ram.write(0x104, 4, 0xf8b1_f8a0));
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 8,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        core.registers[0] = 0x200;
        core.registers[3] = 0x300;
        core.registers[0x18..0x1c].copy_from_slice(&[0xffff, 0x1234, 0xfffd, 0x1]);
        core.data[0x200..0x204].copy_from_slice(&[1, 0xfffe, 0x2222, 0x7777]);
        let raw_product = [0x8000, 1, 0, 1]; // 0x2_8000 uses both middle words.
        core.registers[PRODL..=PRODM2].copy_from_slice(&raw_product);
        let preserved = SR_STICKY | SR_LOGIC_ZERO | SR_40_BIT;
        core.registers[SR] = preserved | SR_CARRY | SR_OVERFLOW;

        core.step(&mut mail, &mut ram).unwrap(); // ADDPAXZ AC0, AX0 with L AX1.H, AR0.
        assert_eq!(core.pc, 1);
        assert_eq!(core.accumulators[0], -0x1_0000);
        assert_eq!(core.registers[SR], preserved | SR_SIGN | SR_TOP_EQUAL);
        assert_eq!(&core.registers[PRODL..=PRODM2], &raw_product);
        assert_eq!(core.registers[0], 0x201);
        assert_eq!(core.registers[0x1b], 1);

        core.registers[PRODM] = 2; // 0x3_8000 rounds up to 0x4_0000.
        core.step(&mut mail, &mut ram).unwrap();
        assert_eq!(core.accumulators[1], 0x5_0000);
        assert_eq!(core.data[0x300], 0xffff);
        assert_eq!(core.registers[0x1a], 0xfffe);

        core.registers[PRODM] = 0; // 0x1_8000 rounds up to 0x2_0000.
        core.step(&mut mail, &mut ram).unwrap();
        assert_eq!(core.accumulators[0], 0);
        assert_eq!(
            core.registers[SR],
            preserved | SR_CARRY | SR_ZERO | SR_TOP_EQUAL
        );
        assert_eq!(core.data[0x301], 5);
        assert_eq!(core.registers[0x1b], 0x2222);

        core.registers[0x1a] = 1;
        core.accumulators[0] = 0x4_0000;
        core.step(&mut mail, &mut ram).unwrap(); // Transfer overlaps the main operands.
        assert_eq!(core.accumulators[0], 0x3_0000);
        assert_eq!(core.data[0x302], 4);
        assert_eq!(core.registers[0x1a], 0x7777);
        assert_eq!(core.registers[0], 0x204);
        assert_eq!(core.registers[3], 0x303);
    }

    #[test]
    fn addpaxz_rounds_negative_ties_and_wraps_the_40_bit_result() {
        let mut ram = WiiRam::default();
        assert!(ram.write(0x100, 2, 0xf800));
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 2,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        for (product, ax_high, result, flags) in [
            (
                [0x8000, 0xfffd, 0xff, 0],
                0,
                -0x2_0000,
                SR_SIGN | SR_TOP_EQUAL,
            ),
            (
                [0x8000, 0xfffe, 0xff, 0],
                0,
                -0x2_0000,
                SR_CARRY | SR_SIGN | SR_TOP_EQUAL,
            ),
            (
                [0x7fff, 0xffff, 0x7f, 0],
                1,
                -0x80_0000_0000,
                SR_SIGN | SR_WIDE | SR_TOP_EQUAL,
            ),
        ] {
            core.registers[PRODL..=PRODM2].copy_from_slice(&product);
            core.registers[0x1a] = ax_high;
            core.registers[SR] = SR_STICKY | SR_OVERFLOW;
            core.pc = 0;
            core.step(&mut mail, &mut ram).unwrap();
            assert_eq!(core.accumulators[0], result);
            assert_eq!(core.registers[SR], SR_STICKY | flags);
        }
    }

    #[test]
    fn clears_the_product_to_its_observable_register_encoding() {
        let mut ram = WiiRam::default();
        assert!(ram.write(0x100, 4, 0x8400_8500));
        assert!(ram.write(0x104, 4, 0x8440_8500));
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 8,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        let original = [0x1234_5678, -0x1000];
        core.accumulators = original;
        core.registers[PRODL..=PRODM2].fill(0x1234);
        let unchanged = SR_STICKY | SR_LOGIC_ZERO | SR_40_BIT;
        core.registers[SR] = unchanged | SR_CARRY | SR_OVERFLOW | SR_SIGN | SR_WIDE;
        let flags = core.registers[SR];

        core.step(&mut mail, &mut ram).unwrap(); // PAL CLRP 0x8400.
        assert_eq!(core.pc, 1);
        assert_eq!(
            &core.registers[PRODL..=PRODM2],
            &[0, 0xfff0, 0x00ff, 0x0010]
        );
        assert_eq!(core.accumulators, original);
        assert_eq!(core.registers[SR], flags);

        core.step(&mut mail, &mut ram).unwrap(); // TSTPROD sees mathematical zero.
        let zero = unchanged | SR_ZERO | SR_TOP_EQUAL;
        assert_eq!(core.registers[SR], zero);

        core.registers[0] = 0x200;
        core.data[0x200] = 0xabcd;
        core.step(&mut mail, &mut ram).unwrap(); // CLRP with a parallel load.
        assert_eq!(core.registers[0x18], 0xabcd);
        assert_eq!(core.registers[0], 0x201);
        assert_eq!(core.registers[SR], zero);

        core.load_register(PRODL, 0xffff);
        core.load_register(PRODM, 0);
        core.load_register(PRODM2, 0);
        core.step(&mut mail, &mut ram).unwrap(); // TSTPROD sees the signed high word.
        assert_eq!(
            core.registers[SR],
            unchanged | SR_SIGN | SR_WIDE | SR_TOP_EQUAL
        );
        assert_eq!(core.accumulators, original);
    }

    #[test]
    fn compares_signed_immediates_against_the_whole_accumulator_without_writing_it() {
        let mut ram = WiiRam::default();
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 4,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        let preserved = SR_LOGIC_ZERO | SR_40_BIT;
        for (opcode, operand, value, expected) in [
            (0x0601, None, 0x1_0000, SR_CARRY | SR_ZERO | SR_TOP_EQUAL), // PAL CMPIS AC0, 1
            (0x0601, None, 0x1_0001, SR_CARRY | SR_TOP_EQUAL),
            (0x0601, None, 0x0000_ffff, SR_SIGN | SR_TOP_EQUAL),
            (0x07ff, None, -0x1_0000, SR_CARRY | SR_ZERO | SR_TOP_EQUAL),
            (
                0x0380,
                Some(0x8000),
                -0x8000_0000,
                SR_CARRY | SR_ZERO | SR_TOP_EQUAL,
            ),
            (
                0x0601,
                None,
                -0x80_0000_0000,
                SR_CARRY | SR_OVERFLOW | SR_STICKY | SR_WIDE | SR_TOP_EQUAL,
            ),
        ] {
            let index = usize::from((opcode >> 8) & 1);
            core.accumulators = [0x1234; 2];
            core.accumulators[index] = value;
            let accumulators = core.accumulators;
            core.registers[SR] = preserved;
            core.pc = 0;
            core.instructions[0] = opcode;
            core.instructions[1] = operand.unwrap_or_default();
            core.step(&mut mail, &mut ram).unwrap();
            assert_eq!(core.pc, if operand.is_some() { 2 } else { 1 });
            assert_eq!(core.accumulators, accumulators);
            assert_eq!(core.registers[SR], preserved | expected, "{opcode:#06x}");
        }
    }

    #[test]
    fn immediate_shifts_use_signed_40_bit_accumulators_and_encoded_counts() {
        let mut ram = WiiRam::default();
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 2,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        let preserved = SR_STICKY | SR_LOGIC_ZERO | SR_40_BIT;
        for (opcode, original, expected, flags) in [
            (0x14fb, -33, -2, SR_SIGN | SR_TOP_EQUAL), // PAL ASR AC0, 5
            (0x14fb, 65, 2, SR_TOP_EQUAL),
            (
                0x15fb,
                -0x80_0000_0000,
                -0x04_0000_0000,
                SR_WIDE | SR_SIGN | SR_TOP_EQUAL,
            ),
            (0x14c0, -33, -33, SR_SIGN | SR_TOP_EQUAL), // ASR count zero
            (0x14c1, -33, -1, SR_SIGN | SR_TOP_EQUAL),  // ASR count 63
            (0x1441, -33, 0, SR_ZERO | SR_TOP_EQUAL),   // LSR count 63
            (0x147b, -33, 0x07_ffff_fffe, SR_WIDE | SR_TOP_EQUAL), // LSR count 5
            (
                0x1481,
                0x40_0000_0000,
                -0x80_0000_0000,
                SR_WIDE | SR_SIGN | SR_TOP_EQUAL,
            ),
            (0x143f, -1, 0, SR_ZERO | SR_TOP_EQUAL), // LSL count 63
        ] {
            let index = usize::from((opcode >> 8) & 1);
            core.accumulators = [0x1234; 2];
            core.accumulators[index] = original;
            core.registers[SR] = preserved | SR_OVERFLOW | SR_CARRY;
            core.pc = 0;
            core.instructions[0] = opcode;
            core.step(&mut mail, &mut ram).unwrap();
            assert_eq!(core.pc, 1);
            assert_eq!(core.accumulators[index], expected, "{opcode:#06x}");
            assert_eq!(core.accumulators[1 - index], 0x1234);
            assert_eq!(core.registers[SR], preserved | flags, "{opcode:#06x}");
        }
    }

    #[test]
    fn middle_accumulator_logic_preserves_other_words_and_runs_parallel_loads() {
        let mut ram = WiiRam::default();
        assert!(ram.write(0x100, 4, 0x3400_3758));
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 4,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        core.accumulators = [0x12_8001_3456, sign_40(0xff_8080_dead)];
        core.registers[0x1a] = 0x7ffe;
        core.registers[0x1b] = 0x8000;
        core.registers[0] = 0x200;
        core.data[0x200] = 0x0080;
        let preserved = SR_STICKY | SR_LOGIC_ZERO | SR_40_BIT;
        core.registers[SR] = preserved | SR_CARRY | SR_OVERFLOW;

        core.step(&mut mail, &mut ram).unwrap();
        assert_eq!(core.accumulators[0], 0x12_0000_3456);
        assert_eq!(
            core.registers[SR],
            preserved | SR_ZERO | SR_WIDE | SR_TOP_EQUAL
        );

        core.step(&mut mail, &mut ram).unwrap();
        assert_eq!(core.accumulators[1], sign_40(0xff_8000_dead));
        assert_eq!(core.registers[SR], preserved | SR_SIGN);
        assert_eq!(core.registers[0x1b], 0x0080);
        assert_eq!(core.registers[0], 0x201);

        for (opcode, immediate, middle) in [
            (0x3000, None, 0x28a8),         // XORR AC0.M, AX0.H
            (0x3a00, None, 0x5555),         // ORR AC0.M, AX1.H
            (0x3080, None, 0x33cc),         // XORC AC0.M, AC1.M
            (0x3280, None, 0xaaaa),         // NOT AC0.M
            (0x3c00, None, 0x4411),         // ANDC AC0.M, AC1.M
            (0x3e00, None, 0x77dd),         // ORC AC0.M, AC1.M
            (0x0220, Some(0x00ff), 0x55aa), // XORI AC0.M
            (0x0240, Some(0x00ff), 0x0055), // ANDI AC0.M
            (0x0260, Some(0x00ff), 0x55ff), // ORI AC0.M
        ] {
            core.accumulators[0] = 0x00_5555_1234;
            core.accumulators[1] = 0x00_6699_4321;
            core.registers[0x1a] = 0x7dfd;
            core.registers[0x1b] = 0x0014;
            core.pc = 0;
            core.instructions[0] = opcode;
            core.instructions[1] = immediate.unwrap_or_default();
            core.step(&mut mail, &mut ram).unwrap();
            assert_eq!(core.pc, if immediate.is_some() { 2 } else { 1 });
            assert_eq!(core.accumulators[0], (i64::from(middle) << 16) | 0x1234);
        }
    }

    #[test]
    fn ax_mixing_uses_old_register_values_during_paired_transfers() {
        let mut ram = WiiRam::default();
        assert!(ram.write(0x100, 4, 0x6984_4b2a));
        assert!(ram.write(0x104, 4, 0x7d00_9900));
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 8,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        core.registers[0] = 0x110;
        core.registers[2] = 0x310;
        core.registers[3] = 0x210;
        core.registers[4] = 3;
        core.registers[0x18..0x1c].copy_from_slice(&[0xfff9, 8, 0xffff, 1]);
        core.accumulators[0] = 0x1234_0000;
        core.data[0x110] = 0x0020;

        core.step(&mut mail, &mut ram).unwrap();
        assert_eq!(core.accumulators[1], -7);
        assert_eq!(core.registers[0x18], 0x0020);
        assert_eq!(core.data[0x210], 0x1234);
        assert_eq!(core.registers[0], 0x113);
        assert_eq!(core.registers[3], 0x211);

        core.step(&mut mail, &mut ram).unwrap();
        assert_eq!(core.accumulators[1], 0x1_0001);
        assert_eq!(core.data[0x310], 0xfff9);
        assert_eq!(core.registers[2], 0x311);

        core.step(&mut mail, &mut ram).unwrap();
        assert_eq!(core.accumulators[1], -0x1_0001);
        core.step(&mut mail, &mut ram).unwrap();
        assert_eq!(core.accumulators[1], -2);
        assert_ne!(core.registers[SR] & SR_SIGN, 0);
    }

    #[test]
    fn paired_dsp_reads_use_two_banks_and_step_both_addresses() {
        let mut ram = WiiRam::default();
        assert!(ram.write(0x100, 4, 0x80f1_80c1));
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 4,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        core.registers[1] = 0x250;
        core.registers[3] = 0x252;
        core.data[0x250] = 0x1001;
        core.data[0x252] = 0x2002;
        core.step(&mut mail, &mut ram).unwrap();
        assert_eq!(&core.registers[0x1a..0x1c], &[0x1001, 0x1001]);
        assert_eq!(core.registers[1], 0x251);
        assert_eq!(core.registers[3], 0x253);

        core.registers[3] = 0x653;
        core.data[0x251] = 0x3003;
        core.data[0x653] = 0x4004;
        core.step(&mut mail, &mut ram).unwrap();
        assert_eq!(&core.registers[0x18..0x1a], &[0x3003, 0x4004]);
        assert_eq!(core.registers[1], 0x252);
        assert_eq!(core.registers[3], 0x654);
    }

    #[test]
    fn nested_calls_and_stack_register_reads_restore_the_return_address() {
        let words: [u16; 17] = [
            0x02b5, 0x0001, // CALLZ not taken with the reset flags
            0x02bf, 0x0005, // CALL immediate
            0x0021, // HALT after both subroutines return
            0x0081, 0x000d, // LRI AR1, 13
            0x173f, // CALLR AR1
            0x02df, // RET
            0, 0, 0, 0, 0x1c4c, // MRR AR2, ST0 (pop return address)
            0x1d82, // MRR ST0, AR2 (push it again)
            0x02d5, // RETZ not taken
            0x02df, // RET to instruction 8
        ];
        let mut ram = WiiRam::default();
        for (index, word) in words.iter().enumerate() {
            assert!(ram.write(0x100 + index as u32 * 2, 2, u32::from(*word)));
        }
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 34,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        for expected_pc in [2, 5, 7, 13, 14, 15, 16, 8, 4, 4] {
            core.step(&mut mail, &mut ram).unwrap();
            assert_eq!(core.pc, expected_pc);
        }
        assert!(core.halted);
        assert_eq!(core.registers[2], 8);
        assert_eq!(core.stacks[CALL_STACK].top, 0);
        assert_eq!(core.stacks[CALL_STACK].pointer, 0);
    }

    #[test]
    fn indirect_dsp_transfers_apply_register_wrap_and_index_updates() {
        let mut ram = WiiRam::default();
        assert!(ram.write(0x100, 4, 0x1921_1bba));
        assert!(ram.write(0x104, 2, 0x18bb));
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 6,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        core.registers[1] = 1;
        core.registers[5] = 2;
        core.registers[9] = 3;
        core.registers[0x1a] = 0xabcd;
        core.data[1] = 3;
        core.data[2] = 0x1234;
        core.step(&mut mail, &mut ram).unwrap();
        assert_eq!(core.registers[1], 0);
        core.step(&mut mail, &mut ram).unwrap();
        assert_eq!(core.data[0], 0xabcd);
        assert_eq!(core.registers[1], 2);
        core.step(&mut mail, &mut ram).unwrap();
        assert_eq!(core.registers[0x1b], 0x1234);
        assert_eq!(core.registers[1], 1);
    }

    #[test]
    fn reads_dsp_instruction_memory_for_register_indirect_command_dispatch() {
        let mut ram = WiiRam::default();
        assert!(ram.write(0x100, 4, 0xc100_4c00));
        assert!(ram.write(0x104, 4, 0x0213_176f));
        assert!(ram.write(0x108, 2, 0x0021));
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 10,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        core.registers[0x1a] = 3;
        core.accumulators = [2 << 16, 4 << 16];
        core.registers[3] = 4;

        core.step(&mut mail, &mut ram).unwrap();
        assert!(core.condition(1)); // 2 is less than the AX register's 3.
        core.step(&mut mail, &mut ram).unwrap();
        assert_eq!(core.accumulators[0], 6 << 16);
        core.step(&mut mail, &mut ram).unwrap();
        assert_eq!(core.read_register(0x1e), 0x0021);
        core.step(&mut mail, &mut ram).unwrap();
        assert_eq!(core.pc, 4);
        core.step(&mut mail, &mut ram).unwrap();
        assert!(core.halted);
    }

    #[test]
    fn paired_dsp_memory_operations_run_with_pre_instruction_values() {
        let mut ram = WiiRam::default();
        assert!(ram.write(0x100, 4, 0x8938_8978));
        assert!(ram.write(0x104, 2, 0x8e78));
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 6,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        core.registers[0] = 3;
        core.registers[8] = 3;
        core.load_register(0x1f, 0xaaa9);
        core.data[0] = 0x2222;

        core.step(&mut mail, &mut ram).unwrap(); // CLR AC1 and store its previous middle word
        assert_eq!(core.data[3], 0xaaa9);
        assert_eq!(core.registers[0], 0);
        assert_eq!(core.accumulators[1], 0);
        core.step(&mut mail, &mut ram).unwrap(); // CLR AC1 and load its middle word
        assert_eq!(core.read_register(0x1f), 0x2222);
        assert_eq!(core.registers[0], 1);
        assert_ne!(core.registers[SR] & SR_ZERO, 0);

        core.registers[SR] |= SR_40_BIT;
        core.data[1] = 0xaaaa;
        core.step(&mut mail, &mut ram).unwrap(); // SET16 loads using the old 40-bit mode.
        assert_eq!(core.accumulators[1], i64::from(0xaaaau16 as i16) << 16);
        assert_eq!(core.registers[SR] & SR_40_BIT, 0);
    }

    #[test]
    fn transfers_big_endian_words_between_wii_and_dsp_memory() {
        let mut ram = WiiRam::default();
        let mut data = [0; 4];
        let mut instructions = [0; 4];
        assert!(ram.write(0x9000_0100, 4, 0x1234_5678));
        let mut dma = DspDma {
            cpu_address: 0x1000_0100,
            dsp_address: 1,
            ..DspDma::default()
        };
        dma.transfer(0, 4, &mut ram, &mut data, &mut instructions)
            .unwrap();
        assert_eq!(data, [0, 0x1234, 0x5678, 0]);
        assert_eq!(instructions, [0; 4]);

        dma.control = 2;
        dma.transfer(0, 4, &mut ram, &mut data, &mut instructions)
            .unwrap();
        assert_eq!(instructions, data);

        dma.control = 1;
        dma.cpu_address += 4;
        dma.transfer(0, 4, &mut ram, &mut data, &mut instructions)
            .unwrap();
        assert_eq!(ram.read(0x9000_0104, 4), Some(0x1234_5678));
        dma.dsp_address = 3;
        assert!(matches!(
            dma.transfer(0, 4, &mut ram, &mut data, &mut instructions),
            Err(DspFault::Dma { dsp_address: 3, .. })
        ));
        assert_eq!(ram.read(0x9000_0104, 4), Some(0x1234_5678));
    }
    #[test]
    fn nested_hardware_loops_restore_the_outer_loop_and_skip_complete_instructions() {
        let words: [u16; 14] = [
            0x1102, 0x0005, // BLOOPI 2, 5
            0x1003, // LOOPI 3
            0x1b40, // SRRI @AR2, AR0
            0, 0x00e0, 0x0020, // SR @0x0020, AR0 (two-word loop endpoint)
            0x1000, // LOOPI 0
            0x16ff, 0x1111, // Skipped SI to the CPU mailbox
            0x0275, // IFZ (false with the reset flags)
            0x0090, 0x2222, // Skipped LRI to AC0.H
            0x0021,
        ];
        let mut ram = WiiRam::default();
        for (index, word) in words.into_iter().enumerate() {
            assert!(ram.write(0x100 + index as u32 * 2, 2, u32::from(word)));
        }
        let mut core = DspCore::load(
            DspProgramUpload {
                source: 0x100,
                length: 28,
                destination: 0,
                entry: 0,
            },
            &ram,
        )
        .unwrap();
        let mut mail = DspMailbox::default();
        core.registers[0] = 0xcafe;
        core.registers[2] = 1;

        for expected_pc in [2, 3, 3, 3, 4, 5, 2, 3, 3, 3, 4, 5, 7, 10, 13, 13] {
            core.step(&mut mail, &mut ram).unwrap();
            assert_eq!(core.pc, expected_pc);
        }
        assert!(core.halted);
        assert_eq!(&core.data[1..7], &[0xcafe; 6]);
        assert_eq!(core.data[0x20], 0xcafe);
        assert_eq!(core.accumulators[0], 0);
        assert_eq!(mail.dsp_read(0xfe), 0);
        assert_eq!(core.stacks[LOOP_COUNT_STACK].top, 0);
        assert_eq!(core.stacks[CALL_STACK].pointer, 0);
    }
}
