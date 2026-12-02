// SPDX-License-Identifier: GPL-3.0-or-later
//! Instruction execution for programs uploaded to the Wii audio DSP.

use crate::{
    dsp_mailbox::{DspMailbox, DspProgramUpload},
    memory::WiiRam,
};

const RAM_WORDS: usize = 0x1000;
const CR: usize = 0x12;
const SR: usize = 0x13;
const ACM: usize = 0x1e;
const SR_CARRY: u16 = 1;
const SR_OVERFLOW: u16 = 2;
const SR_ZERO: u16 = 4;
const SR_SIGN: u16 = 8;
const SR_WIDE: u16 = 0x10;
const SR_TOP_EQUAL: u16 = 0x20;
const SR_LOGIC_ZERO: u16 = 0x40;
const SR_STICKY: u16 = 0x80;
const SR_40_BIT: u16 = 0x4000;
const DMA_CONTROL: u16 = 0xffc9;
const DMA_LENGTH: u16 = 0xffcb;
const DMA_DSP_ADDRESS: u16 = 0xffcd;
const DMA_CPU_HIGH: u16 = 0xffce;
const DMA_CPU_LOW: u16 = 0xffcf;
const DMA_MASK: u16 = 0xffef;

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

pub(crate) struct DspCore {
    instructions: Box<[u16]>,
    data: Box<[u16]>,
    registers: [u16; 32],
    accumulators: [i64; 2],
    dma: DspDma,
    pub(crate) pc: u16,
    pub(crate) halted: bool,
    pub(crate) interrupt: bool,
}

