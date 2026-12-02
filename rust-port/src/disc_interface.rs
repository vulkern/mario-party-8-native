// SPDX-License-Identifier: GPL-3.0-or-later

use std::fs::File;

use crate::{
    Disc, TMD,
    loader::{DiscFirmware, read_tmd_word},
    memory::WiiRam,
};

const BASE: u32 = 0x0c00_6000;
const STATUS_FLAGS: u32 = 0x54;
const STATUS_MASK: u32 = 0x2a;
const ERROR: u32 = 1 << 2;
const TRANSFER_COMPLETE: u32 = 1 << 4;
const COVER_OPEN: u32 = 1;
const COVER_MASK: u32 = 1 << 1;
const COVER_CHANGED: u32 = 1 << 2;
const START: u32 = 1;
const DMA: u32 = 1 << 1;
const WRITE: u32 = 1 << 2;
const NO_MEDIUM: u32 = 0x023a00;
const INVALID_COMMAND: u32 = 0x052000;
const OUT_OF_BOUNDS: u32 = 0x052100;
const INVALID_FIELD: u32 = 0x052400;

#[derive(Default)]
pub(crate) struct DiscInterface {
    status: u32,
    cover: u32,
    command: [u32; 3],
    dma_address: u32,
    dma_length: u32,
    control: u32,
    immediate: u32,
    last_error: u32,
    disc: Option<Disc<File>>,
}

impl DiscInterface {
    pub(crate) fn register(physical: u32) -> Option<u32> {
        let register = (physical & !0x0100_0000).checked_sub(BASE)?;
        (register <= 0x24 && register & 3 == 0).then_some(register)
    }

    pub(crate) fn mount(&mut self, disc: Disc<File>) {
        self.disc = Some(disc);
        self.cover |= COVER_CHANGED;
        self.last_error = 0;
    }

    pub(crate) fn boot_firmware(&mut self) -> std::io::Result<DiscFirmware> {
        let disc = self.disc.as_mut().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "no disc is mounted")
        })?;
        DiscFirmware::read(disc)
    }

    pub(crate) fn title_id(&mut self) -> Option<u64> {
        read_tmd_word(self.disc.as_mut()?, 0x4c).ok()
    }

    pub(crate) fn is_mounted(&self) -> bool {
        self.disc.is_some()
    }

    pub(crate) fn eject(&mut self) {
        if self.disc.take().is_some() {
            self.cover |= COVER_CHANGED;
            self.last_error = 0;
        }
    }

    pub(crate) fn is_data_partition(&self, offset: u64) -> bool {
        let mut entry = [0; 8];
        self.disc.as_ref().is_some_and(|disc| {
            disc.read_raw(0x40020, &mut entry).is_ok()
                && entry[4..] == [0; 4]
                && u64::from(u32::from_be_bytes(entry[..4].try_into().unwrap())) << 2 == offset
        })
    }

    pub(crate) fn read_data(&mut self, raw: bool, offset: u64, output: &mut [u8]) -> bool {
        self.disc.as_mut().is_some_and(|disc| {
            if raw {
                disc.read_raw(offset, output)
            } else {
                disc.read_partition(offset, output)
            }
            .is_ok()
        })
    }

    pub(crate) fn read_tmd(&mut self, output: &mut [u8]) -> Option<usize> {
        let disc = self.disc.as_mut()?;
        let entry = disc.entry(TMD, None)?;
        let count = entry.size.min(output.len() as u64) as usize;
        disc.read_image(entry.image_offset, &mut output[..count])
            .ok()?;
        Some(count)
    }

    pub(crate) fn read(&self, register: u32) -> u32 {
        match register {
            0x00 => self.status,
            0x04 => self.cover | if self.disc.is_none() { COVER_OPEN } else { 0 },
            0x08..=0x10 => self.command[((register - 8) / 4) as usize],
            0x14 => self.dma_address,
            0x18 => self.dma_length,
            0x1c => self.control,
            0x20 => self.immediate,
            0x24 => 1, // The boot ROM descrambler is disabled.
            _ => unreachable!(),
        }
    }

    pub(crate) fn write(&mut self, register: u32, value: u32, ram: &mut WiiRam) -> bool {
        match register {
            0x00 => self.status = (self.status & STATUS_FLAGS & !value) | (value & STATUS_MASK),
            0x04 => self.cover = (self.cover & COVER_CHANGED & !value) | (value & COVER_MASK),
            0x08..=0x10 => self.command[((register - 8) / 4) as usize] = value,
            0x14 => self.dma_address = value & !31,
            0x18 => self.dma_length = value & !31,
            0x1c => {
                self.control = value & 7;
                if value & START != 0 {
                    match self.execute(ram) {
                        Ok(()) => self.status |= TRANSFER_COMPLETE,
                        Err(error) => {
                            self.last_error = error;
                            self.status |= ERROR;
                        }
                    }
                    self.control &= !START;
                }
            }
            0x20 => self.immediate = value,
            0x24 => return false,
            _ => unreachable!(),
        }
        true
    }

    pub(crate) fn interrupt_pending(&self) -> bool {
        self.status & (self.status << 1) & STATUS_FLAGS != 0
            || self.cover & (self.cover << 1) & COVER_CHANGED != 0
    }

    fn execute(&mut self, ram: &mut WiiRam) -> Result<(), u32> {
        let [command, offset, length] = self.command;
        let opcode = command >> 24;
        if opcode == 0xe0 {
            self.immediate = self.last_error | if self.disc.is_none() { 1 << 24 } else { 0 };
            self.last_error = 0;
            return Ok(());
        }
        self.last_error = 0;
        let (offset, requested) = match opcode {
            0x12 => (0, 32),
            0xa8 if command & 0xff == 0x40 => (0, 32),
            0xa8 if command & 0xff == 0 => (u64::from(offset) << 2, length),
            _ => return Err(INVALID_COMMAND),
        };
        if self.control & (DMA | WRITE) != DMA {
            return Err(INVALID_FIELD);
        }
        let count = requested.min(self.dma_length);
        if count == 0 {
            return Ok(());
        }
        let out = ram
            .dma_bytes(self.dma_address, count as usize)
            .ok_or(INVALID_FIELD)?;
        if opcode == 0x12 {
            out.copy_from_slice(&inquiry()[..count as usize]);
        } else {
            self.disc
                .as_ref()
                .ok_or(NO_MEDIUM)?
                .read_raw(offset, out)
                .map_err(|_| OUT_OF_BOUNDS)?;
        }
        self.dma_address = self.dma_address.wrapping_add(count);
        self.dma_length -= count;
        Ok(())
    }
}

pub(crate) fn inquiry() -> [u8; 32] {
    let mut bytes = [0; 32];
    bytes[..12].copy_from_slice(&[0, 0, 0, 2, 0x20, 0x06, 0x05, 0x26, 0x41, 0, 0, 0]);
    bytes
}
