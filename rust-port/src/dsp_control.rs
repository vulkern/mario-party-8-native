// SPDX-License-Identifier: GPL-3.0-or-later

use std::{ops::Range, sync::Arc};

use crate::{
    dsp_core::{DspCore, DspDmaWritebackReport, DspFault, DspRoms},
    dsp_mailbox::DspMailbox,
    memory::WiiRam,
};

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
    core: Option<DspCore>,
    roms: Option<Arc<DspRoms>>,
    report_dma_writebacks: bool,
    pub(crate) fault: Option<DspFault>,
    configuration: u16,
    flags: u16,
    init_started: Option<u64>,
}

impl Default for DspControl {
    fn default() -> Self {
        Self {
            mailbox: DspMailbox::default(),
            core: None,
            roms: None,
            report_dma_writebacks: false,
            fault: None,
            configuration: HALT | INIT,
            flags: 0,
            init_started: None,
        }
    }
}

impl DspControl {
    pub(crate) fn map_roms(&mut self, roms: DspRoms) {
        let roms = Arc::new(roms);
        if let Some(core) = &mut self.core {
            core.map_roms(Arc::clone(&roms));
        }
        self.roms = Some(roms);
    }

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
        if value & RESET != 0 || start_init {
            self.core = None;
            self.fault = None;
        }
        self.configuration = value & (ASSERT_INTERRUPT | HALT | INIT | ENABLES);
        self.flags &= !value;
    }

    pub(crate) fn halted(&self) -> bool {
        self.configuration & HALT != 0
    }

    pub(crate) fn advance(
        &mut self,
        ram: &mut WiiRam,
        cycles: u8,
        dma_monitor: Option<Range<u32>>,
    ) {
        if self.halted() || cycles == 0 || self.fault.is_some() {
            return;
        }
        if let Some(upload) = self.mailbox.pending_upload() {
            match DspCore::load(upload, ram) {
                Ok(mut core) => {
                    if let Some(roms) = &self.roms {
                        core.map_roms(Arc::clone(roms));
                    }
                    if self.report_dma_writebacks {
                        core.enable_dma_writeback_report();
                    }
                    self.core = Some(core);
                    self.mailbox.start_program();
                }
                Err(error) => {
                    self.fault = Some(error);
                    return;
                }
            }
        }
        let Some(core) = &mut self.core else {
            return;
        };
        if self.report_dma_writebacks {
            core.set_dma_writeback_monitor(dma_monitor);
        }
        for _ in 0..cycles {
            if core.halted {
                break;
            }
            if let Err(error) = core.step(&mut self.mailbox, ram) {
                self.fault = Some(error);
                break;
            }
        }
        let interrupt = std::mem::take(&mut core.interrupt);
        if interrupt {
            self.signal(DspInterrupt::Mailbox);
        }
    }

    pub(crate) fn program_counter(&self) -> Option<u16> {
        self.core.as_ref().map(|core| core.pc)
    }

    pub(crate) fn enable_dma_writeback_report(&mut self) {
        self.report_dma_writebacks = true;
        if let Some(core) = &mut self.core {
            core.enable_dma_writeback_report();
        }
    }

    pub(crate) fn monitors_dma_writebacks(&self) -> bool {
        self.report_dma_writebacks
    }

    pub(crate) fn dma_writeback_report(&self) -> Option<&DspDmaWritebackReport> {
        self.core.as_ref()?.dma_writeback_report()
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
