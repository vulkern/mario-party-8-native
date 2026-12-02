// SPDX-License-Identifier: GPL-3.0-or-later

use crate::{
    gx_framebuffer::DisplayBuffer,
    video::{Beam, Timing},
};

const BASE: u32 = 0x0c00_2000;
const LAST: u32 = 0x70;
const CONTROL: usize = 1;
const ODD_BLANKING: usize = 0x0c / 2;
const EVEN_BLANKING: usize = 0x10 / 2;
const FB_TOP: usize = 0x1c / 2;
const FB_BOTTOM: usize = 0x24 / 2;
const BEAM_VERTICAL: usize = 0x2c / 2;
const BEAM_HORIZONTAL: usize = 0x2e / 2;
const INTERRUPTS: usize = 0x30 / 2;
const LAST_INTERRUPT: usize = 0x3e / 2;
const PICTURE_CONFIG: usize = 0x48 / 2;
const CLOCK: usize = 0x6c / 2;
const DTV_STATUS: usize = 0x6e / 2;
const FLAG: u32 = 0x8000_0000;
const ENABLE: u32 = 0x1000_0000;
// Outside this range, f64 tick arithmetic can round by more than one tick.
const MAX_CACHED_TICK: u64 = 1 << 52;

enum InterruptPoll {
    Uncached,
    Disabled,
    Clear { checked_at: u64, recheck_at: u64 },
    Pending { checked_at: u64 },
}

pub(crate) struct VideoInterface {
    words: [u16; LAST as usize / 2 + 1],
    timing: Timing,
    beam: Beam,
    last_write_tick: u64,
    interrupt_poll: InterruptPoll,
}

impl Default for VideoInterface {
    fn default() -> Self {
        let mut words = [0; LAST as usize / 2 + 1];
        words[DTV_STATUS] = 1; // Component video is connected.
        Self {
            words,
            timing: Timing::from_registers(0, 0, 0, 0, 0),
            beam: Beam::from_tick(1),
            last_write_tick: 1,
            interrupt_poll: InterruptPoll::Disabled,
        }
    }
}

impl VideoInterface {
    pub(crate) fn offset(physical: u32) -> Option<u32> {
        let offset = (physical & !0x0100_0000).checked_sub(BASE)?;
        (offset <= LAST + 1).then_some(offset)
    }

    fn word(&self, index: usize) -> u32 {
        (u32::from(self.words[index]) << 16) | u32::from(self.words[index + 1])
    }

    /// Snapshot XFB selection from the current VI registers. Field order is
    /// derived from pre-blanking for ordinary interlaced modes.
    pub(crate) fn display_fields(&self) -> Option<(DisplayBuffer, Option<DisplayBuffer>)> {
        let control = self.words[CONTROL];
        if control & 1 == 0 || control & 8 != 0 {
            return None; // Disabled video or stereoscopic scanout.
        }
        let vertical = self.words[0];
        let height = usize::from((vertical >> 4) & 0x3ff);
        let picture = self.words[PICTURE_CONFIG];
        let width = usize::from((picture >> 8) & 0x7f) * 16;
        let stride = usize::from(picture & 0xff) * 32;
        if width == 0 || height == 0 || stride < width * 2 {
            return None;
        }
        let page_offset = self.word(FB_TOP) & 0x1000_0000 != 0;
        let buffer = |register| {
            let info = self.word(register);
            let base = info & 0x00ff_ffff;
            if info & 0x0f00_0000 != 0 || base == 0 {
                return None; // Horizontal XFB offset is not modeled.
            }
            let address = if page_offset { base << 5 } else { base };
            Some(DisplayBuffer {
                address,
                width,
                height,
                stride,
            })
        };
        let top = buffer(FB_TOP)?;
        let even = self.word(EVEN_BLANKING);
        let even_half_lines = 3 * u32::from(vertical & 0xf)
            + (even & 0x3ff)
            + ((even >> 16) & 0x3ff)
            + (2 * height as u32);
        if control & 4 != 0 || even_half_lines & 1 == 0 {
            return Some((top, None));
        }
        let bottom = buffer(FB_BOTTOM)?;
        if (even & 0x3ff) < (self.word(ODD_BLANKING) & 0x3ff) {
            Some((bottom, Some(top)))
        } else {
            Some((top, Some(bottom)))
        }
    }

