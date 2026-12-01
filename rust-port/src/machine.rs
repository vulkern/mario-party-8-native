// SPDX-License-Identifier: GPL-3.0-or-later
//! Subsystems of the Rust Wii boot machine.

use crate::memory::WiiRam;

const HID2: u16 = 920;

#[derive(Default)]
pub struct BootMachine {
    pub ram: WiiRam,
    hid2: u32,
}

impl BootMachine {
    /// Values without a model return None so the CPU can stop at that instruction.
    pub fn read_spr(&self, number: u16) -> Option<u32> {
        match number {
            HID2 => Some(self.hid2),
            _ => None,
        }
    }

    /// Retain HID2 for consumers such as paired-single and locked-cache
    /// execution. The instructions and devices that consume it are separate.
    pub fn write_spr(&mut self, number: u16, value: u32) -> bool {
        match number {
            HID2 => self.hid2 = value,
            _ => return false,
        }
        true
    }
}
