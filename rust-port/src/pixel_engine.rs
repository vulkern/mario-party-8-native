// SPDX-License-Identifier: GPL-3.0-or-later

const BASE: u32 = 0x0c00_1000;
const CONTROL: u32 = 0x0a;
const TOKEN_VALUE: u32 = 0x0e;
const TOKEN_ENABLE: u16 = 1;
const FINISH_ENABLE: u16 = 2;
const TOKEN_ACK: u16 = 4;
const FINISH_ACK: u16 = 8;
const PI_TOKEN: u32 = 1 << 9;
const PI_FINISH: u32 = 1 << 10;

#[derive(Default)]
pub(crate) struct PixelEngine {
    settings: [u16; 5],
    enables: u16,
    token: u16,
    token_pending: bool,
    finish_pending: bool,
}

impl PixelEngine {
    pub(crate) fn offset(address: u32) -> Option<u32> {
        (BASE..BASE + 0x1000)
            .contains(&address)
            .then(|| address - BASE)
    }

    pub(crate) fn read(&self, offset: u32, bytes: u8) -> Option<u32> {
        let value = match (offset, bytes) {
            (0 | 2 | 4 | 6 | 8, 2) => self.settings[(offset / 2) as usize],
            (CONTROL, 2) => self.enables,
            (TOKEN_VALUE, 2) => self.token,
            _ => return None,
        };
        Some(u32::from(value))
    }

    pub(crate) fn write(&mut self, offset: u32, bytes: u8, value: u32) -> bool {
        let value = value as u16;
        match (offset, bytes) {
            (0 | 2 | 4 | 6 | 8, 2) => self.settings[(offset / 2) as usize] = value,
            (CONTROL, 2) => {
                self.enables = value & (TOKEN_ENABLE | FINISH_ENABLE);
                self.token_pending &= value & TOKEN_ACK == 0;
                self.finish_pending &= value & FINISH_ACK == 0;
            }
            _ => return false,
        }
        true
    }

    pub(crate) fn set_token(&mut self, token: u16, interrupt: bool) {
        self.token = token;
        self.token_pending |= interrupt;
    }

    pub(crate) fn finish(&mut self) {
        self.finish_pending = true;
    }

    pub(crate) fn interrupt_sources(&self) -> u32 {
        let mut sources = 0;
        if self.token_pending && self.enables & TOKEN_ENABLE != 0 {
            sources |= PI_TOKEN;
        }
        if self.finish_pending && self.enables & FINISH_ENABLE != 0 {
            sources |= PI_FINISH;
        }
        sources
    }
}
