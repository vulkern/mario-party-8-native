// SPDX-License-Identifier: GPL-3.0-or-later

use crate::memory::WiiRam;

const BASE: u32 = 0x0c00_5000;
const INFO: u32 = 0x12;
const MODE: u32 = 0x16;
const REFRESH: u32 = 0x1a;
const DMA_FIRST: u32 = 0x20;
const COUNT: u32 = 0x28;
const COUNT_LOW: u32 = 0x2a;
const DMA_MASK: u32 = 0x03ff_ffe0;
const TO_MAIN: u32 = 0x8000_0000;
const MEM2: u32 = 0x1000_0000;

pub(crate) struct Aram {
    info: u16,
    refresh: u16,
    dma: [u32; 3],
}

impl Default for Aram {
    fn default() -> Self {
        Self {
            info: 0,
            refresh: 156,
            dma: [0; 3],
        }
    }
}

impl Aram {
    pub(crate) fn offset(physical: u32) -> Option<u32> {
        let offset = physical.checked_sub(BASE)?;
        (offset & 1 == 0 && matches!(offset, INFO | MODE | REFRESH | DMA_FIRST..=COUNT_LOW))
            .then_some(offset)
    }

    pub(crate) fn read(&self, offset: u32, bytes: u8) -> Option<u32> {
        if bytes == 2 {
            return match offset {
                INFO => Some(u32::from(self.info)),
                MODE => Some(1),
                REFRESH => Some(u32::from(self.refresh)),
                _ => {
                    let word = self.dma[((offset - DMA_FIRST) / 4) as usize];
                    Some(if offset & 2 == 0 {
                        word >> 16
                    } else {
                        word & 0xffff
                    })
                }
            };
        }
        if bytes == 4 && offset >= DMA_FIRST && offset & 3 == 0 {
            return Some(self.dma[((offset - DMA_FIRST) / 4) as usize]);
        }
        None
    }

    /// Return Some(true) when a DMA completed and the DSP interrupt needs latching.
    pub(crate) fn write(
        &mut self,
        offset: u32,
        bytes: u8,
        value: u32,
        ram: &mut WiiRam,
    ) -> Option<bool> {
        if offset < DMA_FIRST {
            match (offset, bytes) {
                (INFO, 2) => self.info = value as u16 & 0x7f,
                (REFRESH, 2) => self.refresh = value as u16 & 0x7ff,
                _ => return None,
            }
            return Some(false);
        }
        let index = ((offset - DMA_FIRST) / 4) as usize;
        let combined = match (bytes, offset & 2) {
            (4, 0) => value,
            (2, 0) => (self.dma[index] & 0xffff) | (value << 16),
            (2, 2) => (self.dma[index] & 0xffff_0000) | (value & 0xffff),
            _ => return None,
        };
        let mask = if index == 2 {
            DMA_MASK | TO_MAIN
        } else {
            DMA_MASK
        };
        let combined = combined & mask;
        if offset != COUNT_LOW && (offset, bytes) != (COUNT, 4) {
            self.dma[index] = combined;
            return Some(false);
        }
        let length = combined & DMA_MASK;
        if length != 0 {
            let main = self.dma[0] & DMA_MASK;
            let aram = MEM2 | (self.dma[1] & DMA_MASK);
            let (from, to) = if combined & TO_MAIN == 0 {
                (main, aram)
            } else {
                (aram, main)
            };
            ram.copy_dma(from, to, length as usize)?;
        }
        self.dma[0] = self.dma[0].wrapping_add(length) & DMA_MASK;
        self.dma[1] = self.dma[1].wrapping_add(length) & DMA_MASK;
        self.dma[2] = combined & TO_MAIN;
        Some(true)
    }
}
