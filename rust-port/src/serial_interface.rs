// SPDX-License-Identifier: GPL-3.0-or-later

use std::cell::Cell;

const BASE: u32 = 0x0c00_6400;
const POLL: u32 = 0x30;
const COMMUNICATION: u32 = 0x34;
const STATUS: u32 = 0x38;
const EXI_CLOCK: u32 = 0x3c;
const BUFFER: u32 = 0x80;
const BUFFER_END: u32 = 0x100;
const START: u32 = 1;
const READ_MASK: u32 = 1 << 27;
const READ_READY: u32 = 1 << 28;
const ERROR: u32 = 1 << 29;
const DONE_MASK: u32 = 1 << 30;
const DONE: u32 = 1 << 31;
const READY_BITS: u32 = 0x2020_2020;
const PORT_ERRORS: u32 = 0x0f0f_0f0f;
const ERR_LATCH: u32 = 1 << 30;
const ERR_STATUS: u32 = 1 << 31;
const STANDARD_CONTROLLER: [u8; 3] = [0x09, 0, 0];

#[derive(Default)]
struct Port {
    output: u32,
    input: [u32; 2],
    report: Option<[u8; 8]>,
    origin: [u8; 8],
}

pub(crate) struct SerialInterface {
    ports: [Port; 4],
    poll: u32,
    communication: u32,
    status: Cell<u32>,
    exi_clock: u32,
    buffer: [u8; 128],
}

impl Default for SerialInterface {
    fn default() -> Self {
        Self {
            ports: Default::default(),
            poll: 0,
            communication: 0,
            status: Cell::new(0),
            exi_clock: 0,
            buffer: [0; 128],
        }
    }
}

impl SerialInterface {
    pub(crate) fn offset(physical: u32) -> Option<u32> {
        let offset = (physical & !0x0100_0000).checked_sub(BASE)?;
        (offset & 3 == 0 && (offset <= EXI_CLOCK || (BUFFER..BUFFER_END).contains(&offset)))
            .then_some(offset)
    }

    fn port_ready(index: usize) -> u32 {
        0x2000_0000 >> (index * 8)
    }

    fn communication(&self) -> u32 {
        let ready = self.status.get() & READY_BITS != 0;
        self.communication | if ready { READ_READY } else { 0 }
    }

    pub(crate) fn read(&self, offset: u32) -> u32 {
        match offset {
            0..POLL => {
                let port = (offset / 12) as usize;
                match offset % 12 {
                    0 => self.ports[port].output,
                    half => {
                        self.status.set(self.status.get() & !Self::port_ready(port));
                        self.ports[port].input[(half / 4 - 1) as usize]
                    }
                }
            }
            POLL => self.poll,
            COMMUNICATION => self.communication(),
            STATUS => self.status.get(),
            EXI_CLOCK => self.exi_clock,
            BUFFER..BUFFER_END => {
                let offset = (offset - BUFFER) as usize;
                u32::from_be_bytes(self.buffer[offset..offset + 4].try_into().unwrap())
            }
            _ => unreachable!(),
        }
    }

    pub(crate) fn write(&mut self, offset: u32, value: u32) -> bool {
        match offset {
            0..POLL if offset.is_multiple_of(12) => {
                self.ports[(offset / 12) as usize].output = value & 0xff_ffff
            }
            POLL => self.poll = value & 0x03ff_ffff,
            COMMUNICATION => {
                let done = self.communication & DONE & !value;
                self.communication = (value & 0x4f7f_7fc6) | done;
                if value & START != 0 {
                    self.complete_transfer();
                }
            }
            STATUS => {
                self.status.set(self.status.get() & !(value & PORT_ERRORS));
                if value & (1 << 31) != 0 {
                    for port in 0..4 {
                        self.publish_poll(port);
                    }
                }
            }
            EXI_CLOCK => self.exi_clock = value & 1,
            BUFFER..BUFFER_END => {
                let offset = (offset - BUFFER) as usize;
                self.buffer[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
            }
            _ => return false,
        }
        true
    }

    fn complete_transfer(&mut self) {
        let port = ((self.communication >> 1) & 3) as usize;
        let requested = (self.communication >> 8) as usize & 0x7f;
        let requested = if requested == 0 { 128 } else { requested };
        let mut response = [0; 10];
        let count = match (self.ports[port].report, self.buffer[0]) {
            (Some(_), 0x00 | 0xff) => {
                response[..3].copy_from_slice(&STANDARD_CONTROLLER);
                3
            }
            (Some(report), 0x40) => {
                response[..8].copy_from_slice(&report);
                8
            }
            (Some(report), 0x41 | 0x42) => {
                if self.buffer[0] == 0x42 {
                    self.ports[port].origin = report;
                }
                response[..8].copy_from_slice(&self.ports[port].origin);
                10
            }
            _ => {
                self.status
                    .set(self.status.get() | (0x0800_0000 >> (port * 8)));
                self.ports[port].input[0] |= ERR_LATCH | ERR_STATUS;
                self.communication |= ERROR;
                0
            }
        };
        if count != 0 {
            let count = count.min(requested);
            self.buffer[..count].copy_from_slice(&response[..count]);
            self.ports[port].input[0] &= !ERR_STATUS;
        }
        self.communication |= DONE;
    }

    pub(crate) fn update_report(&mut self, port: usize, report: Option<[u8; 8]>) -> bool {
        let Some(device) = self.ports.get_mut(port) else {
            return false;
        };
        if device.report.is_none()
            && let Some(report) = report
        {
            device.origin = report;
        }
        device.report = report;
        if report.is_none() {
            device.input = [0; 2];
            self.status.set(self.status.get() & !Self::port_ready(port));
        } else {
            self.publish_poll(port);
        }
        true
    }

    fn publish_poll(&mut self, port: usize) {
        if self.poll & (0x80 >> port) == 0 {
            return;
        }
        if let Some(report) = self.ports[port].report {
            self.ports[port].input = [
                u32::from_be_bytes(report[..4].try_into().unwrap()) & 0x3fff_ffff,
                u32::from_be_bytes(report[4..].try_into().unwrap()),
            ];
            self.status.set(self.status.get() | Self::port_ready(port));
        }
    }

    pub(crate) fn interrupt_pending(&self) -> bool {
        let communication = self.communication();
        communication & (DONE | DONE_MASK) == DONE | DONE_MASK
            || communication & (READ_READY | READ_MASK) == READ_READY | READ_MASK
    }
}
