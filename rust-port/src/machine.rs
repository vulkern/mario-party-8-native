// SPDX-License-Identifier: GPL-3.0-or-later
//! Subsystems of the Rust Wii boot machine.

use crate::memory::{LOCKED_CACHE, LOCKED_CACHE_SIZE, WiiRam};

const HID0: u16 = 1008;
const L2CR: u16 = 1017;
const L2_INVALIDATE_IN_PROGRESS: u32 = 1;
const GQR0: u16 = 912;
const GQR7: u16 = 919;
const HID2: u16 = 920;
const DBAT7U: u16 = 542;
const DBAT7L: u16 = 543;
const HID2_LOCKED_CACHE_ENABLE: u32 = 1 << 28;

#[derive(Default)]
pub struct BootMachine {
    pub ram: WiiRam,
    hid0: u32,
    hid2: u32,
    l2cr: u32,
    dbat7: [u32; 2],
    quantization: [u32; 8],
}

impl BootMachine {
    /// Values without a model return None so the CPU can stop at that instruction.
    pub fn read_spr(&self, number: u16) -> Option<u32> {
        match number {
            HID0 => Some(self.hid0),
            HID2 => Some(self.hid2),
            L2CR => Some(self.l2cr),
            DBAT7U => Some(self.dbat7[0]),
            DBAT7L => Some(self.dbat7[1]),
            GQR0..=GQR7 => Some(self.quantization[usize::from(number - GQR0)]),
            _ => None,
        }
    }

    /// Keep boot cache, DBAT7 and graphics quantization register values. Memory still
    /// uses fixed Wii aliases and does not implement general BAT translation.
    pub fn write_spr(&mut self, number: u16, value: u32) -> bool {
        match number {
            HID0 => self.hid0 = value,
            HID2 => self.hid2 = value,
            // RAM is coherent in the boot machine, so invalidation completes
            // immediately and the read-only busy bit stays clear.
            L2CR => self.l2cr = value & !L2_INVALIDATE_IN_PROGRESS,
            DBAT7U => self.dbat7[0] = value,
            DBAT7L => self.dbat7[1] = value,
            GQR0..=GQR7 => self.quantization[usize::from(number - GQR0)] = value,
            _ => return false,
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
