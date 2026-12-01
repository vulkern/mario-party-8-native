// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::VecDeque;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{TIME_BASE_HZ, memory::WiiRam};

const BASE: u32 = 0x0c00_6800;
const CHANNEL_BYTES: u32 = 0x14;
const TRANSFER_COMPLETE: u32 = 1 << 3;
const IRQ_FLAGS: u32 = (1 << 1) | TRANSFER_COMPLETE | (1 << 11);
const SELECT_BITS: u32 = 7 << 7;
const RTC_SELECT: u32 = 2 << 7;
const START: u32 = 1;
const DMA: u32 = 2;
const SRAM_START: u32 = 0x800000;
const SRAM_END: u32 = 0x800400;
const RTC_FLAGS: u32 = 0x840020;
const LEGACY_UART_DATA: u32 = 0x800400;
const UART_MODE: u32 = 0xc00000;
const UART_DATA: u32 = 0xc00004;
const UART_LOG_CAPACITY: usize = 4096;
const JAPANESE_FONT: u32 = 0x1aff00;
const WESTERN_FONT: u32 = 0x1fcf00;
const FIRMWARE_END: u32 = 0x200000;
const UNIX_TO_WII_EPOCH: u32 = 946_684_800;

#[derive(Clone, Copy, Default)]
struct Channel {
    status: u32,
    dma_address: u32,
    dma_bytes: u32,
    control: u32,
    data: u32,
}

#[derive(Default)]
pub(crate) struct Exi {
    channels: [Channel; 3],
    rtc: Rtc,
    fonts: Fonts,
}

#[derive(Default)]
struct Fonts {
    japanese: Vec<u8>,
    western: Vec<u8>,
}

impl Fonts {
    fn locate(&self, address: u32) -> Option<(&[u8], usize)> {
        let (data, base) = match address {
            JAPANESE_FONT..WESTERN_FONT => (&self.japanese, JAPANESE_FONT),
            WESTERN_FONT..FIRMWARE_END => (&self.western, WESTERN_FONT),
            _ => return None,
        };
        (!data.is_empty()).then_some((data, (address - base) as usize))
    }
}

impl Exi {
    pub(crate) fn take_uart_output(&mut self) -> Vec<u8> {
        self.rtc.uart_output.drain(..).collect()
    }

    pub(crate) fn install_fonts(&mut self, japanese: Vec<u8>, western: Vec<u8>) -> bool {
        if japanese.is_empty()
            || western.is_empty()
            || japanese.len() > (WESTERN_FONT - JAPANESE_FONT) as usize
            || western.len() > (FIRMWARE_END - WESTERN_FONT) as usize
        {
            return false;
        }
        self.fonts = Fonts { japanese, western };
        true
    }

    pub(crate) fn address(physical: u32) -> Option<(usize, u32)> {
        let offset = (physical & !0x0100_0000).checked_sub(BASE)?;
        (offset < 3 * CHANNEL_BYTES && offset & 3 == 0)
            .then_some(((offset / CHANNEL_BYTES) as usize, offset % CHANNEL_BYTES))
    }

    pub(crate) fn read(&self, (index, register): (usize, u32)) -> u32 {
        let channel = &self.channels[index];
        match register {
            0x00 => channel.status,
            0x04 => channel.dma_address,
            0x08 => channel.dma_bytes,
            0x0c => channel.control,
            0x10 => channel.data,
            _ => unreachable!(),
        }
    }

    pub(crate) fn write(
        &mut self,
        (index, register): (usize, u32),
        value: u32,
        now: u64,
        ram: &mut WiiRam,
    ) -> bool {
        let channel = &mut self.channels[index];
        match register {
            0x00 => {
                let flags = channel.status & IRQ_FLAGS & !value;
                if index == 0 && channel.status & SELECT_BITS != value & SELECT_BITS {
                    self.rtc.begin_command();
                }
                channel.status = (value & 0x2fff & !IRQ_FLAGS) | flags;
            }
            0x04 => channel.dma_address = value & 0x1fff_ffe0,
            0x08 => channel.dma_bytes = value & 0x03ff_ffe0,
            0x0c if value & START == 0 => channel.control = value & 0x3f,
            0x0c => {
                let rtc = (index == 0 && channel.status & SELECT_BITS == RTC_SELECT)
                    .then_some(&mut self.rtc);
                return channel
                    .transfer(value, rtc, &self.fonts, now, ram)
                    .is_some();
            }
            0x10 => channel.data = value,
            _ => unreachable!(),
        }
        true
    }

    pub(crate) fn interrupt_pending(&self) -> bool {
        self.channels
            .iter()
            .any(|channel| channel.status & (channel.status << 1) & IRQ_FLAGS != 0)
    }
}

