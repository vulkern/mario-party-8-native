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
const HID4: u16 = 1011;
const L2CR: u16 = 1017;
const L2_INVALIDATE_IN_PROGRESS: u32 = 1;
const GQR0: u16 = 912;
const GQR7: u16 = 919;
const HID2: u16 = 920;
const HID2_LOCKED_CACHE_ENABLE: u32 = 1 << 28;

#[derive(Default)]
pub struct BootMachine {
    pub ram: WiiRam,
    hid0: u32,
    hid2: u32,
    hid4: u32,
    l2cr: u32,
    bat: [u32; 32],
    quantization: [u32; 8],
    // MMCR0, PMC1, PMC2, SIA, MMCR1, PMC3, PMC4.
    performance: [u32; 7],
    clock: TimeBase,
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
            TBL_WRITE | TBU_WRITE => {
                self.clock
                    .write_half(self.host_time_base(), number == TBU_WRITE, value);
            }
            HID0 => self.hid0 = value,
            HID2 => self.hid2 = value,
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
