// SPDX-License-Identifier: GPL-3.0-or-later

use crate::dsp_mailbox::DspMailbox;

pub(crate) const RESET: u16 = 0x0001;
const ASSERT_INTERRUPT: u16 = 0x0002;
const HALT: u16 = 0x0004;
const ENABLES: u16 = 0x0150;
const INIT_BUSY: u16 = 0x0400;
const INIT: u16 = 0x0800;
const INIT_TICKS: u64 = 130;

pub(crate) const ADDRESS: u32 = 0x0c00_500a;

#[derive(Clone, Copy)]
#[repr(u16)]
pub enum DspInterrupt {
    AudioDma = 0x0008,
    AcceleratorDma = 0x0020,
    Mailbox = 0x0080,
}

pub(crate) struct DspControl {
    pub(crate) mailbox: DspMailbox,
    configuration: u16,
    flags: u16,
    init_started: Option<u64>,
}

impl Default for DspControl {
    fn default() -> Self {
        Self {
            mailbox: DspMailbox::default(),
            configuration: HALT | INIT,
            flags: 0,
            init_started: None,
        }
    }
}

impl DspControl {
    pub(crate) fn read(&self, now: u64) -> u16 {
        let busy = self
            .init_started
            .is_some_and(|start| now.wrapping_sub(start) < INIT_TICKS);
        self.configuration | self.flags | if busy { INIT_BUSY } else { 0 }
    }

    pub(crate) fn write(&mut self, value: u16, now: u64) {
        let start_init = self.configuration & INIT != 0 && value & INIT == 0;
        if value & RESET != 0 {
            self.mailbox = DspMailbox::default();
            self.init_started = None;
        }
        if start_init {
            self.mailbox.start_init();
            self.init_started = Some(now);
        }
        self.configuration = value & (ASSERT_INTERRUPT | HALT | INIT | ENABLES);
        self.flags &= !value;
    }

    pub(crate) fn halted(&self) -> bool {
        self.configuration & HALT != 0
    }

    pub(crate) fn signal(&mut self, source: DspInterrupt) {
        self.flags |= source as u16;
    }

    pub(crate) fn interrupt_pending(&self) -> bool {
        (self.configuration >> 1) & self.flags != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialization_busy_bit_expires_and_reset_self_clears() {
        let mut dsp = DspControl::default();
        assert_eq!(dsp.read(0), HALT | INIT);
        dsp.write(HALT, 45);
        assert_eq!(dsp.read(45 + INIT_TICKS - 1), HALT | INIT_BUSY);
        assert_eq!(dsp.read(45 + INIT_TICKS), HALT);
        dsp.write(RESET | INIT_BUSY, 400);
        assert_eq!(dsp.read(400), 0);
    }
}
