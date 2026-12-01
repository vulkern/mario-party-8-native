// SPDX-License-Identifier: GPL-3.0-or-later
//! Services for the Wii IOS shared-memory request protocol.

use crate::ipc::Ipc;
use crate::memory::WiiRam;

const OPEN: u32 = 1;
const CLOSE: u32 = 2;
const IOCTL: u32 = 6;
const REPLY: u32 = 8;
const INVALID: i32 = -4;
const NO_DEVICE: i32 = -6;
const BAD_DESCRIPTOR: i32 = -106;
const ALREADY_WAITING: i32 = -2;
const FIRST_FD: i32 = 3;
const REQUEST_BYTES: usize = 32;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Device {
    StmImmediate,
    StmEventHook,
}

#[derive(Default)]
pub(crate) struct Ios {
    descriptors: [Option<Device>; 29],
    event_hook: Option<(i32, u32)>,
}

impl Ios {
    pub(crate) fn service(&mut self, ipc: &mut Ipc, ram: &mut WiiRam) {
        let Some(address) = ipc.take_request() else {
            return;
        };
        if address >= 0x1400_0000
            || address & 31 != 0
            || ram.dma_bytes(address, REQUEST_BYTES).is_none()
        {
            return;
        }
        let command = ram.read(address, 4).unwrap();
        let fd = ram.read(address + 8, 4).unwrap() as i32;
        let result = match command {
            OPEN => Some(self.open(ram, ram.read(address + 12, 4).unwrap())),
            CLOSE => Some(self.close(fd)),
            IOCTL => self.ioctl(ipc, ram, fd, address),
            _ => Some(INVALID),
        };
        if let Some(result) = result {
            complete(ipc, ram, address, command, result);
        }
    }

    fn open(&mut self, ram: &WiiRam, path: u32) -> i32 {
        let mut name = [0; 64];
        for (index, byte) in name.iter_mut().enumerate() {
            let Some(value) = path
                .checked_add(index as u32)
                .and_then(|at| ram.read(at, 1))
            else {
                return INVALID;
            };
            if value == 0 {
                let device = match &name[..index] {
                    b"/dev/stm/immediate" => Device::StmImmediate,
                    b"/dev/stm/eventhook" => Device::StmEventHook,
                    _ => return NO_DEVICE,
                };
                let Some(slot) = self.descriptors.iter().position(Option::is_none) else {
                    return BAD_DESCRIPTOR;
                };
                self.descriptors[slot] = Some(device);
                return FIRST_FD + slot as i32;
            }
            *byte = value as u8;
        }
        INVALID
    }

    fn close(&mut self, fd: i32) -> i32 {
        let Some(descriptor) = self.descriptors.get_mut(fd.wrapping_sub(FIRST_FD) as usize) else {
            return BAD_DESCRIPTOR;
        };
        if descriptor.take().is_none() {
            return BAD_DESCRIPTOR;
        }
        if self.event_hook.is_some_and(|(owner, _)| owner == fd) {
            self.event_hook = None;
        }
        0
    }

    fn ioctl(&mut self, ipc: &mut Ipc, ram: &mut WiiRam, fd: i32, address: u32) -> Option<i32> {
        let Some(&Some(device)) = self.descriptors.get(fd.wrapping_sub(FIRST_FD) as usize) else {
            return Some(BAD_DESCRIPTOR);
        };
        let number = ram.read(address + 12, 4).unwrap();
        match (device, number) {
            (Device::StmImmediate, 0x5001 | 0x6002) => Some(0),
            (Device::StmImmediate, 0x3002) => {
                let Some((_, event)) = self.event_hook.take() else {
                    return Some(NO_DEVICE);
                };
                let output = ram.read(event + 24, 4).unwrap();
                if ram.read(event + 28, 4).unwrap() >= 4 {
                    ram.write(output, 4, 0);
                }
                complete(ipc, ram, event, IOCTL, 0);
                Some(0)
            }
            (Device::StmEventHook, 0x1000) => {
                if self.event_hook.is_some() {
                    return Some(ALREADY_WAITING);
                }
                self.event_hook = Some((fd, address));
                None
            }
            _ => Some(INVALID),
        }
    }
}

fn complete(ipc: &mut Ipc, ram: &mut WiiRam, address: u32, command: u32, result: i32) {
    ram.write(address + 4, 4, result as u32);
    ram.write(address + 8, 4, command);
    ram.write(address, 4, REPLY);
    ipc.queue_reply(address);
}
