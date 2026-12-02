// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::VecDeque;

use crate::{TIME_BASE_HZ, memory::WiiRam};

const START_HIGH: u32 = 0x0c00_5030;
const START_LOW: u32 = 0x0c00_5032;
const CONTROL: u32 = 0x0c00_5036;
const BLOCKS_LEFT: u32 = 0x0c00_503a;
const ENABLE: u16 = 0x8000;
const BLOCK_COUNT: u16 = 0x7fff;
const START_DELAY: u64 = 17;
const BLOCK_BYTES: u32 = 32;
const FRAMES_PER_BLOCK: usize = 8;
const PCM_CAPACITY: usize = 512;

/// One block of signed PCM from Wii audio DMA, in host-endian channel order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioDmaBlock {
    pub sample_rate_hz: u32,
    /// Each frame contains the left sample followed by the right sample.
    pub frames: [[i16; 2]; FRAMES_PER_BLOCK],
}

/// A programmed or latched audio buffer in Wii physical memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioDmaBuffer {
    pub physical_address: u32,
    pub block_count: u16,
}

impl AudioDmaBuffer {
    /// Even a zero block count causes a single-block read on each reload.
    pub fn bytes(self) -> u32 {
        u32::from(self.block_count.max(1)) * BLOCK_BYTES
    }
}

/// The current audio DMA read cursor and the register values for the next reload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioDmaSourceSnapshot {
    pub enabled: bool,
    pub latched: Option<AudioDmaBuffer>,
    pub next_physical_address: Option<u32>,
    pub remaining_blocks: u16,
    pub programmed: AudioDmaBuffer,
}

