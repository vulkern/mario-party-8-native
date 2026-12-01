// SPDX-License-Identifier: GPL-3.0-or-later
//! Subsystems of the Rust Wii boot machine.

use std::time::{Duration, Instant};

use crate::TIME_BASE_HZ;
use crate::memory::{LOCKED_CACHE, LOCKED_CACHE_SIZE, WiiRam};

const TBL_READ: u16 = 268;
const TBU_READ: u16 = 269;
const TBL_WRITE: u16 = 284;
const TBU_WRITE: u16 = 285;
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
    clock: TimeBase,
}

struct TimeBase {
    started: Instant,
    guest_offset: u64,
}

impl Default for TimeBase {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            guest_offset: 0,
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
    /// Monotonic Wii ticks for device timing, independent of guest writes.
    pub fn host_time_base(&self) -> u64 {
        TimeBase::ticks(self.clock.started.elapsed())
    }

    /// Values without a model return None so the CPU can stop at that instruction.
    pub fn read_spr(&self, number: u16) -> Option<u32> {
        match number {
            TBL_READ => Some(self.clock.guest_ticks(self.host_time_base()) as u32),
            TBU_READ => Some((self.clock.guest_ticks(self.host_time_base()) >> 32) as u32),
            HID0 => Some(self.hid0),
            HID2 => Some(self.hid2),
            L2CR => Some(self.l2cr),
            DBAT7U => Some(self.dbat7[0]),
            DBAT7L => Some(self.dbat7[1]),
            GQR0..=GQR7 => Some(self.quantization[usize::from(number - GQR0)]),
            _ => None,
        }
    }

    /// Handle the time-base write aliases and boot-machine configuration registers.
    pub fn write_spr(&mut self, number: u16, value: u32) -> bool {
        match number {
            TBL_WRITE | TBU_WRITE => {
                self.clock
                    .write_half(self.host_time_base(), number == TBU_WRITE, value);
            }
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

#[cfg(test)]
mod tests {
    use super::*;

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
