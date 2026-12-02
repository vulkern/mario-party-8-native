// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::VecDeque;

pub(crate) const TO_DSP: u32 = 0x0c00_5000;
pub(crate) const FROM_DSP: u32 = 0x0c00_5004;
const TO_DSP_LOW: u32 = TO_DSP + 2;
const FROM_DSP_LOW: u32 = FROM_DSP + 2;
const FULL: u32 = 0x8000_0000;
const ROM_READY: u32 = 0x8071_feed;
const INIT_READY: u32 = 0x8054_4348;
const MAX_OUTGOING_MAILS: usize = 64;

/// The program in guest RAM selected by the DSP boot ROM protocol.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct DspProgramUpload {
    pub source: u32,
    pub length: u16,
    pub destination: u16,
    pub entry: u16,
}

#[derive(Default)]
enum Program {
    #[default]
    Rom,
    Init,
    AwaitingExecution,
    Running,
}

pub(crate) struct DspMailbox {
    to_dsp: u32,
    from_dsp: u32,
    outgoing: VecDeque<u32>,
    program: Program,
    rom_key: Option<u32>,
    upload: DspProgramUpload,
}

impl Default for DspMailbox {
    fn default() -> Self {
        Self {
            to_dsp: 0,
            from_dsp: 0,
            outgoing: VecDeque::from([ROM_READY]),
            program: Program::default(),
            rom_key: None,
            upload: DspProgramUpload::default(),
        }
    }
}

impl DspMailbox {
    pub(crate) fn start_init(&mut self) {
        self.program = Program::Init;
        self.rom_key = None;
        self.outgoing.clear();
        self.outgoing.push_back(INIT_READY);
    }

    pub(crate) fn pending_upload(&self) -> Option<DspProgramUpload> {
        matches!(self.program, Program::AwaitingExecution).then_some(self.upload)
    }

    pub(crate) fn start_program(&mut self) {
        self.program = Program::Running;
        self.to_dsp &= !FULL;
        self.from_dsp = 0;
    }

    pub(crate) fn dsp_read(&mut self, register: u8) -> u16 {
        let mail = if register < 0xfe {
            &mut self.from_dsp
        } else {
            &mut self.to_dsp
        };
        if register & 1 == 0 {
            return (*mail >> 16) as u16;
        }
        let value = *mail as u16;
        *mail &= !FULL;
        value
    }

    pub(crate) fn dsp_write(&mut self, register: u8, value: u16) {
        let mail = if register < 0xfe {
            &mut self.from_dsp
        } else {
            &mut self.to_dsp
        };
        if register & 1 == 0 {
            *mail = (*mail & 0xffff) | (u32::from(value & 0x7fff) << 16);
        } else {
            *mail = (*mail & 0xffff_0000) | u32::from(value) | FULL;
        }
    }

    pub(crate) fn read(&mut self, address: u32, bytes: u8, halted: bool) -> Option<u32> {
        match (address, bytes) {
            (TO_DSP, 4) => Some(self.to_dsp),
            (TO_DSP, 2) => Some(self.to_dsp >> 16),
            (TO_DSP_LOW, 2) => Some(self.to_dsp & 0xffff),
            (FROM_DSP, 2 | 4) | (FROM_DSP_LOW, 2) => {
                if !halted && let Some(&mail) = self.outgoing.front() {
                    self.from_dsp = mail;
                }
                let mail = self.from_dsp;
                if bytes == 2 && address == FROM_DSP {
                    return Some(mail >> 16);
                }
                if !halted {
                    self.outgoing.pop_front();
                }
                self.from_dsp &= !FULL;
                Some(if bytes == 4 { mail } else { mail & 0xffff })
            }
            _ => None,
        }
    }

    pub(crate) fn write(&mut self, address: u32, bytes: u8, value: u32) -> bool {
        match (address, bytes) {
            (TO_DSP, 2) => {
                self.to_dsp = ((value & 0x7fff) << 16) | (self.to_dsp & 0xffff);
                if !matches!(self.program, Program::Running) {
                    self.to_dsp |= (value & 0x8000) << 16;
                }
                return true;
            }
            (TO_DSP, 4) => self.to_dsp = value,
            (TO_DSP_LOW, 2) => self.to_dsp = (self.to_dsp & 0xffff_0000) | (value & 0xffff),
            (FROM_DSP, 2 | 4) | (FROM_DSP_LOW, 2) => return true,
            _ => return false,
        }
        match self.program {
            Program::Rom => {
                self.handle_rom_mail(self.to_dsp);
                self.to_dsp &= !FULL;
            }
            Program::Init => self.to_dsp &= !FULL,
            Program::AwaitingExecution | Program::Running => self.to_dsp |= FULL,
        }
        true
    }

    fn handle_rom_mail(&mut self, mail: u32) {
        match self.rom_key.take() {
            Some(0x80f3_a001) => self.upload.source = mail,
            Some(0x80f3_a002) => self.upload.length = mail as u16,
            Some(0x80f3_c002) => self.upload.destination = mail as u16,
            Some(0x80f3_d001) => {
                self.upload.entry = mail as u16;
                self.program = Program::AwaitingExecution;
                self.outgoing.clear();
            }
            None if mail >> 16 == 0x80f3 => self.rom_key = Some(mail),
            None if self.outgoing.len() < MAX_OUTGOING_MAILS => {
                self.outgoing.push_back(0xfeee_0000 | (mail & 0xffff));
            }
            _ => {}
        }
    }
}
