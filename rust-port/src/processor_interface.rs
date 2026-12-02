// SPDX-License-Identifier: GPL-3.0-or-later
//! Processor Interface registers for the Wii reset code and graphics bus.

const FIFO_BASE: u32 = 0x0c00_300c;
const FIFO_END: u32 = 0x0c00_3010;
const FIFO_WRITE: u32 = 0x0c00_3014;
const ERROR_CAUSE: u32 = 0x0c00_301c;
const ERROR_ADDRESS: u32 = 0x0c00_3020;
const RESET_CODE: u32 = 0x0c00_3024;
const UNKNOWN: u32 = 0x0c00_3028;
const FLIPPER_REVISION: u32 = 0x0c00_302c;
const BUS_STRENGTH: u32 = 0x0c00_3030;
const FIFO_ADDRESS_MASK: u32 = 0x1fff_ffe0;

pub(crate) struct ProcessorInterface {
    fifo_start: u32,
    fifo_end: u32,
    fifo_write: u32,
    error_cause: u32,
    reset_code: u32,
    unknown: u32,
    bus_strength: u32,
}

impl Default for ProcessorInterface {
    fn default() -> Self {
        Self {
            fifo_start: 0,
            fifo_end: 0,
            fifo_write: 0,
            error_cause: 0,
            reset_code: 0,
            unknown: 0x1ff,
            bus_strength: 0x0249_2492,
        }
    }
}

impl ProcessorInterface {
    pub(crate) fn fifo_window(&self) -> (u32, u32, u32) {
        (self.fifo_start, self.fifo_end, self.fifo_write)
    }

    pub(crate) fn set_fifo_write(&mut self, pointer: u32) {
        self.fifo_write = pointer & FIFO_ADDRESS_MASK;
    }

    pub(crate) fn read_word(&self, address: u32) -> Option<u32> {
        Some(match address {
            FIFO_BASE => self.fifo_start,
            FIFO_END => self.fifo_end,
            FIFO_WRITE => self.fifo_write,
            ERROR_CAUSE => self.error_cause,
            ERROR_ADDRESS => 0,
            RESET_CODE => self.reset_code,
            UNKNOWN => self.unknown,
            FLIPPER_REVISION => 0x2465_00b1,
            BUS_STRENGTH => self.bus_strength,
            _ => return None,
        })
    }

    pub(crate) fn write_word(&mut self, address: u32, value: u32) -> bool {
        match address {
            FIFO_BASE => self.fifo_start = value & FIFO_ADDRESS_MASK,
            FIFO_END => self.fifo_end = value & FIFO_ADDRESS_MASK,
            FIFO_WRITE => self.fifo_write = value & FIFO_ADDRESS_MASK,
            ERROR_CAUSE => self.error_cause = value & 7,
            RESET_CODE => self.reset_code = value,
            UNKNOWN => self.unknown = value & 0x3ff,
            BUS_STRENGTH => self.bus_strength = value & 0x07ff_ffff,
            _ => return false,
        }
        true
    }
}
