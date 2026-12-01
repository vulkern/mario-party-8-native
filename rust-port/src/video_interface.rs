// SPDX-License-Identifier: GPL-3.0-or-later

use crate::video::{Beam, Timing};

const BASE: u32 = 0x0c00_2000;
const LAST: u32 = 0x70;
const CONTROL: usize = 1;
const BEAM_VERTICAL: usize = 0x2c / 2;
const BEAM_HORIZONTAL: usize = 0x2e / 2;
const INTERRUPTS: usize = 0x30 / 2;
const LAST_INTERRUPT: usize = 0x3e / 2;
const CLOCK: usize = 0x6c / 2;
const DTV_STATUS: usize = 0x6e / 2;
const FLAG: u32 = 0x8000_0000;
const ENABLE: u32 = 0x1000_0000;

pub(crate) struct VideoInterface {
    words: [u16; LAST as usize / 2 + 1],
    timing: Timing,
    beam: Beam,
}

impl Default for VideoInterface {
    fn default() -> Self {
        let mut words = [0; LAST as usize / 2 + 1];
        words[DTV_STATUS] = 1; // Component video is connected.
        Self {
            words,
            timing: Timing::from_registers(0, 0, 0, 0, 0),
            beam: Beam::from_tick(1),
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

    fn project(&self, now: u64) -> (Beam, [u32; 4]) {
        let mut beam = self.beam;
        let mut interrupts = std::array::from_fn(|index| self.word(INTERRUPTS + index * 2));
        let events = beam.advance(self.timing, now.max(1), interrupts);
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
                (self.project(now).1[(index - INTERRUPTS) / 2] >> 16) as u16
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
        let (beam, interrupts) = self.project(now);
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

    pub(crate) fn interrupt_pending(&self, now: u64) -> bool {
        self.project(now)
            .1
            .iter()
            .any(|word| word & (ENABLE | FLAG) == ENABLE | FLAG)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
