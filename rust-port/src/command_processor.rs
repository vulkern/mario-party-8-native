// SPDX-License-Identifier: GPL-3.0-or-later

use crate::{memory::WiiRam, processor_interface::ProcessorInterface};

const BASE: u32 = 0x0c00_0000;
const PIPE: u32 = 0x0c00_8000;
const BURST: usize = 32;
const FIFO_BASE: usize = 0;
const FIFO_END: usize = 1;
const HIGH_MARK: usize = 2;
const LOW_MARK: usize = 3;
const DISTANCE: usize = 4;
const WRITE_POINTER: usize = 5;
const READ_POINTER: usize = 6;
const BREAKPOINT: usize = 7;

const READ_ENABLE: u16 = 1;
const BREAK_IRQ: u16 = 2;
const OVERFLOW_IRQ: u16 = 4;
const UNDERFLOW_IRQ: u16 = 8;
const LINK_ENABLE: u16 = 16;
const BREAK_ENABLE: u16 = 32;
const OVERFLOW: u16 = 1;
const UNDERFLOW: u16 = 2;
const IDLE: u16 = 12;
const REACHED_BREAKPOINT: u16 = 16;

#[derive(Default)]
pub(crate) struct CommandProcessor {
    control: u16,
    watermark_flags: u16,
    performance_select: u16,
    unknown_0a: u16,
    fifo: [u32; 8],
    gather: [u8; BURST],
    gather_len: usize,
}

impl CommandProcessor {
    pub(crate) fn register(physical: u32) -> Option<u32> {
        let offset = physical.checked_sub(BASE)?;
        (offset <= 0x3e && offset & 1 == 0).then_some(offset)
    }

    pub(crate) fn is_pipe(physical: u32) -> bool {
        (PIPE..PIPE + 0x1000).contains(&physical)
    }

    pub(crate) fn read(&self, offset: u32, bytes: u8) -> Option<u32> {
        if bytes == 4 && offset & 3 == 0 {
            return Some(
                u32::from(self.read_half(offset)?) << 16 | u32::from(self.read_half(offset + 2)?),
            );
        }
        (bytes == 2).then_some(())?;
        self.read_half(offset).map(u32::from)
    }

    fn read_half(&self, offset: u32) -> Option<u16> {
        let value = match offset {
            0 => self.status(),
            2 => self.control,
            4 => 0,
            6 => self.performance_select,
            0x0a => self.unknown_0a,
            0x20..=0x3e => (self.fifo[((offset - 0x20) / 4) as usize] >> ((offset & 2) * 8)) as u16,
            _ => return None,
        };
        Some(value)
    }

    pub(crate) fn write(&mut self, offset: u32, bytes: u8, value: u32) -> bool {
        if bytes == 4 && (0x20..=0x3c).contains(&offset) && offset & 3 == 0 {
            self.write(offset, 2, value >> 16);
            return self.write(offset + 2, 2, value);
        }
        if bytes != 2 {
            return false;
        }
        match offset {
            2 => self.control = value as u16 & 0x3f,
            4 => self.watermark_flags &= !(value as u16 & (OVERFLOW | UNDERFLOW)),
            6 => self.performance_select = value as u16 & 7,
            0x0a => self.unknown_0a = value as u16 & 255,
            0x20..=0x3e => {
                let slot = &mut self.fifo[((offset - 0x20) / 4) as usize];
                *slot = if offset & 2 == 0 {
                    (*slot & 0xffff_0000) | (value & 0xffe0)
                } else {
                    (*slot & 0xffff) | ((value & 0x1fff) << 16)
                };
            }
            _ => return false,
        }
        true
    }

    fn at_breakpoint(&self) -> bool {
        self.control & BREAK_ENABLE != 0 && self.fifo[READ_POINTER] == self.fifo[BREAKPOINT]
    }

    fn status(&self) -> u16 {
        let idle =
            self.control & READ_ENABLE == 0 || self.fifo[DISTANCE] == 0 || self.at_breakpoint();
        self.watermark_flags
            | if idle { IDLE } else { 0 }
            | if self.at_breakpoint() {
                REACHED_BREAKPOINT
            } else {
                0
            }
    }

    pub(crate) fn interrupt_pending(&self) -> bool {
        self.watermark_flags & (self.control >> 2) != 0
            || self.control & BREAK_IRQ != 0 && self.at_breakpoint()
    }

    fn update_watermarks(&mut self) {
        let bytes = self.fifo[DISTANCE];
        if self.control & OVERFLOW_IRQ != 0 && bytes >= self.fifo[HIGH_MARK] {
            self.watermark_flags |= OVERFLOW;
        }
        if self.control & UNDERFLOW_IRQ != 0 && bytes <= self.fifo[LOW_MARK] {
            self.watermark_flags |= UNDERFLOW;
        }
    }

    pub(crate) fn reset_gather_pipe(&mut self) {
        self.gather_len = 0;
    }

    pub(crate) fn gather_pending(&self) -> bool {
        self.gather_len != 0
    }

    pub(crate) fn reset_fifo(&mut self) {
        self.reset_gather_pipe();
        self.fifo[DISTANCE] = 0;
        self.fifo[READ_POINTER] = self.fifo[WRITE_POINTER];
        self.watermark_flags = 0;
    }

    pub(crate) fn write_pipe(
        &mut self,
        bytes: u8,
        value: u64,
        pi: &mut ProcessorInterface,
        ram: &mut WiiRam,
    ) -> bool {
        if !matches!(bytes, 1 | 2 | 4 | 8) {
            return false;
        }
        let value = value.to_be_bytes();
        let input = &value[8 - usize::from(bytes)..];
        let available = BURST - self.gather_len;
        if input.len() < available {
            let end = self.gather_len + input.len();
            self.gather[self.gather_len..end].copy_from_slice(input);
            self.gather_len = end;
            return true;
        }

        let (base, end, write) = pi.fifo_window();
        let linked = self.control & LINK_ENABLE != 0 && base == self.fifo[FIFO_BASE];
        if !(base..=end).contains(&write)
            || linked && self.fifo[DISTANCE] >= end - base + BURST as u32
        {
            return false;
        }
        let Some(target) = ram.dma_bytes(write, BURST) else {
            return false;
        };
        target[..self.gather_len].copy_from_slice(&self.gather[..self.gather_len]);
        target[self.gather_len..].copy_from_slice(&input[..available]);
        let next = if linked && write == end {
            base
        } else {
            write + BURST as u32
        };
        pi.set_fifo_write(next);
        self.gather_len = input.len() - available;
        self.gather[..self.gather_len].copy_from_slice(&input[available..]);
        if linked {
            self.fifo[WRITE_POINTER] = next;
            self.fifo[DISTANCE] += BURST as u32;
            self.update_watermarks();
        }
        true
    }

    pub(crate) fn take_burst(&mut self, ram: &mut WiiRam) -> Option<[u8; BURST]> {
        if self.control & READ_ENABLE == 0
            || self.fifo[DISTANCE] < BURST as u32
            || self.at_breakpoint()
        {
            return None;
        }
        let read = self.fifo[READ_POINTER];
        let base = self.fifo[FIFO_BASE];
        let end = self.fifo[FIFO_END];
        if !(base..=end).contains(&read) {
            return None;
        }
        let burst = ram.dma_bytes(read, BURST)?.try_into().ok()?;
        self.fifo[READ_POINTER] = if read == end {
            base
        } else {
            read + BURST as u32
        };
        self.fifo[DISTANCE] -= BURST as u32;
        self.update_watermarks();
        Some(burst)
    }
}
