// SPDX-License-Identifier: GPL-3.0-or-later

use crate::TIME_BASE_HZ;

const START_HIGH: u32 = 0x0c00_5030;
const START_LOW: u32 = 0x0c00_5032;
const CONTROL: u32 = 0x0c00_5036;
const BLOCKS_LEFT: u32 = 0x0c00_503a;
const ENABLE: u16 = 0x8000;
const BLOCK_COUNT: u16 = 0x7fff;
const START_DELAY: u64 = 17;

#[derive(Default)]
pub(crate) struct AudioDma {
    source: u32,
    control: u16,
    remaining: u16,
    enabled_at: Option<u64>,
    tick: u64,
    phase: u64,
}

impl AudioDma {
    pub(crate) fn enabled(&self) -> bool {
        self.control & ENABLE != 0
    }

    pub(crate) fn has_start_interrupt(&self) -> bool {
        self.enabled_at.is_some()
    }

    pub(crate) fn reset(&mut self) {
        self.control = 0;
        self.remaining = 0;
        self.enabled_at = None;
    }

    pub(crate) fn advance(&mut self, now: u64, blocks_per_second: u64) -> bool {
        let mut interrupt = self
            .enabled_at
            .is_some_and(|start| now.wrapping_sub(start) >= START_DELAY);
        if interrupt {
            self.enabled_at = None;
        }
        if !self.enabled() {
            return interrupt;
        }
        let elapsed = now.wrapping_sub(self.tick);
        self.tick = now;
        let scaled = u128::from(elapsed) * u128::from(blocks_per_second) + u128::from(self.phase);
        let hz = u128::from(TIME_BASE_HZ);
        let blocks = scaled / hz;
        self.phase = (scaled % hz) as u64;
        if blocks == 0 {
            return interrupt;
        }
        if blocks < u128::from(self.remaining) {
            self.remaining -= blocks as u16;
        } else {
            interrupt = true;
            let next_count = self.control & BLOCK_COUNT;
            self.remaining = if next_count == 0 {
                0
            } else {
                let additional = blocks - u128::from(self.remaining);
                next_count - (additional % u128::from(next_count)) as u16
            };
        }
        interrupt
    }

    pub(crate) fn read(&self, address: u32, bytes: u8) -> Option<u32> {
        match (address, bytes) {
            (START_HIGH, 4) => Some(self.source),
            (START_HIGH, 2) => Some(self.source >> 16),
            (START_LOW, 2) => Some(self.source & 0xffff),
            (CONTROL, 2) => Some(u32::from(self.control)),
            (BLOCKS_LEFT, 2) => Some(u32::from(self.remaining.saturating_sub(1))),
            _ => None,
        }
    }

    pub(crate) fn write(&mut self, address: u32, bytes: u8, value: u32, now: u64) -> bool {
        match (address, bytes) {
            (START_HIGH, 4) => self.source = value & 0x1fff_ffe0,
            (START_HIGH, 2) => self.source = (self.source & 0xffff) | ((value & 0x1fff) << 16),
            (START_LOW, 2) => self.source = (self.source & 0xffff_0000) | (value & 0xffe0),
            (CONTROL, 2) => {
                let was_enabled = self.enabled();
                self.control = value as u16;
                if self.enabled() && !was_enabled {
                    self.enabled_at = Some(now);
                    self.remaining = self.control & BLOCK_COUNT;
                    self.tick = now;
                    self.phase = 0;
                }
            }
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn irq_is_delayed_and_the_new_length_latches_on_reload() {
        let mut dma = AudioDma::default();
        let rate = 6_000;
        let block = TIME_BASE_HZ / rate;
        let start = 100;
        assert!(dma.write(START_HIGH, 4, 0xf000_105f, start));
        assert_eq!(dma.read(START_HIGH, 4), Some(0x1000_1040));
        assert!(dma.write(CONTROL, 2, 0x8003, start));
        assert_eq!(dma.read(BLOCKS_LEFT, 2), Some(2));
        assert!(!dma.advance(start + START_DELAY - 1, rate));
        assert!(dma.advance(start + START_DELAY, rate));
        assert!(!dma.advance(start + block, rate));
        assert_eq!(dma.read(BLOCKS_LEFT, 2), Some(1));
        assert!(dma.write(CONTROL, 2, 0x8002, start + block));
        assert!(!dma.advance(start + 2 * block, rate));
        assert_eq!(dma.read(BLOCKS_LEFT, 2), Some(0));
        assert!(dma.advance(start + 3 * block, rate));
        assert_eq!(dma.read(BLOCKS_LEFT, 2), Some(1));
        dma.reset();
        assert!(!dma.advance(start + 5 * block, rate));
        assert_eq!(dma.read(CONTROL, 2), Some(0));
        assert!(!dma.write(BLOCKS_LEFT, 2, 1, start));
    }
}