impl DspCore {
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
        Ok(Self {
            instructions,
            data: vec![0; RAM_WORDS].into_boxed_slice(),
            registers,
            accumulators: [0; 2],
            dma: DspDma::default(),
            pc: upload.entry,
            halted: false,
            interrupt: false,
        })
    }

    pub(crate) fn step(&mut self, mail: &mut DspMailbox, ram: &mut WiiRam) -> Result<(), DspFault> {
        let pc = self.pc;
        let opcode = self.fetch()?;
        self.execute(pc, opcode, mail, ram)
    }

    fn fetch(&mut self) -> Result<u16, DspFault> {
        let value = self
            .instructions
            .get(usize::from(self.pc))
            .copied()
            .ok_or(DspFault::InstructionAddress(self.pc))?;
        self.pc = self.pc.wrapping_add(1);
        Ok(value)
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
            0x0021 => {
                self.halted = true;
                self.pc = pc;
            }
            0x1200..=0x13ff => self.set_flag(1 << ((op & 7) + 6), op & 0x100 != 0),
            0x0290..=0x029f => {
                let target = self.fetch()?;
                if self.condition(op & 15) {
                    self.pc = target;
                }
            }
            0x1600..=0x16ff => {
                let address = (op as i8 as i16) as u16;
                let value = self.fetch()?;
                self.write_data(pc, address, value, mail, ram)?;
            }
            0x1c00..=0x1fff => {
                let value = self.read_register(reg, unsupported)?;
                let destination = usize::from((op >> 5) & 0x1f);
                self.load_register(destination, value, unsupported)?;
            }
            0x2000..=0x27ff => {
                let address = self.short_address(op);
                let value = self.read_data(pc, address, mail)?;
                self.load_register(0x18 + usize::from((op >> 8) & 7), value, unsupported)?;
            }
            0x2c00..=0x2fff => {
                let value = self.read_register(0x1c + usize::from((op >> 8) & 3), unsupported)?;
                self.write_data(pc, self.short_address(op), value, mail, ram)?;
            }
            0x8100 | 0x8900 => {
                self.accumulators[usize::from((op >> 11) & 1)] = 0;
                self.result_flags(0, false, false, false, 0);
            }
            0x8200 => {
                let [left, right] = self.accumulators;
                let result = sign_40(left - right);
                let carry = (left as u64) >= (result as u64);
                let overflow = ((left ^ result) & (-right ^ result)) < 0;
                self.result_flags(
                    result,
                    carry,
                    overflow,
                    result != i64::from(result as i32),
                    result >> 30,
                );
            }
            0x8a00..=0x8f00 if op & 0xff == 0 => {
                let (flag, enabled) = match op >> 8 {
                    0x8a | 0x8b => (0x2000, op == 0x8b00),
                    0x8c | 0x8d => (0x8000, op == 0x8d00),
                    _ => (SR_40_BIT, op == 0x8f00),
                };
                self.set_flag(flag, enabled);
            }
            _ if op & 0xffe0 == 0x0080 => {
                let value = self.fetch()?;
                self.load_register(reg, value, unsupported)?;
            }
            _ if op & 0xffe0 == 0x00c0 => {
                let address = self.fetch()?;
                let value = self.read_data(pc, address, mail)?;
                self.load_register(reg, value, unsupported)?;
            }
            _ if op & 0xffe0 == 0x00e0 => {
                let address = self.fetch()?;
                let value = self.read_register(reg, unsupported)?;
                self.write_data(pc, address, value, mail, ram)?;
            }
            _ if matches!(op & 0xfeff, 0x02a0 | 0x02c0) => {
                let immediate = self.fetch()?;
                let result = ((self.accumulators[acc] >> 16) as u16) & immediate;
                self.set_flag(
                    SR_LOGIC_ZERO,
                    result == if op & 0x40 != 0 { immediate } else { 0 },
                );
            }
            _ if op & 0xfeff == 0x0240 => {
                let immediate = self.fetch()?;
                let middle = ((self.accumulators[acc] >> 16) as u16) & immediate;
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
            _ => return Err(unsupported),
        }
        Ok(())
    }

    fn short_address(&self, opcode: u16) -> u16 {
        (self.registers[CR] << 8) | (opcode & 0xff)
    }

    fn read_data(&self, pc: u16, address: u16, mail: &mut DspMailbox) -> Result<u16, DspFault> {
        match address {
            DMA_CONTROL => Ok(self.dma.control),
            DMA_LENGTH => Ok(0), // Transfers complete synchronously.
            DMA_DSP_ADDRESS => Ok(self.dma.dsp_address),
            DMA_CPU_HIGH => Ok((self.dma.cpu_address >> 16) as u16),
            DMA_CPU_LOW => Ok(self.dma.cpu_address as u16),
            DMA_MASK => Ok(self.dma.mask),
            0xfffc..=0xffff => Ok(mail.dsp_read(address as u8)),
            _ => self
                .data
                .get(usize::from(address))
                .copied()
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
                *self
                    .data
                    .get_mut(usize::from(address))
                    .ok_or(DspFault::Data { pc, address })? = value
            }
        }
        Ok(())
    }

    fn read_register(&self, reg: usize, unsupported: DspFault) -> Result<u16, DspFault> {
        let value = match reg {
            0x0c..=0x0f => return Err(unsupported), // Hardware stacks need pop semantics.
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
        };
        Ok(value)
    }

    fn load_register(
        &mut self,
        reg: usize,
        value: u16,
        unsupported: DspFault,
    ) -> Result<(), DspFault> {
        match reg {
            0x0c..=0x0f => return Err(unsupported),
            0x10..=0x11 => {
                let acc = &mut self.accumulators[reg - 0x10];
                *acc = (*acc & 0xffff_ffff) | (i64::from(value as i8) << 32);
            }
            CR | 0x16 => self.registers[reg] = value & 0xff,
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
        Ok(())
    }

    fn set_flag(&mut self, bit: u16, enabled: bool) {
        self.registers[SR] = (self.registers[SR] & !bit) | if enabled { bit } else { 0 };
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

#[derive(Default)]
struct DspDma {
    control: u16,
    cpu_address: u32,
    dsp_address: u16,
    mask: u16,
}

impl DspDma {
    fn transfer(
        &self,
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
            for (out, word) in target.chunks_exact_mut(2).zip(words) {
                out.copy_from_slice(&word.to_be_bytes());
            }
        } else {
            let input = ram.read_bytes(self.cpu_address, bytes).ok_or(fault)?;
            for (word, input) in words.iter_mut().zip(input.chunks_exact(2)) {
                *word = u16::from_be_bytes([input[0], input[1]]);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