impl Channel {
    fn transfer(
        &mut self,
        control: u32,
        rtc: Option<&mut Rtc>,
        fonts: &Fonts,
        now: u64,
        ram: &mut WiiRam,
    ) -> Option<()> {
        let direction = (control >> 2) & 3;
        if direction == 3 || (direction == 2 && control & DMA != 0) {
            return None;
        }
        // Commit the serial device state only when the whole transfer succeeds.
        let mut device = rtc.as_deref().cloned();
        if control & DMA != 0
            && direction == 0
            && self.dma_bytes != 0
            && let Some(device) = &device
        {
            // Reject unimplemented firmware reads before changing guest RAM.
            device.can_read(fonts)?;
        }
        let mut exchange = |byte| match &mut device {
            Some(device) => device.exchange(byte, now, fonts),
            None => Some(0),
        };
        if control & DMA == 0 {
            let count = (((control >> 4) & 3) + 1) as usize;
            let send = self.data.to_be_bytes();
            let mut receive = [0; 4];
            for (received, sent) in receive[..count].iter_mut().zip(send) {
                *received = exchange(if direction == 0 { 0 } else { sent })?;
            }
            if direction != 1 {
                self.data = u32::from_be_bytes(receive);
            }
        } else if self.dma_bytes != 0 {
            let bytes = ram.dma_bytes(self.dma_address, self.dma_bytes as usize)?;
            if direction == 1 {
                for &byte in bytes.iter() {
                    exchange(byte)?;
                }
            } else {
                for byte in bytes {
                    *byte = exchange(0)?;
                }
            }
        }
        if let (Some(original), Some(updated)) = (rtc, device) {
            *original = updated;
        }
        self.control = control & (0x3f & !START);
        self.status |= TRANSFER_COMPLETE;
        Some(())
    }
}

#[derive(Clone)]
struct Rtc {
    command: u32,
    command_bytes: u8,
    cursor: usize,
    seconds_at_boot: u32,
    adjustment: u32,
    flags: [u8; 4],
    sram: [u8; 0x44],
    uart_mode: u8,
    uart_output: VecDeque<u8>,
}

impl Default for Rtc {
    fn default() -> Self {
        let mut sram = [0; 0x44];
        sram[23] = 0x2c;
        sram[62..64].fill(0xff);
        let unix_seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as u32;
        Self {
            command: 0,
            command_bytes: 0,
            cursor: 0,
            seconds_at_boot: unix_seconds.wrapping_sub(UNIX_TO_WII_EPOCH),
            adjustment: 0,
            flags: [0; 4],
            sram,
            uart_mode: 0,
            uart_output: VecDeque::new(),
        }
    }
}

impl Rtc {
    fn begin_command(&mut self) {
        self.command = 0;
        self.command_bytes = 0;
        self.cursor = 0;
    }

    fn address(&self) -> u32 {
        (self.command >> 6) & 0x01ff_ffff
    }

    fn can_read(&self, fonts: &Fonts) -> Option<()> {
        let address = self.address();
        (self.command_bytes == 4
            && (matches!(
                address,
                SRAM_START..SRAM_END | RTC_FLAGS | UART_MODE | UART_DATA | LEGACY_UART_DATA
            ) || self.command & (1 << 31) == 0 && fonts.locate(address).is_some()))
        .then_some(())
    }

    fn seconds(&self, now: u64) -> u32 {
        self.seconds_at_boot
            .wrapping_add((now / TIME_BASE_HZ) as u32)
    }

    fn update_sram(&mut self, now: u64) {
        let clock = self.seconds(now).wrapping_add(self.adjustment);
        self.sram[..4].copy_from_slice(&clock.to_be_bytes());
        let (sum, complement) =
            self.sram[16..24]
                .chunks_exact(2)
                .fold((0u16, 0u16), |(sum, complement), bytes| {
                    let word = u16::from_be_bytes([bytes[0], bytes[1]]);
                    (sum.wrapping_add(word), complement.wrapping_add(!word))
                });
        self.sram[4..6].copy_from_slice(&sum.to_be_bytes());
        self.sram[6..8].copy_from_slice(&complement.to_be_bytes());
    }

    fn exchange(&mut self, input: u8, now: u64, fonts: &Fonts) -> Option<u8> {
        if self.command_bytes < 4 {
            self.command = (self.command << 8) | u32::from(input);
            self.command_bytes += 1;
            if self.command_bytes == 4 {
                self.update_sram(now);
            }
            return Some(0xff);
        }
        let write = self.command & (1 << 31) != 0;
        let address = self.address();
        let position = self.cursor;
        self.cursor = self.cursor.wrapping_add(1);
        match address {
            SRAM_START..SRAM_END => {
                let slot =
                    ((address - SRAM_START) as usize).wrapping_add(position) % self.sram.len();
                if !write {
                    return Some(self.sram[slot]);
                }
                self.sram[slot] = input;
                if slot == 3 {
                    let clock = u32::from_be_bytes(self.sram[..4].try_into().unwrap());
                    self.adjustment = clock.wrapping_sub(self.seconds(now));
                }
            }
            RTC_FLAGS => {
                let slot = position % 4;
                if !write {
                    return Some(self.flags[slot]);
                }
                self.flags[slot] = input;
            }
            UART_MODE => {
                if !write {
                    return Some(self.uart_mode);
                }
                if position == 0 {
                    self.uart_mode = input;
                }
            }
            UART_DATA | LEGACY_UART_DATA => {
                if write && input != 0 {
                    if self.uart_output.len() == UART_LOG_CAPACITY {
                        self.uart_output.pop_front();
                    }
                    self.uart_output.push_back(input);
                }
            }
            _ if !write => {
                let (font, start) = fonts.locate(address)?;
                return Some(
                    font.get(start.saturating_add(position))
                        .copied()
                        .unwrap_or(0),
                );
            }
            _ => return None,
        }
        Some(0)
    }
}