    fn interrupt_words(&self) -> [u32; 4] {
        std::array::from_fn(|index| self.word(INTERRUPTS + index * 2))
    }

    fn project(&self, now: u64, mut interrupts: [u32; 4]) -> (Beam, [u32; 4]) {
        let mut beam = self.beam;
        let events = beam.advance_comparators(self.timing, now.max(1), interrupts);
        for (index, register) in interrupts.iter_mut().enumerate() {
            if events & (2 << index) != 0 {
                *register |= FLAG;
            }
        }
        (beam, interrupts)
    }

    fn read_half(&self, index: usize, now: u64) -> u16 {
        match index {
            BEAM_VERTICAL | BEAM_HORIZONTAL => {
                let (vertical, horizontal) = self.beam.position(self.timing, now.max(1));
                if index == BEAM_VERTICAL {
                    vertical as u16
                } else {
                    horizontal as u16
                }
            }
            INTERRUPTS..=LAST_INTERRUPT if index & 1 == 0 => {
                (self.project(now, self.interrupt_words()).1[(index - INTERRUPTS) / 2] >> 16) as u16
            }
            _ => self.words[index],
        }
    }

    pub(crate) fn read(&self, offset: u32, bytes: u8, now: u64) -> Option<u32> {
        let index = offset as usize / 2;
        match bytes {
            1 => {
                let shift = 8 * (1 - (offset & 1));
                Some(u32::from(self.read_half(index, now) >> shift) & 0xff)
            }
            2 if offset & 1 == 0 => Some(u32::from(self.read_half(index, now))),
            4 if offset & 3 == 0 && offset + 2 <= LAST => Some(
                (u32::from(self.read_half(index, now)) << 16)
                    | u32::from(self.read_half(index + 1, now)),
            ),
            _ => None,
        }
    }

    pub(crate) fn write(&mut self, offset: u32, bytes: u8, value: u32, now: u64) -> bool {
        if !matches!((bytes, offset & 3), (2, 0 | 2) | (4, 0)) || (bytes == 4 && offset + 2 > LAST)
        {
            return false;
        }
        let (beam, interrupts) = self.project(now, self.interrupt_words());
        self.beam = beam;
        for (index, register) in interrupts.into_iter().enumerate() {
            self.words[INTERRUPTS + index * 2] = (register >> 16) as u16;
        }
        let index = offset as usize / 2;
        if bytes == 4 {
            self.write_half(index, (value >> 16) as u16, now);
            self.write_half(index + 1, value as u16, now);
        } else {
            self.write_half(index, value as u16, now);
        }
        // Writes commit the projected beam and flags as well as changing registers.
        self.last_write_tick = now.max(1);
        self.interrupt_poll = InterruptPoll::Uncached;
        true
    }

    fn write_half(&mut self, index: usize, value: u16, now: u64) {
        let previous = self.words[index];
        match index {
            BEAM_VERTICAL | BEAM_HORIZONTAL | DTV_STATUS => return,
            CONTROL => {
                self.words[index] = value & 0x03fd;
                if value & 2 != 0 {
                    self.words[INTERRUPTS..INTERRUPTS + 8].fill(0);
                    self.beam = Beam::from_tick(now);
                }
            }
            CLOCK => self.words[index] = value & 1,
            FB_TOP | FB_BOTTOM if value & 0xe000 != 0 => self.words[index] = value & !0x1000,
            _ => self.words[index] = value,
        }
        if previous != self.words[index] && matches!(index, 0 | 2 | 3 | 6..=9 | CLOCK) {
            self.timing = Timing::from_registers(
                u32::from(self.words[0]),
                self.word(2),
                self.word(6),
                self.word(8),
                u32::from(self.words[CLOCK]),
            );
            self.beam = Beam::from_tick(now);
        }
    }

