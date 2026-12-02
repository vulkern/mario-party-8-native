// SPDX-License-Identifier: GPL-3.0-or-later
//! Services for the Wii IOS shared-memory request protocol.

use crate::disc_interface::DiscInterface;
use crate::ipc::Ipc;
use crate::memory::{WiiRam, contains};
use crate::sysconf;

const OPEN: u32 = 1;
const CLOSE: u32 = 2;
const READ: u32 = 3;
const WRITE: u32 = 4;
const SEEK: u32 = 5;
const IOCTL: u32 = 6;
const IOCTLV: u32 = 7;
const REPLY: u32 = 8;
const INVALID: i32 = -4;
const NO_DEVICE: i32 = -6;
const BAD_DESCRIPTOR: i32 = -106;
const FS_INVALID: i32 = -101;
const FS_ACCESS_DENIED: i32 = -102;
const ES_INVALID: i32 = -1017;
const ALREADY_WAITING: i32 = -2;
const FIRST_FD: i32 = 3;
const REQUEST_BYTES: usize = 32;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Device {
    StmImmediate,
    StmEventHook,
    Es,
    Di,
    Fs,
    Sysconf(usize),
}

#[derive(Default)]
pub(crate) struct Ios {
    descriptors: [Option<Device>; 29],
    event_hook: Option<(i32, u32)>,
    sysconf: Option<Box<[u8]>>,
}

