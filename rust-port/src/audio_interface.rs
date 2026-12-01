// SPDX-License-Identifier: GPL-3.0-or-later

use crate::TIME_BASE_HZ;

const CONTROL: u32 = 0x0c00_6c00;
const VOLUME: u32 = CONTROL + 4;
const SAMPLE_COUNTER: u32 = CONTROL + 8;
const INTERRUPT_TIMING: u32 = CONTROL + 12;
const PLAYING: u32 = 1;
const STREAM_48_KHZ: u32 = 1 << 1;
const INTERRUPT_ENABLE: u32 = 1 << 2;
const INTERRUPT_FLAG: u32 = 1 << 3;
const INTERRUPT_VALID: u32 = 1 << 4;
const COUNTER_RESET: u32 = 1 << 5;
const DMA_32_KHZ: u32 = 1 << 6;
const CONFIGURATION: u32 =
    PLAYING | STREAM_48_KHZ | INTERRUPT_ENABLE | INTERRUPT_VALID | DMA_32_KHZ;

#[derive(Clone, Copy)]
pub(crate) struct AudioInterface {
    control: u32,
    volume: u32,
    samples: u32,
    interrupt_at: u32,
    last_tick: u64,
    phase: u64,
}

impl Default for AudioInterface {
    fn default() -> Self {
        Self {
            control: DMA_32_KHZ,
            volume: 0,
            samples: 0,
            interrupt_at: 0,
            last_tick: 0,
            phase: 0,
        }
    }
}

impl AudioInterface {
    pub(crate) fn dma_blocks_per_second(&self) -> u64 {
        if self.control & DMA_32_KHZ != 0 {
            4_000
        } else {
            6_000
        }
    }

    fn advance(&mut self, now: u64) {
        let elapsed = now.wrapping_sub(self.last_tick);
        self.last_tick = now;
        if self.control & PLAYING == 0 {
            return;
        }
        let rate = if self.control & STREAM_48_KHZ != 0 {
            48_000
        } else {
            32_000
        };
        let scaled = u128::from(elapsed) * rate + u128::from(self.phase);
        let ticks_per_second = u128::from(TIME_BASE_HZ);
        let samples = scaled / ticks_per_second;
        self.phase = (scaled % ticks_per_second) as u64;
        let distance = self.interrupt_at.wrapping_sub(self.samples);
        let distance = if distance == 0 {
            1u128 << 32
        } else {
            u128::from(distance)
        };
        if samples >= distance {
            self.control |= INTERRUPT_FLAG;
        }
        self.samples = self.samples.wrapping_add(samples as u32);
    }

    pub(crate) fn register(physical: u32) -> Option<u32> {
        let register = physical & !0x0100_0000;
        matches!(
            register,
            CONTROL | VOLUME | SAMPLE_COUNTER | INTERRUPT_TIMING
        )
        .then_some(register)
    }

    pub(crate) fn read(mut self, register: u32, now: u64) -> u32 {
        self.advance(now);
        match register {
            CONTROL => self.control,
            VOLUME => self.volume,
            SAMPLE_COUNTER => self.samples,
            INTERRUPT_TIMING => self.interrupt_at,
            _ => unreachable!(),
        }
    }

    pub(crate) fn write(&mut self, register: u32, value: u32, now: u64) {
        self.advance(now);
        match register {
            CONTROL => {
                let flag = self.control & INTERRUPT_FLAG & !value;
                self.control = (value & CONFIGURATION) | flag;
                if value & COUNTER_RESET != 0 {
                    self.samples = 0;
                    self.phase = 0;
                }
            }
            VOLUME => self.volume = value & 0xffff,
            SAMPLE_COUNTER => {
                self.samples = value;
                self.phase = 0;
            }
            INTERRUPT_TIMING => self.interrupt_at = value,
            _ => unreachable!(),
        }
    }

    pub(crate) fn interrupt_pending(mut self, now: u64) -> bool {
        self.advance(now);
        self.control & (INTERRUPT_FLAG | INTERRUPT_ENABLE) == INTERRUPT_FLAG | INTERRUPT_ENABLE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counter_pauses_wraps_and_raises_the_interrupt_at_the_programmed_sample() {
        let mut ai = AudioInterface::default();
        let millisecond = TIME_BASE_HZ / 1000;
        let settings = PLAYING | STREAM_48_KHZ | INTERRUPT_ENABLE;
        ai.write(SAMPLE_COUNTER, u32::MAX - 31, 0);
        ai.write(INTERRUPT_TIMING, 16, 0);
        ai.write(CONTROL, settings, 0);
        assert!(!ai.interrupt_pending(millisecond - 1));
        assert_eq!(ai.read(SAMPLE_COUNTER, millisecond), 16);
        assert!(ai.interrupt_pending(millisecond));
        ai.write(CONTROL, INTERRUPT_ENABLE | INTERRUPT_FLAG, millisecond);
        assert!(!ai.interrupt_pending(3 * millisecond));
        assert_eq!(ai.read(SAMPLE_COUNTER, 3 * millisecond), 16);
        ai.write(CONTROL, PLAYING | COUNTER_RESET, 3 * millisecond);
        assert_eq!(ai.read(SAMPLE_COUNTER, 4 * millisecond), 32);
        assert_eq!(ai.read(CONTROL, 4 * millisecond), PLAYING | INTERRUPT_FLAG);
    }
}