    pub(crate) fn interrupt_pending(&mut self, now: u64) -> bool {
        let now = now.max(1);
        match self.interrupt_poll {
            InterruptPoll::Disabled => return false,
            InterruptPoll::Pending { checked_at } if now >= checked_at => return true,
            InterruptPoll::Clear {
                checked_at,
                recheck_at,
            } if now == checked_at || (checked_at..recheck_at).contains(&now) => return false,
            _ => {}
        }

        let interrupts = self.interrupt_words();
        if !interrupts.iter().any(|word| word & ENABLE != 0) {
            self.interrupt_poll = InterruptPoll::Disabled;
            return false;
        }
        let any_pending = |words: [u32; 4]| {
            words
                .into_iter()
                .any(|word| word & (ENABLE | FLAG) == ENABLE | FLAG)
        };
        if any_pending(interrupts) {
            self.interrupt_poll = InterruptPoll::Pending { checked_at: 0 };
            return true;
        }

        let (beam, projected) = self.project(now, interrupts);
        let pending = any_pending(projected);
        if now >= self.last_write_tick && now < MAX_CACHED_TICK {
            // Leave the real beam and register flags untouched. next_due rounds
            // up even on an exact tick, so recheck early to cover that tick and
            // rounding in the fractional half-line calculation.
            self.interrupt_poll = if pending {
                InterruptPoll::Pending { checked_at: now }
            } else {
                let recheck_at = beam
                    .next_due(self.timing, now, interrupts)
                    .saturating_sub(2);
                InterruptPoll::Clear {
                    checked_at: now,
                    recheck_at,
                }
            };
        }
        pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_pending(video: &VideoInterface, tick: u64) -> bool {
        video
            .project(tick, video.interrupt_words())
            .1
            .iter()
            .any(|word| word & (ENABLE | FLAG) == ENABLE | FLAG)
    }

    fn compare_poll(video: &mut VideoInterface, tick: u64) {
        assert_eq!(
            video.interrupt_pending(tick),
            reference_pending(video, tick),
            "tick {tick}"
        );
    }

    fn set_pal_timing(video: &mut VideoInterface, now: u64) {
        assert!(video.write(4, 4, 432, now));
        assert!(video.write(0x0c, 4, 625, now));
        assert!(video.write(0x10, 4, 625, now));
        assert_eq!(video.timing.field_rate(), 50.0);
    }

    #[test]
    fn polls_simultaneous_pal_deadlines_on_the_exact_tick_and_keeps_reads_lazy() {
        let start = 10_000_000;
        let mut video = VideoInterface::default();
        set_pal_timing(&mut video, start);
        // Both interrupts point to the second half of line 1. Exactly one PAL
        // half-line is 1,944 time-base ticks in this mode.
        assert!(video.write(0x30, 4, 0x1001_01b1, start));
        assert!(video.write(0x34, 4, 0x1001_01b1, start));
        compare_poll(&mut video, start);
        compare_poll(&mut video, start + 100);
        assert!(
            matches!(video.interrupt_poll, InterruptPoll::Clear { checked_at, .. } if checked_at == start)
        );
        compare_poll(&mut video, start + 1_943);
        assert!(!video.interrupt_pending(start + 1_943));
        let due = start + 1_944;
        compare_poll(&mut video, due);
        assert!(video.interrupt_pending(due));
        assert_eq!(video.interrupt_words()[..2], [0x1001_01b1; 2]); // A poll never commits flags.
        assert_eq!(video.read(0x30, 4, due), Some(0x9001_01b1));
        assert_eq!(video.read(0x34, 4, due), Some(0x9001_01b1));
        assert!(video.write(0x30, 2, 0x1001, due));
        compare_poll(&mut video, due);
        assert!(video.interrupt_pending(due));
        assert!(video.write(0x34, 2, 1, due));
        compare_poll(&mut video, due);
        assert!(!video.interrupt_pending(due));
        assert_eq!(video.read(0x30, 4, due), Some(0x1001_01b1));
    }

    #[test]
    fn masked_comparator_latches_its_flag_without_asserting_the_irq_line() {
        let start = 10_000_000;
        let mut video = VideoInterface::default();
        set_pal_timing(&mut video, start);
        assert!(video.write(0x30, 4, 0x0001_01b1, start));
        let due = start + 1_944;
        assert_eq!(video.read(0x30, 4, due - 1), Some(0x0001_01b1));
        assert!(!video.interrupt_pending(due));
        assert_eq!(video.read(0x30, 4, due), Some(0x8001_01b1));
        assert_eq!(video.interrupt_words()[0], 0x0001_01b1);

        // Writes commit the latch, even when the target is another register.
        assert!(video.write(0x48, 2, 0x2828, due + 1));
        assert_eq!(video.interrupt_words()[0], 0x8001_01b1);
        assert!(!video.interrupt_pending(due + 1));

        // A guest read-modify-write can enable or acknowledge the latched hit.
        assert!(video.write(0x30, 2, 0x9001, due + 2));
        assert!(video.interrupt_pending(due + 2));
        assert!(video.write(0x30, 2, 0x1001, due + 3));
        assert!(!video.interrupt_pending(due + 3));
        assert_eq!(video.read(0x30, 4, due + 3), Some(0x1001_01b1));
        assert!(video.interrupt_pending(due + 2 * 1_215_000));
    }

    #[test]
    fn matches_original_projection_across_timing_changes_rewrites_and_sparse_polls() {
        let mut video = VideoInterface::default();
        let mut tick = 10;
        let mut sequence = 42_u64;
        for step in 0..2_000 {
            sequence = sequence.wrapping_mul(6364136223846793005).wrapping_add(1);
            tick += (sequence >> 40) % 5_000;
            if step % 17 == 0 {
                let register = 0x30 + 4 * ((sequence >> 32) as u32 & 3);
                let line = (sequence >> 24) as u32 & 0x7ff;
                let horizontal = sequence as u32 & 0x7ff;
                let enable = if sequence >> 63 == 0 { ENABLE } else { 0 };
                assert!(video.write(register, 4, enable | (line << 16) | horizontal, tick));
            }
            match step % 211 {
                30 => set_pal_timing(&mut video, tick),
                60 => assert!(video.write(0x6c, 2, 1, tick)),
                90 => {
                    assert!(video.write(2, 2, 3, tick));
                    assert!(!video.interrupt_pending(tick));
                    assert!(matches!(video.interrupt_poll, InterruptPoll::Disabled));
                }
                120 => tick += 20_000_000,
                150 => assert!(video.write(0x6c, 2, 0, tick)),
                _ => {}
            }
            compare_poll(&mut video, tick);
            compare_poll(&mut video, tick.saturating_sub(7));
            compare_poll(&mut video, tick + 1);
        }
        compare_poll(&mut video, MAX_CACHED_TICK + 1);
    }

    #[test]
    fn beam_progress_interrupt_and_acknowledgment_use_guest_time() {
        let mut video = VideoInterface::default();
        assert!(video.write(0x30, 4, 0x1002_0001, 1));
        assert_eq!(video.read(0x2c, 2, 1), Some(1));
        assert!(!video.interrupt_pending(3000));
        assert_eq!(video.read(0x2c, 2, 5000), Some(2));
        assert_eq!(video.read(0x30, 4, 5000), Some(0x9002_0001));
        assert!(video.interrupt_pending(5000));
        assert!(video.write(0x30, 2, 0x1002, 5050));
        assert!(!video.interrupt_pending(5050));
        assert!(!video.interrupt_pending(5100));
        assert!(video.interrupt_pending(2_030_000));
        assert!(video.write(2, 2, 3, 2_030_001));
        assert_eq!(video.read(2, 2, 2_030_001), Some(1));
        assert_eq!(video.read(0x30, 4, 2_030_001), Some(0));
        assert!(!video.interrupt_pending(2_030_001));
    }
}