impl Ios {
    pub(crate) fn service(&mut self, ipc: &mut Ipc, ram: &mut WiiRam, disc: &mut DiscInterface) {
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
            OPEN => Some(self.open(
                ram,
                ram.read(address + 12, 4).unwrap(),
                ram.read(address + 16, 4).unwrap(),
            )),
            CLOSE => Some(self.close(fd)),
            READ | WRITE | SEEK | IOCTL | IOCTLV => {
                match self
                    .descriptors
                    .get(fd.wrapping_sub(FIRST_FD) as usize)
                    .copied()
                    .flatten()
                {
                    Some(Device::Es) if command == IOCTLV => Some(es_request(ram, disc, address)),
                    Some(Device::Di) if matches!(command, IOCTL | IOCTLV) => {
                        Some(di_request(ram, disc, command, address))
                    }
                    Some(Device::Sysconf(position)) => {
                        Some(self.sysconf_request(ram, command, address, fd, position))
                    }
                    Some(device @ (Device::StmImmediate | Device::StmEventHook))
                        if command == IOCTL =>
                    {
                        self.stm_ioctl(ipc, ram, fd, device, address)
                    }
                    Some(_) => Some(INVALID),
                    None => Some(BAD_DESCRIPTOR),
                }
            }
            _ => Some(INVALID),
        };
        if let Some(result) = result {
            complete(ipc, ram, address, command, result);
        }
    }

    fn open(&mut self, ram: &WiiRam, path: u32, mode: u32) -> i32 {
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
                    b"/dev/es" => Device::Es,
                    b"/dev/di" => Device::Di,
                    b"/dev/fs" => Device::Fs,
                    b"/shared2/sys/SYSCONF" if mode & 3 == 1 => Device::Sysconf(0),
                    b"/shared2/sys/SYSCONF" => return FS_ACCESS_DENIED,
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

    fn sysconf_request(
        &mut self,
        ram: &mut WiiRam,
        command: u32,
        request: u32,
        fd: i32,
        position: usize,
    ) -> i32 {
        let next = match command {
            READ => {
                let count = ram.read(request + 16, 4).unwrap() as usize;
                let size = count.min(sysconf::SIZE - position);
                if size == 0 {
                    return 0;
                }
                let address = ram.read(request + 12, 4).unwrap();
                if address == 0 || address >= 0x1400_0000 {
                    return FS_INVALID;
                }
                let Some(output) = ram.dma_bytes(address, size) else {
                    return FS_INVALID;
                };
                let image = self.sysconf.get_or_insert_with(sysconf::default_image);
                output.copy_from_slice(&image[position..position + size]);
                position + size
            }
            WRITE => return FS_ACCESS_DENIED,
            SEEK => {
                let from = match ram.read(request + 16, 4).unwrap() {
                    0 => 0,
                    1 => position,
                    2 => sysconf::SIZE,
                    _ => return FS_INVALID,
                };
                let offset = ram.read(request + 12, 4).unwrap() as i32;
                let next = from as i64 + i64::from(offset);
                if !(0..=sysconf::SIZE as i64).contains(&next) {
                    return FS_INVALID;
                }
                next as usize
            }
            IOCTL if ram.read(request + 12, 4) == Some(11) => {
                let Some(output) =
                    Buffer::from_words(ram, request + 24).and_then(|output| output.output(ram, 8))
                else {
                    return FS_INVALID;
                };
                output[..4].copy_from_slice(&(sysconf::SIZE as u32).to_be_bytes());
                output[4..].copy_from_slice(&(position as u32).to_be_bytes());
                return 0;
            }
            _ => return FS_INVALID,
        };
        self.descriptors[(fd - FIRST_FD) as usize] = Some(Device::Sysconf(next));
        if command == SEEK {
            next as i32
        } else {
            (next - position) as i32
        }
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

    fn stm_ioctl(
        &mut self,
        ipc: &mut Ipc,
        ram: &mut WiiRam,
        fd: i32,
        device: Device,
        address: u32,
    ) -> Option<i32> {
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

#[derive(Clone, Copy)]
struct Buffer {
    address: u32,
    size: usize,
}

impl Buffer {
    fn from_words(ram: &WiiRam, at: u32) -> Option<Self> {
        let address = ram.read(at, 4)?;
        let size = ram.read(at + 4, 4)? as usize;
        (address != 0 && address < 0x1400_0000 && contains(address, size))
            .then_some(Self { address, size })
    }

    fn output(self, ram: &mut WiiRam, size: usize) -> Option<&mut [u8]> {
        if size > self.size {
            return None;
        }
        ram.dma_bytes(self.address, size)
    }
}

fn vectors<const N: usize>(ram: &WiiRam, request: u32, inputs: u32) -> Option<[Option<Buffer>; N]> {
    if ram.read(request + 16, 4)? != inputs || ram.read(request + 20, 4)? != N as u32 - inputs {
        return None;
    }
    let list = ram.read(request + 24, 4)?;
    if list == 0 || list >= 0x1400_0000 || !contains(list, N * 8) {
        return None;
    }
    Some(std::array::from_fn(|index| {
        Buffer::from_words(ram, list + index as u32 * 8)
    }))
}

fn es_request(ram: &mut WiiRam, disc: &mut DiscInterface, request: u32) -> i32 {
    match ram.read(request + 12, 4) {
        Some(0x20) => {
            let Some([Some(output)]) = vectors(ram, request, 0) else {
                return ES_INVALID;
            };
            let (Some(id), Some(output)) = (disc.title_id(), output.output(ram, 8)) else {
                return ES_INVALID;
            };
            output.copy_from_slice(&id.to_be_bytes());
        }
        Some(0x1d) => {
            let Some([Some(input), Some(output)]) = vectors(ram, request, 1) else {
                return ES_INVALID;
            };
            if input.size < 8 {
                return ES_INVALID;
            }
            let Some(id) = ram.read_wide(input.address, 8) else {
                return ES_INVALID;
            };
            let Some(output) = output.output(ram, 30) else {
                return ES_INVALID;
            };
            let path = format!("/title/{:08x}/{:08x}/data\0", id >> 32, id as u32);
            output.copy_from_slice(path.as_bytes());
        }
        _ => return INVALID,
    }
    0
}

fn di_request(ram: &mut WiiRam, disc: &mut DiscInterface, command: u32, request: u32) -> i32 {
    const OK: i32 = 1;
    const DRIVE_ERROR: i32 = 2;
    const INVALID_BUFFER: i32 = 32;
    let code = ram.read(request + 12, 4).unwrap();
    if command == IOCTLV {
        if code != 0x8b {
            return INVALID;
        }
        let Some([Some(input), _, _, Some(tmd), Some(result)]) = vectors(ram, request, 3) else {
            return INVALID_BUFFER;
        };
        if input.size < 8 || result.size < 4 || tmd.size == 0 {
            return INVALID_BUFFER;
        }
        let partition_word = ram.read(input.address + 4, 4).unwrap();
        let offset = u64::from(partition_word) << 2;
        if !disc.is_data_partition(offset) {
            return DRIVE_ERROR;
        }
        let output = tmd.output(ram, tmd.size).unwrap();
        let Some(count) = disc.read_tmd(output) else {
            return DRIVE_ERROR;
        };
        output[count..].fill(0);
        ram.write(result.address, 4, 0);
        return OK;
    }
    let output = Buffer::from_words(ram, request + 24);
    let mounted = disc.is_mounted();
    match code {
        0x86 | 0x8a | 0x8c => return OK,
        0xab => return if mounted { OK } else { DRIVE_ERROR },
        0x7a | 0x88 | 0x95 | 0xe0 => {
            let Some(output) = output.and_then(|buffer| buffer.output(ram, 4)) else {
                return INVALID_BUFFER;
            };
            let value: u32 = match code {
                0x7a => u32::from(!mounted),
                0x88 => {
                    if mounted {
                        2
                    } else {
                        1
                    }
                }
                0xe0 if !mounted => 0x0102_3a00,
                _ => 0,
            };
            output.copy_from_slice(&value.to_be_bytes());
            return OK;
        }
        0x12 => {
            let Some(output) = output.and_then(|buffer| buffer.output(ram, 32)) else {
                return INVALID_BUFFER;
            };
            output.copy_from_slice(&crate::disc_interface::inquiry());
            return OK;
        }
        _ => {}
    }
    let (raw, offset, count) = match code {
        0x70 => (false, 0, 32),
        0x71 | 0x8d => {
            let Some(input) =
                Buffer::from_words(ram, request + 16).filter(|input| input.size >= 12)
            else {
                return INVALID_BUFFER;
            };
            let count = ram.read(input.address + 4, 4).unwrap() as usize;
            let offset = u64::from(ram.read(input.address + 8, 4).unwrap()) << 2;
            (code == 0x8d, offset, count)
        }
        _ => return INVALID,
    };
    if !mounted {
        return DRIVE_ERROR;
    }
    if count == 0 {
        return OK;
    }
    let Some(output) = output.and_then(|buffer| buffer.output(ram, count)) else {
        return INVALID_BUFFER;
    };
    if disc.read_data(raw, offset, output) {
        OK
    } else {
        DRIVE_ERROR
    }
}

fn complete(ipc: &mut Ipc, ram: &mut WiiRam, address: u32, command: u32, result: i32) {
    ram.write(address + 4, 4, result as u32);
    ram.write(address + 8, 4, command);
    ram.write(address, 4, REPLY);
    ipc.queue_reply(address);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ios_serves_a_read_only_system_configuration_with_independent_file_positions() {
        let mut ram = WiiRam::default();
        let mut ios = Ios::default();
        let path = 0x1000;
        let name = b"/shared2/sys/SYSCONF\0";
        ram.dma_bytes(path, name.len())
            .unwrap()
            .copy_from_slice(name);
        assert_eq!(ios.open(&ram, path, 2), FS_ACCESS_DENIED);
        let fd = ios.open(&ram, path, 1);
        let other = ios.open(&ram, path, 1);
        assert_ne!(fd, other);
        let request = 0x2000;
        let output = 0x3000;
        assert!(ram.write(request + 12, 4, output));
        assert!(ram.write(request + 16, 4, sysconf::SIZE as u32));
        assert_eq!(
            ios.sysconf_request(&mut ram, READ, request, fd, 0),
            sysconf::SIZE as i32
        );
        assert!(matches!(
            ios.descriptors[(other - FIRST_FD) as usize],
            Some(Device::Sysconf(0))
        ));
        let image = ram.read_bytes(output, sysconf::SIZE).unwrap();
        assert_eq!(&image[..4], b"SCv0");
        assert_eq!(&image[sysconf::SIZE - 4..], b"SCed");
        let count = u16::from_be_bytes([image[4], image[5]]) as usize;
        let entries = (0..=count)
            .map(|index| {
                let address = 6 + 2 * index;
                u16::from_be_bytes([image[address], image[address + 1]]) as usize
            })
            .collect::<Vec<_>>();
        assert!(
            entries
                .windows(2)
                .any(|range| &image[range[0]..range[1]] == b"\x66IPL.SND\x01")
        );

        assert!(ram.write(request + 12, 4, (-4_i32) as u32));
        assert!(ram.write(request + 16, 4, 2));
        assert_eq!(
            ios.sysconf_request(&mut ram, SEEK, request, fd, sysconf::SIZE),
            sysconf::SIZE as i32 - 4
        );
        assert!(ram.write(request + 12, 4, 11));
        assert!(ram.write(request + 24, 4, output));
        assert!(ram.write(request + 28, 4, 8));
        assert_eq!(
            ios.sysconf_request(&mut ram, IOCTL, request, fd, sysconf::SIZE - 4),
            0
        );
        assert_eq!(ram.read(output, 4), Some(sysconf::SIZE as u32));
        assert_eq!(ram.read(output + 4, 4), Some(sysconf::SIZE as u32 - 4));
    }

    #[test]
    fn es_title_directory_validates_vectors_and_nul_terminates() {
        let mut ram = WiiRam::default();
        let mut disc = DiscInterface::default();
        let request = 0x1000;
        let list = 0x1100;
        let output = 0x1300;
        for (address, value) in [
            (request + 12, 0x1d),
            (request + 16, 1),
            (request + 20, 1),
            (request + 24, list),
            (list, 0x1200),
            (list + 4, 8),
            (list + 8, output),
            (list + 12, 29),
        ] {
            assert!(ram.write(address, 4, value));
        }
        assert!(ram.write_wide(0x1200, 8, 0x0001_0000_5445_5354));
        ram.dma_bytes(output, 32).unwrap().fill(0xff);
        assert_eq!(es_request(&mut ram, &mut disc, request), ES_INVALID);
        assert_eq!(ram.read(output, 4), Some(u32::MAX));
        assert!(ram.write(list + 12, 4, 32));
        assert_eq!(es_request(&mut ram, &mut disc, request), 0);
        assert_eq!(
            ram.dma_bytes(output, 30).unwrap(),
            b"/title/00010000/54455354/data\0",
        );
        assert_eq!(ram.read(output + 30, 2), Some(0xffff));
    }

    #[test]
    fn di_inquiry_and_empty_cover_report_drive_state() {
        let mut ram = WiiRam::default();
        let mut disc = DiscInterface::default();
        let request = 0x1000;
        assert!(ram.write(request + 24, 4, 0x1100));
        assert!(ram.write(request + 28, 4, 31));
        assert!(ram.write(request + 12, 4, 0x12));
        assert_eq!(di_request(&mut ram, &mut disc, IOCTL, request), 32);
        assert!(ram.write(request + 28, 4, 32));
        assert_eq!(di_request(&mut ram, &mut disc, IOCTL, request), 1);
        assert_eq!(ram.read(0x1100, 4), Some(2));
        assert!(ram.write(request + 12, 4, 0x88));
        assert_eq!(di_request(&mut ram, &mut disc, IOCTL, request), 1);
        assert_eq!(ram.read(0x1100, 4), Some(1));
        assert!(ram.write(request + 12, 4, 0x70));
        assert_eq!(di_request(&mut ram, &mut disc, IOCTL, request), 2);
    }
}