#[derive(Default)]
pub(crate) struct AudioDma {
    source: u32,
    current_source: u32,
    latched: Option<AudioDmaBuffer>,
    control: u16,
    remaining: u16,
    enabled_at: Option<u64>,
    tick: u64,
    phase: u64,
    pcm: VecDeque<AudioDmaBlock>,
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
        self.latched = None;
        self.pcm.clear();
    }

    fn programmed_buffer(&self) -> AudioDmaBuffer {
        AudioDmaBuffer {
            physical_address: self.source,
            block_count: self.control & BLOCK_COUNT,
        }
    }

    pub(crate) fn source_snapshot(&self) -> AudioDmaSourceSnapshot {
        AudioDmaSourceSnapshot {
            enabled: self.enabled(),
            latched: self.latched,
            next_physical_address: self.latched.map(|_| self.current_source),
            remaining_blocks: self.remaining,
            programmed: self.programmed_buffer(),
        }
    }

    pub(crate) fn pop_pcm(&mut self) -> Option<AudioDmaBlock> {
        self.pcm.pop_front()
    }

    pub(crate) fn advance(&mut self, now: u64, blocks_per_second: u64, ram: &WiiRam) -> bool {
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
        // Before the next block is due, the whole scaled value is the remainder.
        if scaled < hz {
            self.phase = scaled as u64;
            return interrupt;
        }
        let blocks = scaled / hz;
        self.phase = (scaled % hz) as u64;
        let until_reload = u128::from(self.remaining.max(1));
        let next_count = self.control & BLOCK_COUNT;
        let next_period = u128::from(next_count.max(1));

        // Keep the newest complete blocks. A long gap only needs to read as
        // many blocks as the host can drain, while DMA still advances in full.
        let retained = blocks.min(PCM_CAPACITY as u128) as usize;
        let discard = (self.pcm.len() + retained).saturating_sub(PCM_CAPACITY);
        self.pcm.drain(..discard);
        let sample_rate_hz = (blocks_per_second * FRAMES_PER_BLOCK as u64) as u32;
        for index in blocks - retained as u128..blocks {
            let address = if index < until_reload {
                self.current_source + index as u32 * BLOCK_BYTES
            } else {
                self.source + ((index - until_reload) % next_period) as u32 * BLOCK_BYTES
            };
            let mut frames = [[0; 2]; FRAMES_PER_BLOCK];
            if let Some(input) = ram.read_bytes(address, BLOCK_BYTES as usize) {
                for (frame, samples) in frames.iter_mut().zip(input.chunks_exact(4)) {
                    // Wii audio DMA stores right then left, each in big endian.
                    *frame = [
                        i16::from_be_bytes([samples[2], samples[3]]),
                        i16::from_be_bytes([samples[0], samples[1]]),
                    ];
                }
            }
            self.pcm.push_back(AudioDmaBlock {
                sample_rate_hz,
                frames,
            });
        }

        if blocks < until_reload {
            self.remaining -= blocks as u16;
            self.current_source += blocks as u32 * BLOCK_BYTES;
        } else {
            interrupt = true;
            let consumed_after_reload = ((blocks - until_reload) % next_period) as u16;
            self.remaining = next_count - consumed_after_reload;
            self.current_source = self.source + u32::from(consumed_after_reload) * BLOCK_BYTES;
            self.latched = Some(self.programmed_buffer());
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
                    self.current_source = self.source;
                    self.latched = Some(self.programmed_buffer());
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
    fn source_snapshot_distinguishes_the_latched_buffer_from_the_next_programmed_buffer() {
        let mut dma = AudioDma::default();
        let ram = WiiRam::default();
        let initial = dma.source_snapshot();
        assert!(!initial.enabled);
        assert_eq!(initial.latched, None);
        assert_eq!(initial.next_physical_address, None);

        let rate = 6_000;
        let period = TIME_BASE_HZ / rate;
        let old_buffer = AudioDmaBuffer {
            physical_address: 0x1000_2000,
            block_count: 3,
        };
        let next_buffer = AudioDmaBuffer {
            physical_address: 0x3000,
            block_count: 2,
        };
        assert!(dma.write(START_HIGH, 4, 0x9000_2007, 0));
        assert!(dma.write(CONTROL, 2, 0x8003, 0));
        assert!(dma.advance(period, rate, &ram)); // Delayed startup IRQ, one block consumed.
        assert!(dma.write(START_HIGH, 4, next_buffer.physical_address, period));
        assert!(dma.write(CONTROL, 2, 0x8002, period));
        assert_eq!(
            dma.source_snapshot(),
            AudioDmaSourceSnapshot {
                enabled: true,
                latched: Some(old_buffer),
                next_physical_address: Some(old_buffer.physical_address + BLOCK_BYTES),
                remaining_blocks: 2,
                programmed: next_buffer,
            }
        );
        assert_eq!(old_buffer.bytes(), 96);

        assert!(dma.advance(3 * period, rate, &ram));
        assert_eq!(dma.source_snapshot().latched, Some(next_buffer));
        assert_eq!(dma.source_snapshot().next_physical_address, Some(0x3000));
        assert!(dma.write(CONTROL, 2, 0, 3 * period));
        let disabled = dma.source_snapshot();
        assert!(!disabled.enabled);
        assert_eq!(disabled.latched, Some(next_buffer));
        assert_eq!(disabled.programmed.bytes(), BLOCK_BYTES);
        dma.reset();
        assert_eq!(dma.source_snapshot().latched, None);
    }

    #[test]
    fn irq_is_delayed_and_the_new_length_latches_on_reload() {
        let mut dma = AudioDma::default();
        let ram = WiiRam::default();
        let rate = 6_000;
        let block = TIME_BASE_HZ / rate;
        let start = 100;
        assert!(dma.write(START_HIGH, 4, 0xf000_105f, start));
        assert_eq!(dma.read(START_HIGH, 4), Some(0x1000_1040));
        assert!(dma.write(CONTROL, 2, 0x8003, start));
        assert_eq!(dma.read(BLOCKS_LEFT, 2), Some(2));
        assert!(!dma.advance(start + START_DELAY - 1, rate, &ram));
        assert!(dma.advance(start + START_DELAY, rate, &ram));
        assert!(!dma.advance(start + block, rate, &ram));
        assert_eq!(dma.read(BLOCKS_LEFT, 2), Some(1));
        assert!(dma.write(CONTROL, 2, 0x8002, start + block));
        assert!(!dma.advance(start + 2 * block, rate, &ram));
        assert_eq!(dma.read(BLOCKS_LEFT, 2), Some(0));
        assert!(dma.advance(start + 3 * block, rate, &ram));
        assert_eq!(dma.read(BLOCKS_LEFT, 2), Some(1));
        dma.reset();
        assert!(!dma.advance(start + 5 * block, rate, &ram));
        assert_eq!(dma.read(CONTROL, 2), Some(0));
        assert_eq!(dma.pop_pcm(), None);
        assert!(!dma.write(BLOCKS_LEFT, 2, 1, start));
    }

    #[test]
    fn captures_real_stereo_words_from_the_latched_address_at_both_rates() {
        let mut ram = WiiRam::default();
        let source = 0x1000_1000;
        let next = 0x0020_0000;
        for i in 0..FRAMES_PER_BLOCK as u32 {
            assert!(ram.write(source + i * 4, 4, ((0x8000 + i) << 16) | (0x7fff - i)));
        }
        assert!(ram.write(source + BLOCK_BYTES, 4, 0xffff_1234));
        assert!(ram.write(next, 4, 0x4000_ffff));

        for (rate, sample_rate_hz) in [(4_000, 32_000), (6_000, 48_000)] {
            let mut dma = AudioDma::default();
            let first = TIME_BASE_HZ.div_ceil(rate);
            assert!(!dma.advance(first, rate, &ram));
            assert_eq!(dma.pop_pcm(), None);
            dma.write(START_HIGH, 4, source, first);
            dma.write(CONTROL, 2, 0x8002, first);
            dma.write(START_HIGH, 4, next, first);
            assert!(dma.advance(first * 2 - 1, rate, &ram));
            assert_eq!(dma.pop_pcm(), None);
            assert!(!dma.advance(first * 2, rate, &ram));
            let captured = dma.pop_pcm().unwrap();
            assert_eq!(captured.sample_rate_hz, sample_rate_hz);
            for (i, frame) in captured.frames.into_iter().enumerate() {
                assert_eq!(frame, [i16::MAX - i as i16, i16::MIN + i as i16]);
            }
            assert!(dma.advance(first + (2 * TIME_BASE_HZ).div_ceil(rate), rate, &ram));
            assert_eq!(dma.pop_pcm().unwrap().frames[0], [0x1234, -1]);
            assert!(!dma.advance(first + (3 * TIME_BASE_HZ).div_ceil(rate), rate, &ram));
            assert_eq!(dma.pop_pcm().unwrap().frames[0], [-1, 0x4000]);
            dma.write(CONTROL, 2, 0, first * 4);
            assert!(!dma.advance(first * 20, rate, &ram));
            assert_eq!(dma.pop_pcm(), None);
        }
    }

    #[test]
    fn long_catch_up_retains_only_recent_blocks_and_advances_the_read_cursor() {
        let mut ram = WiiRam::default();
        let source = 0x1000;
        assert!(ram.write(source, 4, 0x0000_0011));
        assert!(ram.write(source + BLOCK_BYTES, 4, 0x0000_0022));
        let mut dma = AudioDma::default();
        let rate = 6_000;
        let period = TIME_BASE_HZ / rate;
        dma.write(START_HIGH, 4, source, 0);
        dma.write(CONTROL, 2, 0x8002, 0);
        let elapsed = 1_025;
        assert!(dma.advance(elapsed * period, rate, &ram));
        for i in 0..PCM_CAPACITY {
            let left = if i % 2 == 0 { 0x22 } else { 0x11 };
            assert_eq!(dma.pop_pcm().unwrap().frames[0], [left, 0]);
        }
        assert_eq!(dma.pop_pcm(), None);
        assert!(dma.advance((elapsed + 1) * period, rate, &ram));
        assert_eq!(dma.pop_pcm().unwrap().frames[0], [0x22, 0]);
    }

    #[test]
    fn short_polls_preserve_fractional_phase_across_rate_changes_and_tick_wrap() {
        let ram = WiiRam::default();
        let start = u64::MAX - 10_000;
        let mut dma = AudioDma::default();
        assert!(dma.write(CONTROL, 2, 0x8003, start));
        for elapsed in 1..=7_001 {
            let now = start.wrapping_add(elapsed);
            assert_eq!(dma.advance(now, 4_000, &ram), elapsed == START_DELAY);
        }
        assert_eq!(dma.phase, 28_004_000);
        assert_eq!(dma.pop_pcm(), None);

        let next_block = (TIME_BASE_HZ - dma.phase).div_ceil(6_000);
        for elapsed in 1..next_block {
            let now = start.wrapping_add(7_001 + elapsed);
            assert!(!dma.advance(now, 6_000, &ram));
        }
        assert_eq!(dma.pop_pcm(), None);
        assert!(!dma.advance(start.wrapping_add(7_001 + next_block), 6_000, &ram));
        assert_eq!(dma.pop_pcm().unwrap().sample_rate_hz, 48_000);
        assert_eq!(dma.phase, 2_000);
        assert_eq!(dma.read(BLOCKS_LEFT, 2), Some(1));
    }
}
