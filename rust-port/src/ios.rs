// SPDX-License-Identifier: GPL-3.0-or-later
//! Services for the Wii IOS shared-memory request protocol.

use std::path::Path;
use std::sync::OnceLock;

use crate::disc_interface::DiscInterface;
use crate::ipc::Ipc;
use crate::memory::{WiiRam, contains};
use crate::nand_save::{NandSave, SaveAttributes, SaveError, SaveMetadata};
use crate::sysconf;
use crate::wii_bluetooth::{
    AclSubmitError, CommandError, MAX_COMMAND_LEN, WiiBluetooth, WiiBluetoothDiagnostics,
};
use crate::wii_bluetooth_acl::MAX_FRAME_LEN;
use crate::wii_remote_reports::RemoteSample;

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
const QUEUE_FULL: i32 = -8;
const BAD_DESCRIPTOR: i32 = -106;
const FS_INVALID: i32 = -101;
const FS_ACCESS_DENIED: i32 = -102;
const FS_ALREADY_EXISTS: i32 = -105;
const FS_NOT_FOUND: i32 = -106;
const FS_NO_SPACE: i32 = -108;
const FS_IN_USE: i32 = -111;
const FS_IO: i32 = -117;
const FS_CREATE_DIRECTORY: u32 = 3;
const FS_READ_DIRECTORY: u32 = 4;
const FS_GET_ATTRIBUTES: u32 = 6;
const FS_DELETE: u32 = 7;
const FS_RENAME: u32 = 8;
const FS_CREATE_FILE: u32 = 9;
const FS_GET_FILE_STATS: u32 = 11;
const FS_GET_USAGE: u32 = 12;
const NAND_PATH_SIZE: usize = 64;
const NAND_NAME_SLOT: usize = 13;
const NAND_CLUSTER_SIZE: usize = 0x4000;
const FS_ATTR_PATH: usize = 6;
const FS_ATTR_MODES: usize = FS_ATTR_PATH + NAND_PATH_SIZE;
const FS_ATTR_BYTES: usize = FS_ATTR_MODES + 4;
const MODE_READ: u32 = 1;
const MODE_WRITE: u32 = 2;
const SYSCONF_PATH: &[u8] = b"/shared2/sys/SYSCONF";
const CONSOLE_SETTINGS_PATH: &[u8] = b"/title/00000001/00000002/data/setting.txt";
const RFL_DATABASE_PATH: &[u8] = b"/shared2/menu/FaceLib/RFL_DB.dat";
const RFL_DATABASE_SIZE: usize = 0xbe6c0;
const ES_INVALID: i32 = -1017;
const ALREADY_WAITING: i32 = -2;
const FIRST_FD: i32 = 3;
const REQUEST_BYTES: usize = 32;
const BLUETOOTH_DEVICE_PATH: &[u8] = b"/dev/usb/oh1/57e/305";
const USB_CONTROL: u32 = 0;
const USB_BULK: u32 = 1;
const USB_INTERRUPT: u32 = 2;
const USB_HCI_COMMAND_OUT: u32 = 0x20;
const USB_HCI_EVENT_IN: u32 = 0x81;
const USB_ACL_DATA_IN: u32 = 0x82;
const USB_ACL_DATA_OUT: u32 = 0x02;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Device {
    StmImmediate,
    StmEventHook,
    Es,
    Di,
    Fs,
    Bluetooth,
    SystemFile(SystemFile, usize),
    Save(SaveFile),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SystemFile {
    Sysconf,
    ConsoleSettings(u8),
    RflDatabase,
}

impl SystemFile {
    fn size(self) -> usize {
        match self {
            Self::Sysconf => sysconf::SIZE,
            Self::ConsoleSettings(_) => sysconf::CONSOLE_SETTINGS_SIZE,
            Self::RflDatabase => RFL_DATABASE_SIZE,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SaveFile {
    name: [u8; NAND_PATH_SIZE],
    name_len: usize,
    mode: u32,
    position: usize,
}

#[derive(Clone, Copy)]
struct BluetoothReceive {
    request: u32,
    output: Buffer,
}

impl BluetoothReceive {
    fn overlaps(self, other: Self) -> bool {
        self.output.overlaps(other.output)
            || self.output.overlaps(Buffer::request(other.request))
            || other.output.overlaps(Buffer::request(self.request))
    }
}

impl SaveFile {
    fn path(&self) -> &[u8] {
        &self.name[..self.name_len]
    }
}

#[derive(Default)]
pub(crate) struct Ios {
    descriptors: [Option<Device>; 29],
    event_hook: Option<(i32, u32)>,
    sysconf: Option<Box<[u8]>>,
    save: Option<NandSave>,
    bluetooth: WiiBluetooth,
    bluetooth_interrupt: Option<BluetoothReceive>,
    bluetooth_acl_in: Option<BluetoothReceive>,
}

impl Ios {
    pub(crate) fn wii_bluetooth_diagnostics(&self) -> WiiBluetoothDiagnostics {
        self.bluetooth.diagnostics()
    }

    pub(crate) fn set_wii_remote_sample(&mut self, slot: usize, sample: RemoteSample) -> bool {
        self.bluetooth.set_remote_sample(slot, sample)
    }

    pub(crate) fn has_active_wii_remotes(&self) -> bool {
        self.bluetooth.has_active_remotes()
    }

    pub(crate) fn poll_wii_remotes(&mut self, now: u64, ipc: &mut Ipc, ram: &mut WiiRam) {
        if self.bluetooth.poll_remotes(now) && self.bluetooth_acl_in.is_some() {
            self.finish_bluetooth_reads(ipc, ram, None);
        }
    }

    pub(crate) fn set_wii_remote_enabled(
        &mut self,
        slot: usize,
        enabled: bool,
        ipc: &mut Ipc,
        ram: &mut WiiRam,
    ) -> bool {
        if !self.bluetooth.set_remote_enabled(slot, enabled) {
            return false;
        }
        self.sysconf = None;
        self.finish_bluetooth_reads(ipc, ram, None);
        true
    }

    pub(crate) fn set_save_directory(
        &mut self,
        root: &Path,
        title_id: u64,
    ) -> Result<(), SaveError> {
        let save = NandSave::open(root, title_id)?;
        self.clear_save_directory();
        self.save = Some(save);
        Ok(())
    }

    pub(crate) fn clear_save_directory(&mut self) {
        self.save = None;
        for descriptor in &mut self.descriptors {
            if matches!(descriptor, Some(Device::Save(_))) {
                *descriptor = None;
            }
        }
    }

    fn save_for_title(&self, title_id: Option<u64>) -> Option<&NandSave> {
        self.save
            .as_ref()
            .filter(|save| Some(save.title_id()) == title_id)
    }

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
        for pending in [&mut self.bluetooth_interrupt, &mut self.bluetooth_acl_in] {
            if pending.is_some_and(|transfer| transfer.request == address) {
                // An outstanding async request owns its request block until reply or
                // close. Reject early reuse instead of replying twice to that block.
                *pending = None;
                complete(ipc, ram, address, command, INVALID);
                return;
            }
        }
        let result = match command {
            OPEN => Some(self.open(
                ram,
                ram.read(address + 12, 4).unwrap(),
                ram.read(address + 16, 4).unwrap(),
                disc,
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
                    Some(Device::Fs) if matches!(command, IOCTL | IOCTLV) => {
                        let title_id = disc.title_id();
                        Some(fs_request(
                            ram,
                            command,
                            address,
                            title_id,
                            self.save_for_title(title_id),
                            &self.descriptors,
                        ))
                    }
                    Some(Device::Bluetooth) if command == IOCTLV => {
                        self.bluetooth_ioctlv(ipc, ram, address)
                    }
                    Some(Device::SystemFile(file, position)) => {
                        Some(self.system_file_request(ram, command, address, fd, file, position))
                    }
                    Some(Device::Save(file)) => {
                        Some(self.save_request(ram, command, address, fd, file, disc.title_id()))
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

    fn open(&mut self, ram: &WiiRam, path: u32, mode: u32, disc: &mut DiscInterface) -> i32 {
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
                    BLUETOOTH_DEVICE_PATH => {
                        if self.descriptors.contains(&Some(Device::Bluetooth)) {
                            return QUEUE_FULL;
                        }
                        Device::Bluetooth
                    }
                    SYSCONF_PATH if mode & 3 == MODE_READ => {
                        Device::SystemFile(SystemFile::Sysconf, 0)
                    }
                    CONSOLE_SETTINGS_PATH if mode == MODE_READ => {
                        let mut region = [0];
                        disc.read_data(true, 3, &mut region);
                        Device::SystemFile(SystemFile::ConsoleSettings(region[0]), 0)
                    }
                    RFL_DATABASE_PATH if mode == MODE_READ => {
                        Device::SystemFile(SystemFile::RflDatabase, 0)
                    }
                    SYSCONF_PATH | CONSOLE_SETTINGS_PATH | RFL_DATABASE_PATH => {
                        return FS_ACCESS_DENIED;
                    }
                    _ => {
                        let path = &name[..index];
                        let Some(save) = self
                            .save
                            .as_ref()
                            .filter(|save| save.owns_path(path))
                            .filter(|save| Some(save.title_id()) == disc.title_id())
                        else {
                            return NO_DEVICE;
                        };
                        if !(MODE_READ..=(MODE_READ | MODE_WRITE)).contains(&mode) {
                            return FS_INVALID;
                        }
                        match save.info(path) {
                            Ok((SaveMetadata::File { .. }, attrs)) => {
                                if mode & !u32::from(attrs.modes[0]) != 0 {
                                    return FS_ACCESS_DENIED;
                                }
                            }
                            Ok((SaveMetadata::Directory, _)) => return FS_INVALID,
                            Err(error) => return save_error(error),
                        }
                        Device::Save(SaveFile {
                            name,
                            name_len: index,
                            mode,
                            position: 0,
                        })
                    }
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

    fn save_request(
        &mut self,
        ram: &mut WiiRam,
        command: u32,
        request: u32,
        fd: i32,
        mut file: SaveFile,
        title_id: Option<u64>,
    ) -> i32 {
        let Some(store) = self.save_for_title(title_id) else {
            return BAD_DESCRIPTOR;
        };
        match save_file_request(store, ram, command, request, &mut file) {
            Ok(result) => {
                self.descriptors[(fd - FIRST_FD) as usize] = Some(Device::Save(file));
                result
            }
            Err(error) => error,
        }
    }

    fn system_file_request(
        &mut self,
        ram: &mut WiiRam,
        command: u32,
        request: u32,
        fd: i32,
        file: SystemFile,
        position: usize,
    ) -> i32 {
        let file_size = file.size();
        let next = match command {
            READ => {
                let count = ram.read(request + 16, 4).unwrap() as usize;
                let size = count.min(file_size - position);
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
                let range = position..position + size;
                match file {
                    SystemFile::Sysconf => {
                        let image = self
                            .sysconf
                            .get_or_insert_with(|| sysconf::image(&self.bluetooth.bt_dinf()));
                        output.copy_from_slice(&image[range]);
                    }
                    SystemFile::ConsoleSettings(region) => {
                        output.copy_from_slice(&sysconf::console_settings(region)[range]);
                    }
                    SystemFile::RflDatabase => {
                        output.copy_from_slice(&empty_rfl_database()[range]);
                    }
                }
                position + size
            }
            WRITE => return FS_ACCESS_DENIED,
            SEEK => {
                let from = match ram.read(request + 16, 4).unwrap() {
                    0 => 0,
                    1 => position,
                    2 => file_size,
                    _ => return FS_INVALID,
                };
                let offset = ram.read(request + 12, 4).unwrap() as i32;
                let next = from as i64 + i64::from(offset);
                if !(0..=file_size as i64).contains(&next) {
                    return FS_INVALID;
                }
                next as usize
            }
            IOCTL if ram.read(request + 12, 4) == Some(FS_GET_FILE_STATS) => {
                return file_stats(ram, request, file_size, position)
                    .map_or_else(|error| error, |()| 0);
            }
            _ => return FS_INVALID,
        };
        self.descriptors[(fd - FIRST_FD) as usize] = Some(Device::SystemFile(file, next));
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
        let Some(device) = descriptor.take() else {
            return BAD_DESCRIPTOR;
        };
        if device == Device::Bluetooth {
            // The guest can reclaim the old requests and destinations after close.
            self.bluetooth_interrupt = None;
            self.bluetooth_acl_in = None;
            self.bluetooth.close_transport();
        }
        if self.event_hook.is_some_and(|(owner, _)| owner == fd) {
            self.event_hook = None;
        }
        0
    }

    fn bluetooth_ioctlv(&mut self, ipc: &mut Ipc, ram: &mut WiiRam, request: u32) -> Option<i32> {
        match ram.read(request + 12, 4) {
            Some(USB_CONTROL) => {
                let Some(packet) = usb_command_packet(ram, request) else {
                    return Some(INVALID);
                };
                let length = packet.len() as i32;
                if let Err(error) = self.bluetooth.submit_command(packet) {
                    return Some(match error {
                        CommandError::EventPending => QUEUE_FULL,
                        CommandError::MissingHeader | CommandError::LengthMismatch { .. } => {
                            INVALID
                        }
                    });
                }
                self.finish_bluetooth_reads(ipc, ram, Some(request));
                Some(length)
            }
            Some(op @ (USB_INTERRUPT | USB_BULK)) => {
                let Some((endpoint, data)) = usb_data_buffer(ram, request) else {
                    return Some(INVALID);
                };
                match (op, endpoint) {
                    (USB_INTERRUPT, USB_HCI_EVENT_IN) => {
                        self.bluetooth_receive(ram, request, data, true)
                    }
                    (USB_BULK, USB_ACL_DATA_IN) => {
                        self.bluetooth_receive(ram, request, data, false)
                    }
                    (USB_BULK, USB_ACL_DATA_OUT) => {
                        if data.size > MAX_FRAME_LEN {
                            return Some(INVALID);
                        }
                        let Some(packet) = ram.read_bytes(data.address, data.size) else {
                            return Some(INVALID);
                        };
                        let result = match self.bluetooth.submit_acl(packet) {
                            Ok(()) => data.size as i32,
                            Err(AclSubmitError::InvalidPacket) => return Some(INVALID),
                            Err(AclSubmitError::EventQueueFull) => return Some(QUEUE_FULL),
                        };
                        self.finish_bluetooth_reads(ipc, ram, Some(request));
                        Some(result)
                    }
                    _ => Some(INVALID),
                }
            }
            _ => Some(INVALID),
        }
    }

    fn finish_bluetooth_reads(
        &mut self,
        ipc: &mut Ipc,
        ram: &mut WiiRam,
        current_request: Option<u32>,
    ) {
        for (pending, wants_event) in [
            (&mut self.bluetooth_interrupt, true),
            (&mut self.bluetooth_acl_in, false),
        ] {
            let Some(armed) = *pending else {
                continue;
            };
            let result = if current_request
                .is_some_and(|request| armed.output.overlaps(Buffer::request(request)))
            {
                Some(INVALID)
            } else {
                deliver_bluetooth_data(&mut self.bluetooth, ram, armed.output, wants_event)
            };
            if let Some(result) = result {
                *pending = None;
                complete(ipc, ram, armed.request, IOCTLV, result);
            }
        }
    }

    fn bluetooth_receive(
        &mut self,
        ram: &mut WiiRam,
        request: u32,
        output: Buffer,
        wants_event: bool,
    ) -> Option<i32> {
        let (pending, other) = if wants_event {
            (&mut self.bluetooth_interrupt, self.bluetooth_acl_in)
        } else {
            (&mut self.bluetooth_acl_in, self.bluetooth_interrupt)
        };
        if pending.is_some() {
            return Some(QUEUE_FULL);
        }
        let transfer = BluetoothReceive { request, output };
        if other.is_some_and(|other| transfer.overlaps(other)) {
            return Some(INVALID);
        }
        if let Some(result) = deliver_bluetooth_data(&mut self.bluetooth, ram, output, wants_event)
        {
            return Some(result);
        }
        // The guest arms bulk IN before resetting HCI. Keep it pending through
        // command completions until ACL data exists or the USB handle is closed.
        *pending = Some(transfer);
        None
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

fn save_error(error: SaveError) -> i32 {
    match error {
        SaveError::InvalidPath | SaveError::IsDirectory | SaveError::NotDirectory => FS_INVALID,
        SaveError::NotFound => FS_NOT_FOUND,
        SaveError::AlreadyExists => FS_ALREADY_EXISTS,
        SaveError::NoSpace => FS_NO_SPACE,
        SaveError::Busy => FS_IN_USE,
        SaveError::UnsafeHostPath | SaveError::Io(std::io::ErrorKind::PermissionDenied) => {
            FS_ACCESS_DENIED
        }
        SaveError::Corrupt | SaveError::Io(_) => FS_IO,
    }
}

fn file_stats(ram: &mut WiiRam, request: u32, len: usize, position: usize) -> Result<(), i32> {
    let output = Buffer::from_words(ram, request + 24)
        .and_then(|output| output.output(ram, 8))
        .ok_or(FS_INVALID)?;
    output[..4].copy_from_slice(&(len as u32).to_be_bytes());
    output[4..].copy_from_slice(&(position as u32).to_be_bytes());
    Ok(())
}

fn save_file_request(
    save: &NandSave,
    ram: &mut WiiRam,
    command: u32,
    request: u32,
    file: &mut SaveFile,
) -> Result<i32, i32> {
    match command {
        READ | WRITE => {
            let required_mode = if command == READ {
                MODE_READ
            } else {
                MODE_WRITE
            };
            if file.mode & required_mode == 0 {
                return Err(FS_ACCESS_DENIED);
            }
            if ram.read(request + 16, 4) == Some(0) {
                return Ok(0);
            }
            let buffer = Buffer::from_words(ram, request + 12).ok_or(FS_INVALID)?;
            let count = if command == READ {
                let output = buffer.output(ram, buffer.size).ok_or(FS_INVALID)?;
                save.read(file.path(), file.position, output)
            } else {
                let input = ram
                    .read_bytes(buffer.address, buffer.size)
                    .ok_or(FS_INVALID)?;
                save.write_at(file.path(), file.position, input)
            }
            .map_err(save_error)?;
            file.position += count;
            Ok(count as i32)
        }
        SEEK | IOCTL => {
            let SaveMetadata::File { len } = save.metadata(file.path()).map_err(save_error)? else {
                return Err(FS_INVALID);
            };
            if command == IOCTL {
                if ram.read(request + 12, 4) != Some(FS_GET_FILE_STATS) {
                    return Err(FS_INVALID);
                }
                file_stats(ram, request, len, file.position)?;
                return Ok(0);
            }
            let from = match ram.read(request + 16, 4) {
                Some(0) => 0,
                Some(1) => file.position,
                Some(2) => len,
                _ => return Err(FS_INVALID),
            };
            let offset = ram.read(request + 12, 4).ok_or(FS_INVALID)? as i32;
            let next = from as i64 + i64::from(offset);
            if !(0..=len as i64).contains(&next) {
                return Err(FS_INVALID);
            }
            file.position = next as usize;
            Ok(next as i32)
        }
        _ => Err(FS_INVALID),
    }
}

#[derive(Clone, Copy)]
struct Buffer {
    address: u32,
    size: usize,
}

impl Buffer {
    fn request(address: u32) -> Self {
        Self {
            address,
            size: REQUEST_BYTES,
        }
    }

    fn overlaps(self, other: Self) -> bool {
        let a = u64::from(self.address);
        let b = u64::from(other.address);
        a < b + other.size as u64 && b < a + self.size as u64
    }

    fn slice(self, start: usize, size: usize) -> Option<Self> {
        (start.checked_add(size)? <= self.size).then_some(Self {
            address: self.address + start as u32,
            size,
        })
    }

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

    fn nand_path(self, ram: &WiiRam) -> Option<&[u8]> {
        if self.size < NAND_PATH_SIZE {
            return None;
        }
        let bytes = ram.read_bytes(self.address, NAND_PATH_SIZE)?;
        let path = &bytes[..bytes.iter().position(|&byte| byte == 0)?];
        let components = path.strip_prefix(b"/")?;
        if !components.is_empty()
            && components.split(|&byte| byte == b'/').any(|name| {
                name.is_empty() || name.len() >= NAND_NAME_SLOT || matches!(name, b"." | b"..")
            })
        {
            return None;
        }
        Some(path)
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

fn usb_command_packet(ram: &WiiRam, request: u32) -> Option<&[u8]> {
    let [
        Some(kind),
        Some(code),
        Some(value),
        Some(index),
        Some(length),
        Some(padding),
        Some(data),
    ] = vectors(ram, request, 6)?
    else {
        return None;
    };
    if [
        kind.size,
        code.size,
        value.size,
        index.size,
        length.size,
        padding.size,
    ] != [1, 1, 2, 2, 2, 1]
        || ram.read(kind.address, 1)? != USB_HCI_COMMAND_OUT
        || data.size > MAX_COMMAND_LEN
    {
        return None;
    }
    // USB setup is little-endian. Wii IOS vector lengths and interrupt lengths
    // use the guest's big-endian native order.
    let expected = (ram.read(length.address, 2)? as u16).swap_bytes() as usize;
    if data.size != expected {
        return None;
    }
    ram.read_bytes(data.address, data.size)
}

fn usb_data_buffer(ram: &WiiRam, request: u32) -> Option<(u32, Buffer)> {
    let [Some(endpoint), Some(length), Some(output)] = vectors(ram, request, 2)? else {
        return None;
    };
    if endpoint.size != 1
        || length.size != 2
        || output.size == 0
        || output.size != ram.read(length.address, 2)? as usize
    {
        return None;
    }
    // The asynchronous transfer must not write into its own request metadata.
    let header = Buffer::request(request);
    let vector_table = Buffer {
        address: ram.read(request + 24, 4)?,
        size: 3 * 8,
    };
    (!output.overlaps(header) && !output.overlaps(vector_table))
        .then_some((ram.read(endpoint.address, 1)?, output))
}

fn deliver_bluetooth_data(
    device: &mut WiiBluetooth,
    ram: &mut WiiRam,
    output: Buffer,
    wants_event: bool,
) -> Option<i32> {
    let Some(output) = output.output(ram, output.size) else {
        return Some(INVALID);
    };
    let result = if wants_event {
        device.read_event(output).map_err(|_| INVALID)
    } else {
        device.read_acl(output).map_err(|_| INVALID)
    };
    result.map_or_else(Some, |length| length.map(|length| length as i32))
}

// None denotes a directory. These entries are virtual, with read-only system data.
const NAND_SYSTEM_ENTRIES: &[(&[u8], Option<usize>)] = &[
    (b"/", None),
    (b"/shared2", None),
    (b"/shared2/sys", None),
    (SYSCONF_PATH, Some(sysconf::SIZE)),
    (b"/shared2/menu", None),
    (b"/shared2/menu/FaceLib", None),
    (RFL_DATABASE_PATH, Some(RFL_DATABASE_SIZE)),
    (b"/title", None),
    (b"/title/00000001", None),
    (b"/title/00000001/00000002", None),
    (b"/title/00000001/00000002/data", None),
    (CONSOLE_SETTINGS_PATH, Some(sysconf::CONSOLE_SETTINGS_SIZE)),
    (b"/tmp", None),
];

fn empty_rfl_database() -> &'static [u8] {
    const PARADE: usize = 0x1d00;
    const SLOTS: usize = PARADE + 16;
    const SLOT_SIZE: usize = 12;
    const SLOT_COUNT: usize = 10_000;
    const CHECKSUM: usize = 0x1f1e0 - 2;
    static IMAGE: OnceLock<Box<[u8]>> = OnceLock::new();

    IMAGE.get_or_init(|| {
        // Same empty Mii Channel layout as system_files.c in the other runtime.
        let mut image = vec![0; RFL_DATABASE_SIZE].into_boxed_slice();
        image[..4].copy_from_slice(b"RNOD");
        image[0x1cec] = 0x80;
        image[PARADE..PARADE + 4].copy_from_slice(b"RNHD");
        image[PARADE + 4..PARADE + 8].fill(0xff);
        for slot in image[SLOTS..SLOTS + SLOT_COUNT * SLOT_SIZE].chunks_exact_mut(SLOT_SIZE) {
            slot[..4].copy_from_slice(&[0x7f, 0xff, 0x7f, 0xff]);
        }
        let mut crc = 0u16;
        for &byte in &image[..CHECKSUM] {
            crc ^= u16::from(byte) << 8;
            for _ in 0..8 {
                crc = (crc << 1) ^ if crc & 0x8000 != 0 { 0x1021 } else { 0 };
            }
        }
        image[CHECKSUM..CHECKSUM + 2].copy_from_slice(&crc.to_be_bytes());
        image
    })
}

fn title_paths(id: u64) -> [String; 4] {
    let group = format!("/title/{:08x}", id >> 32);
    let title = format!("{group}/{:08x}", id as u32);
    let data = format!("{title}/data");
    let content = format!("{title}/content");
    [group, title, data, content]
}

fn nand_entries(title: Option<&[String; 4]>) -> impl Iterator<Item = (&[u8], Option<usize>)> {
    NAND_SYSTEM_ENTRIES
        .iter()
        .copied()
        .chain(title.into_iter().flatten().filter_map(|path| {
            let name = path.as_bytes();
            (!NAND_SYSTEM_ENTRIES.iter().any(|&(entry, _)| entry == name)).then_some((name, None))
        }))
}

fn nand_entry(path: &[u8], title: Option<&[String; 4]>) -> Result<Option<usize>, i32> {
    nand_entries(title)
        .find_map(|(name, size)| (path == name).then_some(size))
        .ok_or(FS_NOT_FOUND)
}

fn nand_descendant<'a>(path: &[u8], entry: &'a [u8]) -> Option<&'a [u8]> {
    let tail = entry.strip_prefix(path)?;
    let rest = if path == b"/" {
        tail
    } else {
        tail.strip_prefix(b"/")?
    };
    (!rest.is_empty()).then_some(rest)
}

fn fs_request(
    ram: &mut WiiRam,
    command: u32,
    request: u32,
    title: Option<u64>,
    save: Option<&NandSave>,
    descriptors: &[Option<Device>],
) -> i32 {
    let title = title.map(title_paths);
    let title = title.as_ref();
    let result = match (command, ram.read(request + 12, 4)) {
        (IOCTL, Some(FS_GET_ATTRIBUTES)) => fs_attributes(ram, request, title, save),
        (IOCTLV, Some(FS_READ_DIRECTORY)) => fs_read_directory(ram, request, title, save),
        (IOCTLV, Some(FS_GET_USAGE)) => fs_usage(ram, request, title, save),
        (IOCTL, Some(op @ (FS_CREATE_DIRECTORY | FS_CREATE_FILE | FS_DELETE | FS_RENAME))) => save
            .ok_or(FS_INVALID)
            .and_then(|save| fs_mutate(ram, request, op, save, descriptors)),
        _ => Err(FS_INVALID),
    };
    result.map_or_else(|error| error, |()| 0)
}

fn fs_attributes(
    ram: &mut WiiRam,
    request: u32,
    title: Option<&[String; 4]>,
    save: Option<&NandSave>,
) -> Result<(), i32> {
    let path = Buffer::from_words(ram, request + 16)
        .and_then(|input| input.nand_path(ram))
        .ok_or(FS_INVALID)?;
    let attrs = if let Some(save) = save.filter(|save| save.owns_path(path)) {
        save.info(path).map_err(save_error)?.1
    } else {
        nand_entry(path, title)?;
        SaveAttributes {
            modes: if path == b"/" { [0, 1, 1] } else { [1; 3] },
            attribute: 0,
        }
    };
    let output = Buffer::from_words(ram, request + 24)
        .and_then(|output| output.output(ram, FS_ATTR_BYTES))
        .ok_or(FS_INVALID)?;
    // IOS writes UID, GID, permission modes and attributes. Leave its unused
    // path field zeroed rather than exposing uninitialised stack bytes.
    output.fill(0);
    output[FS_ATTR_MODES..FS_ATTR_MODES + 3].copy_from_slice(&attrs.modes);
    output[FS_ATTR_MODES + 3] = attrs.attribute;
    Ok(())
}

fn fs_mutate(
    ram: &WiiRam,
    request: u32,
    op: u32,
    save: &NandSave,
    descriptors: &[Option<Device>],
) -> Result<(), i32> {
    let input = Buffer::from_words(ram, request + 16).ok_or(FS_INVALID)?;
    let owned_path = |offset| {
        let path = input
            .slice(offset, NAND_PATH_SIZE)
            .and_then(|buffer| buffer.nand_path(ram))
            .ok_or(FS_INVALID)?;
        if !save.owns_path(path) {
            return Err(FS_ACCESS_DENIED);
        }
        Ok(path)
    };
    let opened_at_or_below = |path| {
        descriptors.iter().any(|descriptor| {
            matches!(descriptor, Some(Device::Save(file))
            if file.path() == path || nand_descendant(path, file.path()).is_some())
        })
    };
    let result = match op {
        FS_CREATE_DIRECTORY | FS_CREATE_FILE => {
            let path = owned_path(FS_ATTR_PATH)?;
            let tail = input.slice(FS_ATTR_MODES, 4).ok_or(FS_INVALID)?;
            let &[owner, group, other, attribute] =
                ram.read_bytes(tail.address, 4).ok_or(FS_INVALID)?
            else {
                return Err(FS_INVALID);
            };
            let attrs = SaveAttributes {
                modes: [owner, group, other],
                attribute,
            };
            if op == FS_CREATE_FILE {
                save.create_file(path, attrs)
            } else {
                save.create_dir(path, attrs)
            }
        }
        FS_DELETE => {
            let path = owned_path(0)?;
            if opened_at_or_below(path) {
                return Err(FS_IN_USE);
            }
            save.remove(path)
        }
        FS_RENAME => {
            let from = owned_path(0)?;
            let to = owned_path(NAND_PATH_SIZE)?;
            if opened_at_or_below(from) || opened_at_or_below(to) {
                return Err(FS_IN_USE);
            }
            save.rename(from, to)
        }
        _ => return Err(FS_INVALID),
    };
    result.map_err(save_error)
}

fn fs_read_directory(
    ram: &mut WiiRam,
    request: u32,
    title: Option<&[String; 4]>,
    save: Option<&NandSave>,
) -> Result<(), i32> {
    let (path, count, names) = match ram.read(request + 16, 4) {
        Some(1) => {
            let [Some(path), Some(count)] = vectors(ram, request, 1).ok_or(FS_INVALID)? else {
                return Err(FS_INVALID);
            };
            (path, count, None)
        }
        Some(2) => {
            let [Some(path), Some(limit), names, Some(count)] =
                vectors(ram, request, 2).ok_or(FS_INVALID)?
            else {
                return Err(FS_INVALID);
            };
            if limit.size != 4 {
                return Err(FS_INVALID);
            }
            let limit = ram.read(limit.address, 4).ok_or(FS_INVALID)? as usize;
            let size = limit.checked_mul(NAND_NAME_SLOT).ok_or(FS_INVALID)?;
            if size == 0 {
                // IOS permits a null array for a caller that requests no names.
                let list = ram.read(request + 24, 4).ok_or(FS_INVALID)?;
                if ram.read(list + 20, 4) != Some(0) {
                    return Err(FS_INVALID);
                }
            } else if names.is_none_or(|buffer| buffer.size != size) {
                return Err(FS_INVALID);
            }
            (path, count, Some((names, limit)))
        }
        _ => return Err(FS_INVALID),
    };
    if path.size != NAND_PATH_SIZE || count.size != 4 {
        return Err(FS_INVALID);
    }
    let path = path.nand_path(ram).ok_or(FS_INVALID)?;
    let mut children = if let Some(save) = save.filter(|save| save.owns_path(path)) {
        save.list(path).map_err(save_error)?
    } else {
        if nand_entry(path, title)?.is_some() {
            return Err(FS_INVALID);
        }
        nand_entries(title)
            .filter_map(|(entry, _)| nand_descendant(path, entry))
            .filter(|name| !name.contains(&b'/'))
            .map(<[u8]>::to_vec)
            .collect()
    };
    children.sort_unstable_by(|left, right| right.cmp(left));
    if let Some((names, limit)) = names {
        children.truncate(limit);
        if !children.is_empty() {
            let names = names.ok_or(FS_INVALID)?;
            let bytes = children.iter().map(|name| name.len() + 1).sum();
            let output = names.output(ram, bytes).ok_or(FS_INVALID)?;
            let mut at = 0;
            for name in &children {
                output[at..at + name.len()].copy_from_slice(name);
                at += name.len();
                output[at] = 0;
                at += 1;
            }
        }
    }
    ram.write(count.address, 4, children.len() as u32);
    Ok(())
}

fn fs_usage(
    ram: &mut WiiRam,
    request: u32,
    title: Option<&[String; 4]>,
    save: Option<&NandSave>,
) -> Result<(), i32> {
    let [Some(path), Some(clusters), Some(inodes)] = vectors(ram, request, 1).ok_or(FS_INVALID)?
    else {
        return Err(FS_INVALID);
    };
    if path.size != NAND_PATH_SIZE || clusters.size != 4 || inodes.size != 4 {
        return Err(FS_INVALID);
    }
    let path = path.nand_path(ram).ok_or(FS_INVALID)?;
    let (used_clusters, used_inodes) = if let Some(save) = save.filter(|save| save.owns_path(path))
    {
        save.usage(path, NAND_CLUSTER_SIZE).map_err(save_error)?
    } else {
        if nand_entry(path, title)?.is_some() {
            return Err(FS_INVALID);
        }
        let (mut clusters, mut inodes) = nand_entries(title)
            .filter(|(entry, _)| entry == &path || nand_descendant(path, entry).is_some())
            .fold((0, 0), |(clusters, inodes), (_, size)| {
                (
                    clusters + size.unwrap_or(0).div_ceil(NAND_CLUSTER_SIZE) as u32,
                    inodes + 1,
                )
            });
        if let Some(save) =
            save.filter(|save| nand_descendant(path, save.root_path().as_bytes()).is_some())
        {
            let (saved_clusters, saved_inodes) = save
                .usage(save.root_path().as_bytes(), NAND_CLUSTER_SIZE)
                .map_err(save_error)?;
            clusters += saved_clusters;
            inodes += saved_inodes - 1; // The virtual title data directory was already counted.
        }
        (clusters, inodes)
    };
    ram.write(clusters.address, 4, used_clusters);
    ram.write(inodes.address, 4, used_inodes);
    Ok(())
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
    use crate::machine::BootMachine;
    use crate::nand_save::tests::TestDirectory;

    fn write_words(ram: &mut WiiRam, address: u32, words: &[u32]) {
        for (index, &word) in words.iter().enumerate() {
            assert!(ram.write(address + index as u32 * 4, 4, word));
        }
    }

    fn write_nand_path(ram: &mut WiiRam, address: u32, path: &[u8]) {
        let buffer = ram.dma_bytes(address, NAND_PATH_SIZE).unwrap();
        buffer.fill(0);
        buffer[..path.len()].copy_from_slice(path);
    }

    fn submit_ipc(machine: &mut BootMachine, request: u32, words: &[u32]) -> i32 {
        send_ipc(machine, request, words);
        read_ipc_reply(machine, request, words[0])
    }

    const IPC_REGISTERS: u32 = 0xcd00_0000;

    fn send_ipc(machine: &mut BootMachine, request: u32, words: &[u32]) {
        write_words(&mut machine.ram, request, words);
        assert!(machine.write(IPC_REGISTERS, 4, request));
        assert!(machine.write(IPC_REGISTERS + 4, 4, 1));
        assert!(machine.write(IPC_REGISTERS + 4, 4, 2));
    }

    fn read_ipc_reply(machine: &mut BootMachine, request: u32, command: u32) -> i32 {
        assert_eq!(machine.read(IPC_REGISTERS + 4, 4).unwrap() & 4, 4);
        assert_eq!(machine.read(IPC_REGISTERS + 8, 4), Some(request));
        assert_eq!(machine.ram.read(request, 4), Some(REPLY));
        assert_eq!(machine.ram.read(request + 8, 4), Some(command));
        assert!(machine.write(IPC_REGISTERS + 4, 4, 4));
        machine.ram.read(request + 4, 4).unwrap() as i32
    }

    fn open_bluetooth(machine: &mut BootMachine) -> u32 {
        let path = 0x1200;
        write_nand_path(&mut machine.ram, path, BLUETOOTH_DEVICE_PATH);
        let fd = submit_ipc(machine, 0x1000, &[OPEN, 0, 0, path, 0, 0, 0, 0]);
        assert!(fd >= FIRST_FD);
        fd as u32
    }

    fn bluetooth_control(ram: &mut WiiRam, fd: u32, packet: &[u8]) -> [u32; 8] {
        let table = 0x1600;
        write_words(
            ram,
            table,
            &[
                0x1680,
                1,
                0x1684,
                1,
                0x1688,
                2,
                0x168c,
                2,
                0x1690,
                2,
                0x1694,
                1,
                0x1700,
                packet.len() as u32,
            ],
        );
        assert!(ram.write(0x1680, 1, USB_HCI_COMMAND_OUT));
        assert!(ram.write(0x1690, 2, u32::from((packet.len() as u16).swap_bytes())));
        ram.dma_bytes(0x1700, packet.len())
            .unwrap()
            .copy_from_slice(packet);
        [IOCTLV, 0, fd, USB_CONTROL, 6, 1, table, 0]
    }

    fn bluetooth_interrupt(ram: &mut WiiRam, fd: u32, output: u32, size: u32) -> [u32; 8] {
        let table = 0x1900;
        write_words(ram, table, &[0x1980, 1, 0x1984, 2, output, size]);
        assert!(ram.write(0x1980, 1, USB_HCI_EVENT_IN));
        assert!(ram.write(0x1984, 2, size));
        [IOCTLV, 0, fd, USB_INTERRUPT, 2, 1, table, 0]
    }

    fn bluetooth_acl_in(ram: &mut WiiRam, fd: u32, output: u32, size: u32) -> [u32; 8] {
        let table = 0x1b00;
        write_words(ram, table, &[0x1b80, 1, 0x1b84, 2, output, size]);
        assert!(ram.write(0x1b80, 1, USB_ACL_DATA_IN));
        assert!(ram.write(0x1b84, 2, size));
        [IOCTLV, 0, fd, USB_BULK, 2, 1, table, 0]
    }

    fn bluetooth_acl_out(ram: &mut WiiRam, fd: u32, packet: &[u8]) -> [u32; 8] {
        let table = 0x1d00;
        write_words(
            ram,
            table,
            &[0x1d80, 1, 0x1d84, 2, 0x1e00, packet.len() as u32],
        );
        assert!(ram.write(0x1d80, 1, USB_ACL_DATA_OUT));
        assert!(ram.write(0x1d84, 2, packet.len() as u32));
        ram.dma_bytes(0x1e00, packet.len())
            .unwrap()
            .copy_from_slice(packet);
        [IOCTLV, 0, fd, USB_BULK, 2, 1, table, 0]
    }

    #[test]
    fn guest_opened_hid_channels_configure_before_status_is_delivered() {
        use crate::wii_bluetooth_acl::{AclPacket, Boundary};

        let mut machine = BootMachine::default();
        assert!(machine.set_wii_remote_enabled(0, true));
        let fd = open_bluetooth(&mut machine);
        let control = 0x1400;
        let irq = 0x1800;
        let acl_in = 0x1840;
        let acl_out = 0x1860;
        let interrupt = bluetooth_interrupt(&mut machine.ram, fd, 0x1a00, 32);
        let bulk = bluetooth_acl_in(&mut machine.ram, fd, 0x1c00, 32);
        let scan = bluetooth_control(&mut machine.ram, fd, &[0x1a, 0x0c, 1, 2]);
        assert_eq!(submit_ipc(&mut machine, control, &scan), 4);
        assert_eq!(submit_ipc(&mut machine, irq, &interrupt), 6);
        assert_eq!(submit_ipc(&mut machine, irq, &interrupt), 12);
        let accept = bluetooth_control(&mut machine.ram, fd, &[9, 4, 7, 1, 0, 0x1f, 0x19, 0, 0, 0]);
        assert_eq!(submit_ipc(&mut machine, control, &accept), 10);
        assert_eq!(submit_ipc(&mut machine, irq, &interrupt), 6);
        assert_eq!(submit_ipc(&mut machine, irq, &interrupt), 13);

        let send = |machine: &mut BootMachine, payload: &[u8], result: i32| {
            let mut frame = [0; MAX_FRAME_LEN];
            let count = AclPacket {
                handle: 0x100,
                boundary: Boundary::Start,
                payload,
            }
            .encode(&mut frame)
            .unwrap();
            let command = bluetooth_acl_out(&mut machine.ram, fd, &frame[..count]);
            assert_eq!(submit_ipc(machine, acl_out, &command), result);
            if result >= 0 {
                assert_eq!(submit_ipc(machine, irq, &interrupt), 7);
                assert_eq!(
                    machine.ram.read_bytes(0x1a00, 7).unwrap(),
                    &[0x13, 5, 1, 0, 1, 1, 0]
                );
            }
        };
        let check_payload = |machine: &BootMachine, payload: &[u8]| {
            assert_eq!(
                AclPacket::decode(machine.ram.read_bytes(0x1c00, 4 + payload.len()).unwrap())
                    .unwrap(),
                AclPacket {
                    handle: 0x100,
                    boundary: Boundary::Start,
                    payload
                },
            );
        };
        let receive = |machine: &mut BootMachine, payload: &[u8]| {
            assert_eq!(
                submit_ipc(machine, acl_in, &bulk),
                (4 + payload.len()) as i32
            );
            check_payload(machine, payload);
        };

        send(
            &mut machine,
            &[8, 0, 1, 0, 2, 0x40, 4, 0, 0x11, 0, 0x20, 0],
            INVALID,
        );
        send(
            &mut machine,
            &[8, 0, 1, 0, 2, 0x40, 4, 0, 1, 0, 0x72, 0],
            16,
        );
        receive(
            &mut machine,
            &[12, 0, 1, 0, 3, 0x40, 8, 0, 0, 0, 0x72, 0, 2, 0, 0, 0],
        );
        send(
            &mut machine,
            &[8, 0, 1, 0, 2, 0x41, 4, 0, 0x13, 0, 0x71, 0],
            16,
        );
        receive(
            &mut machine,
            &[12, 0, 1, 0, 3, 0x41, 8, 0, 0, 0, 0x71, 0, 4, 0, 0, 0],
        );

        send(
            &mut machine,
            &[8, 0, 1, 0, 2, 0x42, 4, 0, 0x11, 0, 0x70, 0],
            16,
        );
        let early = [8, 0, 1, 0, 4, 0x43, 4, 0, 0x40, 0, 0, 0];
        let short = bluetooth_acl_in(&mut machine.ram, fd, 0x1c00, 8);
        assert_eq!(submit_ipc(&mut machine, acl_in, &short), INVALID);
        send(&mut machine, &early, INVALID);
        bluetooth_acl_in(&mut machine.ram, fd, 0x1c00, 32);
        receive(
            &mut machine,
            &[12, 0, 1, 0, 3, 0x42, 8, 0, 0x40, 0, 0x70, 0, 0, 0, 0, 0],
        );
        receive(
            &mut machine,
            &[12, 0, 1, 0, 4, 1, 8, 0, 0x70, 0, 0, 0, 1, 2, 0x4f, 1],
        );
        send(
            &mut machine,
            &[8, 0, 1, 0, 2, 0x44, 4, 0, 0x11, 0, 0x72, 0],
            16,
        );
        receive(
            &mut machine,
            &[12, 0, 1, 0, 3, 0x44, 8, 0, 0, 0, 0x72, 0, 4, 0, 0, 0],
        );

        send(&mut machine, &early, 16);
        receive(
            &mut machine,
            &[10, 0, 1, 0, 5, 0x43, 6, 0, 0x70, 0, 0, 0, 0, 0],
        );
        send(
            &mut machine,
            &[10, 0, 1, 0, 5, 1, 6, 0, 0x40, 0, 0, 0, 0, 0],
            18,
        );
        send_ipc(&mut machine, acl_in, &bulk);
        assert_eq!(machine.read(IPC_REGISTERS + 4, 4).unwrap() & 4, 0);

        let interrupt_open = [8, 0, 1, 0, 2, 0x45, 4, 0, 0x13, 0, 0x71, 0];
        let mut frame = [0; MAX_FRAME_LEN];
        let len = AclPacket {
            handle: 0x100,
            boundary: Boundary::Start,
            payload: &interrupt_open,
        }
        .encode(&mut frame)
        .unwrap();
        let command = bluetooth_acl_out(&mut machine.ram, fd, &frame[..len]);
        send_ipc(&mut machine, acl_out, &command);
        assert_eq!(read_ipc_reply(&mut machine, acl_in, IOCTLV), 20);
        check_payload(
            &machine,
            &[12, 0, 1, 0, 3, 0x45, 8, 0, 0x41, 0, 0x71, 0, 0, 0, 0, 0],
        );
        assert_eq!(read_ipc_reply(&mut machine, acl_out, IOCTLV), 16);
        assert_eq!(submit_ipc(&mut machine, irq, &interrupt), 7);
        receive(
            &mut machine,
            &[12, 0, 1, 0, 4, 2, 8, 0, 0x71, 0, 0, 0, 1, 2, 0x4f, 1],
        );
        send(
            &mut machine,
            &[8, 0, 1, 0, 4, 0x46, 4, 0, 0x41, 0, 0, 0],
            16,
        );
        receive(
            &mut machine,
            &[10, 0, 1, 0, 5, 0x46, 6, 0, 0x71, 0, 0, 0, 0, 0],
        );
        send(
            &mut machine,
            &[10, 0, 1, 0, 5, 2, 6, 0, 0x41, 0, 0, 0, 0, 0],
            18,
        );
        receive(
            &mut machine,
            &[8, 0, 0x71, 0, 0xa1, 0x20, 0, 0, 0, 0, 0, 0xc8],
        );
    }

    #[test]
    fn bluetooth_acl_configures_both_hid_channels_and_delivers_remote_reports() {
        let mut machine = BootMachine::default();
        assert!(machine.set_wii_remote_enabled(0, true));
        let fd = open_bluetooth(&mut machine);
        let control_request = 0x1400;
        let interrupt_request = 0x1800;
        let bulk_in_request = 0x1840;
        let bulk_out_request = 0x1860;
        let interrupt = bluetooth_interrupt(&mut machine.ram, fd, 0x1a00, 32);
        let bulk_in = bluetooth_acl_in(&mut machine.ram, fd, 0x1c00, 32);
        send_ipc(&mut machine, bulk_in_request, &bulk_in);

        let policy_bytes = [0x0d, 0x08, 4, 0, 1, 0x0f, 0];
        let policy = bluetooth_control(&mut machine.ram, fd, &policy_bytes);
        assert_eq!(submit_ipc(&mut machine, control_request, &policy), 7);
        assert_eq!(submit_ipc(&mut machine, interrupt_request, &interrupt), 8);
        assert_eq!(
            machine.ram.read_bytes(0x1a00, 8).unwrap(),
            &[0x0e, 6, 1, 0x0d, 8, 2, 0, 1]
        );
        assert_eq!(machine.ram.read(bulk_in_request, 4), Some(IOCTLV));

        let scan = bluetooth_control(&mut machine.ram, fd, &[0x1a, 0x0c, 1, 2]);
        assert_eq!(submit_ipc(&mut machine, control_request, &scan), 4);
        assert_eq!(submit_ipc(&mut machine, interrupt_request, &interrupt), 6);
        assert_eq!(submit_ipc(&mut machine, interrupt_request, &interrupt), 12);
        let accept = bluetooth_control(&mut machine.ram, fd, &[9, 4, 7, 1, 0, 0x1f, 0x19, 0, 0, 0]);
        assert_eq!(submit_ipc(&mut machine, control_request, &accept), 10);
        assert_eq!(submit_ipc(&mut machine, interrupt_request, &interrupt), 6);
        assert_eq!(submit_ipc(&mut machine, interrupt_request, &interrupt), 13);

        let invalid_policy = bluetooth_control(&mut machine.ram, fd, &[0x0d, 8, 4, 0, 1, 0x10, 0]);
        assert_eq!(
            submit_ipc(&mut machine, control_request, &invalid_policy),
            7
        );
        assert_eq!(submit_ipc(&mut machine, interrupt_request, &interrupt), 8);
        assert_eq!(machine.ram.read(0x1a05, 1), Some(0x12));
        assert_eq!(machine.ram.read(bulk_in_request, 4), Some(IOCTLV));

        let policy = bluetooth_control(&mut machine.ram, fd, &policy_bytes);
        send_ipc(&mut machine, interrupt_request, &interrupt);
        send_ipc(&mut machine, control_request, &policy);
        assert_eq!(read_ipc_reply(&mut machine, interrupt_request, IOCTLV), 8);
        assert_eq!(read_ipc_reply(&mut machine, bulk_in_request, IOCTLV), 16);
        assert_eq!(read_ipc_reply(&mut machine, control_request, IOCTLV), 7);
        assert_eq!(
            machine.ram.read_bytes(0x1c00, 16).unwrap(),
            &[0, 0x21, 12, 0, 8, 0, 1, 0, 2, 1, 4, 0, 0x11, 0, 0x40, 0]
        );

        assert_eq!(submit_ipc(&mut machine, control_request, &policy), 7);
        assert_eq!(submit_ipc(&mut machine, interrupt_request, &interrupt), 8);
        let read_policy = bluetooth_control(&mut machine.ram, fd, &[0x0c, 8, 2, 0, 1]);
        assert_eq!(submit_ipc(&mut machine, control_request, &read_policy), 5);
        assert_eq!(submit_ipc(&mut machine, interrupt_request, &interrupt), 10);
        assert_eq!(
            machine.ram.read_bytes(0x1a00, 10).unwrap(),
            &[0x0e, 8, 1, 0x0c, 8, 0, 0, 1, 0x0f, 0]
        );

        let mut response = [
            0, 0x21, 16, 0, 12, 0, 1, 0, 3, 0x55, 8, 0, 0x50, 0, 0x40, 0, 0, 0, 0, 0,
        ];
        let wrong_id = bluetooth_acl_out(&mut machine.ram, fd, &response);
        send_ipc(&mut machine, interrupt_request, &interrupt);
        assert_eq!(
            submit_ipc(&mut machine, bulk_out_request, &wrong_id),
            INVALID
        );
        assert_eq!(machine.ram.read(interrupt_request, 4), Some(IOCTLV));
        assert_eq!(
            machine.wii_bluetooth_diagnostics().l2cap_signals_rejected,
            1
        );

        let short = bluetooth_acl_in(&mut machine.ram, fd, 0x1c00, 8);
        machine.ram.dma_bytes(0x1c00, 32).unwrap().fill(0xcc);
        send_ipc(&mut machine, bulk_in_request, &short);
        response[9] = 1;
        response[16] = 1;
        response[18] = 1;
        let pending = bluetooth_acl_out(&mut machine.ram, fd, &response);
        send_ipc(&mut machine, bulk_out_request, &pending);
        assert_eq!(read_ipc_reply(&mut machine, interrupt_request, IOCTLV), 7);
        assert_eq!(read_ipc_reply(&mut machine, bulk_out_request, IOCTLV), 20);
        assert_eq!(
            machine.ram.read_bytes(0x1a00, 7).unwrap(),
            &[0x13, 5, 1, 0, 1, 1, 0]
        );
        assert_eq!(machine.ram.read(bulk_in_request, 4), Some(IOCTLV));
        assert_eq!(machine.ram.read_bytes(0x1c00, 32).unwrap(), &[0xcc; 32]);

        response[16] = 0;
        response[18] = 0;
        let accepted = bluetooth_acl_out(&mut machine.ram, fd, &response);
        send_ipc(&mut machine, bulk_out_request, &accepted);
        assert_eq!(
            read_ipc_reply(&mut machine, bulk_in_request, IOCTLV),
            INVALID
        );
        assert_eq!(read_ipc_reply(&mut machine, bulk_out_request, IOCTLV), 20);
        assert_eq!(machine.ram.read_bytes(0x1c00, 32).unwrap(), &[0xcc; 32]);
        assert_eq!(submit_ipc(&mut machine, interrupt_request, &interrupt), 7);
        let bulk_in = bluetooth_acl_in(&mut machine.ram, fd, 0x1c00, 32);
        assert_eq!(submit_ipc(&mut machine, bulk_in_request, &bulk_in), 20);
        assert_eq!(
            machine.ram.read_bytes(0x1c00, 20).unwrap(),
            &[
                0, 0x21, 16, 0, 12, 0, 1, 0, 4, 2, 8, 0, 0x50, 0, 0, 0, 1, 2, 0x4f, 1
            ]
        );
        let signaling = machine.wii_bluetooth_diagnostics();
        assert_eq!(
            (
                signaling.l2cap_signals_delivered,
                signaling.l2cap_signals_received,
                signaling.l2cap_signals_rejected
            ),
            (2, 2, 1)
        );

        let submit_signal = |machine: &mut BootMachine, payload: &[u8], expected: i32| {
            use crate::wii_bluetooth_acl::{AclPacket, Boundary};
            let mut frame = [0; MAX_FRAME_LEN];
            let length = AclPacket {
                handle: 0x100,
                boundary: Boundary::Start,
                payload,
            }
            .encode(&mut frame)
            .unwrap();
            let output = bluetooth_acl_out(&mut machine.ram, fd, &frame[..length]);
            assert_eq!(submit_ipc(machine, bulk_out_request, &output), expected);
            if expected >= 0 {
                assert_eq!(submit_ipc(machine, interrupt_request, &interrupt), 7);
                assert_eq!(
                    machine.ram.read_bytes(0x1a00, 7).unwrap(),
                    &[0x13, 5, 1, 0, 1, 1, 0]
                );
            }
        };
        let assert_signal = |machine: &mut BootMachine, payload: &[u8]| {
            use crate::wii_bluetooth_acl::{AclPacket, Boundary};
            let len = 4 + payload.len();
            assert_eq!(submit_ipc(machine, bulk_in_request, &bulk_in), len as i32);
            let frame = machine.ram.read_bytes(0x1c00, len).unwrap();
            assert_eq!(
                AclPacket::decode(frame).unwrap(),
                AclPacket {
                    handle: 0x100,
                    boundary: Boundary::Start,
                    payload,
                }
            );
        };

        let mut control_response = [10, 0, 1, 0, 5, 2, 6, 0, 0x40, 0, 0, 0, 0, 0];
        control_response[5] = 3;
        submit_signal(&mut machine, &control_response, INVALID);
        control_response[5] = 2;
        submit_signal(&mut machine, &control_response, 18);

        // An unsupported mandatory option produces a real negative response.
        let unknown = [11, 0, 1, 0, 4, 0x21, 7, 0, 0x40, 0, 0, 0, 0x35, 1, 7];
        submit_signal(&mut machine, &unknown, 19);
        assert_signal(
            &mut machine,
            &[13, 0, 1, 0, 5, 0x21, 9, 0, 0x50, 0, 0, 0, 3, 0, 0x35, 1, 7],
        );
        let small_mtu = [12, 0, 1, 0, 4, 0x22, 8, 0, 0x40, 0, 0, 0, 1, 2, 47, 0];
        submit_signal(&mut machine, &small_mtu, 20);
        assert_signal(
            &mut machine,
            &[
                14, 0, 1, 0, 5, 0x22, 10, 0, 0x50, 0, 0, 0, 1, 0, 1, 2, 48, 0,
            ],
        );

        let control_request_from_peer = [12, 0, 1, 0, 4, 0x23, 8, 0, 0x40, 0, 0, 0, 1, 2, 0, 1];
        submit_signal(&mut machine, &control_request_from_peer, 20);
        let short = bluetooth_acl_in(&mut machine.ram, fd, 0x1c00, 8);
        assert_eq!(submit_ipc(&mut machine, bulk_in_request, &short), INVALID);
        let bulk_in = bluetooth_acl_in(&mut machine.ram, fd, 0x1c00, 32);
        assert_signal(
            &mut machine,
            &[10, 0, 1, 0, 5, 0x23, 6, 0, 0x50, 0, 0, 0, 0, 0],
        );
        assert_signal(&mut machine, &[8, 0, 1, 0, 2, 3, 4, 0, 0x13, 0, 0x41, 0]);

        let mut interrupt_response_from_peer =
            [12, 0, 1, 0, 3, 3, 8, 0, 0x50, 0, 0x41, 0, 0, 0, 0, 0];
        submit_signal(&mut machine, &interrupt_response_from_peer, INVALID); // Duplicate peer CID.
        interrupt_response_from_peer[8] = 0x51;
        submit_signal(&mut machine, &interrupt_response_from_peer, 20);
        assert_signal(
            &mut machine,
            &[12, 0, 1, 0, 4, 4, 8, 0, 0x51, 0, 0, 0, 1, 2, 0x4f, 1],
        );

        let peer_interrupt_config = [8, 0, 1, 0, 4, 0x24, 4, 0, 0x41, 0, 0, 0];
        submit_signal(&mut machine, &peer_interrupt_config, 16);
        assert_signal(
            &mut machine,
            &[10, 0, 1, 0, 5, 0x24, 6, 0, 0x51, 0, 0, 0, 0, 0],
        );
        let interrupt_configuration_ok = [10, 0, 1, 0, 5, 4, 6, 0, 0x41, 0, 0, 0, 0, 0];
        submit_signal(&mut machine, &interrupt_configuration_ok, 18);
        let ready = machine.wii_bluetooth_diagnostics();
        assert_eq!(
            (
                ready.accepted_links,
                ready.opened_links,
                ready.connected_links
            ),
            (1, 1, 1)
        );
        assert_eq!((ready.hid_ready_links, ready.hid_ready_transitions), (1, 1));
        assert_eq!(ready.hid_input_reports_delivered, 0);
        let short = bluetooth_acl_in(&mut machine.ram, fd, 0x1c00, 8);
        assert_eq!(submit_ipc(&mut machine, bulk_in_request, &short), INVALID);
        assert_eq!(
            machine
                .wii_bluetooth_diagnostics()
                .hid_input_reports_delivered,
            0
        );
        bluetooth_acl_in(&mut machine.ram, fd, 0x1c00, 32);
        assert_signal(
            &mut machine,
            &[8, 0, 0x51, 0, 0xa1, 0x20, 0, 0, 0, 0, 0, 0xc8],
        );

        let control_status = [3, 0, 0x40, 0, 0x52, 0x15, 0];
        submit_signal(&mut machine, &control_status, 11);
        assert_signal(&mut machine, &[1, 0, 0x50, 0, 0]);
        assert_signal(
            &mut machine,
            &[8, 0, 0x51, 0, 0xa1, 0x20, 0, 0, 0, 0, 0, 0xc8],
        );
        let unsupported_report = [3, 0, 0x40, 0, 0x52, 0x14, 0];
        submit_signal(&mut machine, &unsupported_report, 11);
        assert_signal(&mut machine, &[1, 0, 0x50, 0, 2]);
        let wrong_channel = [3, 0, 0x41, 0, 0x52, 0x15, 0];
        submit_signal(&mut machine, &wrong_channel, INVALID);
        let configure_report = [4, 0, 0x41, 0, 0xa2, 0x12, 4, 0x30];
        submit_signal(&mut machine, &configure_report, 12);
        assert_signal(&mut machine, &[6, 0, 0x51, 0, 0xa1, 0x22, 0, 0, 0x12, 0]);

        send_ipc(&mut machine, bulk_in_request, &bulk_in);
        machine.poll_wii_remotes_at(0);
        assert_eq!(read_ipc_reply(&mut machine, bulk_in_request, IOCTLV), 12);
        assert_eq!(
            machine.ram.read_bytes(0x1c00, 12).unwrap(),
            &[0, 0x21, 8, 0, 4, 0, 0x51, 0, 0xa1, 0x30, 0, 0]
        );

        assert!(!machine.set_wii_remote_sample(1, RemoteSample::default()));
        let mut sample = RemoteSample {
            buttons: 0x0800,
            ..Default::default()
        };
        assert!(machine.set_wii_remote_sample(0, sample));
        send_ipc(&mut machine, bulk_in_request, &bulk_in);
        machine.poll_wii_remotes_at(607_500);
        assert_eq!(read_ipc_reply(&mut machine, bulk_in_request, IOCTLV), 12);
        assert_eq!(
            machine.ram.read_bytes(0x1c00, 12).unwrap(),
            &[0, 0x21, 8, 0, 4, 0, 0x51, 0, 0xa1, 0x30, 8, 0]
        );

        sample.buttons = 0x0400;
        assert!(machine.set_wii_remote_sample(0, sample));
        machine.poll_wii_remotes_at(1_214_999);
        machine.poll_wii_remotes_at(1_215_000);
        sample.buttons = 0x0080;
        assert!(machine.set_wii_remote_sample(0, sample));
        machine.poll_wii_remotes_at(1_822_500);
        assert_signal(&mut machine, &[4, 0, 0x51, 0, 0xa1, 0x30, 0, 0x80]);
        let live = machine.wii_bluetooth_diagnostics();
        assert_eq!(live.hid_input_reports_delivered, 6);
        assert_eq!(live.hid_sample_reports_delivered, 3);
        assert_eq!(live.hid_output_reports_processed, 2);
        assert_eq!(
            live.recent_hci_opcodes(),
            &[0x080d, 0x0c1a, 0x0409, 0x080d, 0x080d, 0x080d, 0x080c]
        );
        send_ipc(&mut machine, bulk_in_request, &bulk_in);
        assert_eq!(machine.read(IPC_REGISTERS + 4, 4).unwrap() & 4, 0);

        machine.ram.dma_bytes(0x1c00, 32).unwrap().fill(0xcc);
        let disconnect = bluetooth_control(&mut machine.ram, fd, &[6, 4, 3, 0, 1, 0x13]);
        send_ipc(&mut machine, interrupt_request, &interrupt);
        send_ipc(&mut machine, control_request, &disconnect);
        assert_eq!(read_ipc_reply(&mut machine, interrupt_request, IOCTLV), 6);
        assert_eq!(
            machine.ram.read_bytes(0x1a00, 6).unwrap(),
            &[0x0f, 4, 0, 1, 6, 4]
        );
        assert_eq!(read_ipc_reply(&mut machine, control_request, IOCTLV), 6);
        assert_eq!(submit_ipc(&mut machine, interrupt_request, &interrupt), 6);
        assert_eq!(
            machine.ram.read_bytes(0x1a00, 6).unwrap(),
            &[5, 4, 0, 0, 1, 0x16]
        );
        machine.poll_wii_remotes_at(2_430_000);
        assert_eq!(machine.ram.read(bulk_in_request, 4), Some(IOCTLV));
        assert_eq!(machine.ram.read_bytes(0x1c00, 32).unwrap(), &[0xcc; 32]);
        let disconnected = machine.wii_bluetooth_diagnostics();
        assert_eq!(
            (disconnected.connected_links, disconnected.hid_ready_links),
            (0, 0)
        );
        assert_eq!(
            disconnected.hid_input_reports_delivered,
            live.hid_input_reports_delivered
        );

        let reset = bluetooth_control(&mut machine.ram, fd, &[3, 0x0c, 0]);
        send_ipc(&mut machine, interrupt_request, &interrupt);
        assert_eq!(machine.read(IPC_REGISTERS + 4, 4).unwrap() & 4, 0);
        send_ipc(&mut machine, control_request, &reset);
        assert_eq!(read_ipc_reply(&mut machine, interrupt_request, IOCTLV), 6);
        assert_eq!(read_ipc_reply(&mut machine, control_request, IOCTLV), 3);
        assert_eq!(
            submit_ipc(&mut machine, bulk_out_request, &accepted),
            INVALID
        );
        machine.poll_wii_remotes_at(1_822_500);
        assert_eq!(machine.ram.read(bulk_in_request, 4), Some(IOCTLV));
        let reset = machine.wii_bluetooth_diagnostics();
        assert_eq!((reset.connected_links, reset.hid_ready_links), (0, 0));
        assert_eq!(
            reset.hid_input_reports_delivered,
            live.hid_input_reports_delivered
        );
        assert_eq!(reset.hci_commands_received, live.hci_commands_received + 2);
        assert_eq!(reset.recent_hci_opcodes().last(), Some(&0x0c03));
    }

    #[test]
    fn virtual_remote_opt_in_updates_sysconf_and_offers_one_valid_hci_connection() {
        let mut machine = BootMachine::default();
        assert!(!machine.set_wii_remote_enabled(4, true));
        machine.enable_ios();
        let ctrl_request = 0x1400;
        let irq_request = 0x1800;
        let event_buffer = 0x1a00;
        let open_path = 0x1200;
        write_nand_path(&mut machine.ram, open_path, SYSCONF_PATH);
        let settings_fd =
            submit_ipc(&mut machine, 0x1000, &[OPEN, 0, 0, open_path, 1, 0, 0, 0]) as u32;
        assert_eq!(settings_fd, FIRST_FD as u32);
        let settings_buffer = 0x3000;
        let settings_read = [
            READ,
            0,
            settings_fd,
            settings_buffer,
            sysconf::SIZE as u32,
            0,
            0,
            0,
        ];
        assert_eq!(
            submit_ipc(&mut machine, 0x1000, &settings_read),
            sysconf::SIZE as i32
        );
        let first_offset = machine.ram.read(settings_buffer + 6, 2).unwrap();
        let first_entry = settings_buffer + first_offset;
        assert_eq!(
            machine.ram.read_bytes(first_entry + 1, 7),
            Some(b"BT.DINF".as_slice())
        );
        assert_eq!(machine.ram.read(first_entry + 8, 2), Some(0x460));
        let dinf = first_entry + 10;
        assert_eq!(machine.ram.read(dinf, 1), Some(0));

        let bt = open_bluetooth(&mut machine);
        let interrupt = bluetooth_interrupt(&mut machine.ram, bt, event_buffer, 32);
        let scan = bluetooth_control(&mut machine.ram, bt, &[0x1a, 0x0c, 1, 2]);
        assert_eq!(submit_ipc(&mut machine, ctrl_request, &scan), 4);
        assert_eq!(submit_ipc(&mut machine, irq_request, &interrupt), 6);
        send_ipc(&mut machine, irq_request, &interrupt);
        assert_eq!(machine.read(IPC_REGISTERS + 4, 4).unwrap() & 4, 0);

        assert!(machine.set_wii_remote_enabled(2, true));
        assert_eq!(read_ipc_reply(&mut machine, irq_request, IOCTLV), 12);
        let address = [1, 0, 0x1f, 0x19, 0, 2];
        assert_eq!(
            machine.ram.read_bytes(event_buffer, 12).unwrap(),
            &[4, 10, 1, 0, 0x1f, 0x19, 0, 2, 4, 0x25, 0, 1]
        );
        let seek = [SEEK, 0, settings_fd, 0, 0, 0, 0, 0];
        assert_eq!(submit_ipc(&mut machine, 0x1000, &seek), 0);
        assert_eq!(
            submit_ipc(&mut machine, 0x1000, &settings_read),
            sysconf::SIZE as i32
        );
        assert_eq!(machine.ram.read(dinf, 1), Some(1));
        let mut stored_address = address;
        stored_address.reverse();
        assert_eq!(
            machine.ram.read_bytes(dinf + 1, 6).unwrap(),
            &stored_address
        );
        assert_eq!(
            machine.ram.read_bytes(dinf + 7, 19).unwrap(),
            b"Nintendo RVL-CNT-01"
        );
        assert_eq!(
            machine.ram.read_bytes(dinf + 841, 6).unwrap(),
            &stored_address
        );

        for (packet, status) in [
            (&[0x09, 4, 6, 1, 0, 0x1f, 0x19, 0, 2][..], 0x12),
            (&[0x09, 4, 7, 1, 0, 0x1f, 0x19, 0, 3, 0][..], 0x02),
        ] {
            let command = bluetooth_control(&mut machine.ram, bt, packet);
            assert_eq!(
                submit_ipc(&mut machine, ctrl_request, &command),
                packet.len() as i32
            );
            assert_eq!(submit_ipc(&mut machine, irq_request, &interrupt), 6);
            assert_eq!(
                machine.ram.read_bytes(event_buffer, 6).unwrap(),
                &[0x0f, 4, status, 1, 9, 4]
            );
        }

        let accept = bluetooth_control(
            &mut machine.ram,
            bt,
            &[0x09, 4, 7, 1, 0, 0x1f, 0x19, 0, 2, 0],
        );
        assert_eq!(submit_ipc(&mut machine, ctrl_request, &accept), 10);
        let queued = machine.wii_bluetooth_diagnostics();
        assert_eq!((queued.accepted_links, queued.opened_links), (1, 0));
        assert_eq!(submit_ipc(&mut machine, irq_request, &interrupt), 6);
        assert_eq!(
            machine.ram.read_bytes(event_buffer, 6).unwrap(),
            &[0x0f, 4, 0, 1, 9, 4]
        );
        assert_eq!(submit_ipc(&mut machine, irq_request, &interrupt), 13);
        assert_eq!(
            machine.ram.read_bytes(event_buffer, 13).unwrap(),
            &[3, 11, 0, 2, 1, 1, 0, 0x1f, 0x19, 0, 2, 1, 0]
        );

        let name = bluetooth_control(
            &mut machine.ram,
            bt,
            &[0x19, 4, 10, 1, 0, 0x1f, 0x19, 0, 2, 1, 0, 0, 0],
        );
        assert_eq!(submit_ipc(&mut machine, ctrl_request, &name), 13);
        assert_eq!(submit_ipc(&mut machine, irq_request, &interrupt), 6);
        assert_eq!(
            machine.ram.read_bytes(event_buffer, 6).unwrap(),
            &[0x0f, 4, 0, 1, 0x19, 4]
        );

        // The next command may be accepted while the name event is pending.
        let clock = bluetooth_control(&mut machine.ram, bt, &[0x1f, 4, 2, 2, 1]);
        assert_eq!(submit_ipc(&mut machine, ctrl_request, &clock), 5);
        machine.ram.dma_bytes(event_buffer, 257).unwrap().fill(0xcc);
        assert_eq!(submit_ipc(&mut machine, irq_request, &interrupt), INVALID);
        assert_eq!(
            machine.ram.read_bytes(event_buffer, 257),
            Some(&[0xcc; 257][..])
        );

        let long_interrupt = bluetooth_interrupt(&mut machine.ram, bt, event_buffer, 257);
        assert_eq!(submit_ipc(&mut machine, irq_request, &long_interrupt), 257);
        let name_event = machine.ram.read_bytes(event_buffer, 257).unwrap();
        assert_eq!(&name_event[..9], &[7, 255, 0, 1, 0, 0x1f, 0x19, 0, 2]);
        assert_eq!(&name_event[9..28], b"Nintendo RVL-CNT-01");
        assert_eq!(&name_event[28..], &[0; 229]);

        let interrupt = bluetooth_interrupt(&mut machine.ram, bt, event_buffer, 32);
        assert_eq!(submit_ipc(&mut machine, irq_request, &interrupt), 6);
        assert_eq!(
            machine.ram.read_bytes(event_buffer, 6).unwrap(),
            &[0x0f, 4, 0, 1, 0x1f, 4]
        );
        assert_eq!(submit_ipc(&mut machine, irq_request, &interrupt), 7);
        assert_eq!(
            machine.ram.read_bytes(event_buffer, 7).unwrap(),
            &[0x1c, 5, 0, 2, 1, 0, 0]
        );

        for (opcode, event) in [
            (0x1d, &[0x0c, 8, 0, 2, 1, 2, 0x0f, 0, 0x29, 2][..]),
            (0x1b, &[0x0b, 11, 0, 2, 1, 0xbc, 2, 4, 0x38, 8, 0, 0, 0]),
        ] {
            let command = bluetooth_control(&mut machine.ram, bt, &[opcode, 4, 2, 2, 1]);
            assert_eq!(submit_ipc(&mut machine, ctrl_request, &command), 5);
            assert_eq!(submit_ipc(&mut machine, irq_request, &interrupt), 6);
            assert_eq!(
                machine.ram.read_bytes(event_buffer, 6).unwrap(),
                &[0x0f, 4, 0, 1, opcode, 4]
            );
            assert_eq!(
                submit_ipc(&mut machine, irq_request, &interrupt),
                event.len() as i32
            );
            assert_eq!(
                machine.ram.read_bytes(event_buffer, event.len()),
                Some(event)
            );
        }

        let packet_type = bluetooth_control(&mut machine.ram, bt, &[0x0f, 4, 4, 2, 1, 0x18, 0xcc]);
        assert_eq!(submit_ipc(&mut machine, ctrl_request, &packet_type), 7);
        assert_eq!(submit_ipc(&mut machine, irq_request, &interrupt), 6);
        assert_eq!(
            machine.ram.read_bytes(event_buffer, 6).unwrap(),
            &[0x0f, 4, 0, 1, 0x0f, 4]
        );
        assert_eq!(submit_ipc(&mut machine, irq_request, &interrupt), 7);
        assert_eq!(
            machine.ram.read_bytes(event_buffer, 7).unwrap(),
            &[0x1d, 5, 0, 2, 1, 0x18, 0xcc]
        );

        let policy = bluetooth_control(&mut machine.ram, bt, &[0x0d, 8, 4, 2, 1, 5, 0]);
        let bulk_request = 0x1840;
        let bulk_in = bluetooth_acl_in(&mut machine.ram, bt, 0x1c00, 32);
        send_ipc(&mut machine, bulk_request, &bulk_in);
        send_ipc(&mut machine, ctrl_request, &policy);
        assert_eq!(read_ipc_reply(&mut machine, bulk_request, IOCTLV), 16);
        assert_eq!(
            machine.ram.read_bytes(0x1c00, 16).unwrap(),
            &[2, 0x21, 12, 0, 8, 0, 1, 0, 2, 1, 4, 0, 0x11, 0, 0x40, 0]
        );
        assert_eq!(read_ipc_reply(&mut machine, ctrl_request, IOCTLV), 7);
        assert_eq!(submit_ipc(&mut machine, irq_request, &interrupt), 8);
        assert_eq!(
            machine.ram.read_bytes(event_buffer, 8).unwrap(),
            &[0x0e, 6, 1, 0x0d, 8, 0, 2, 1]
        );
        assert_eq!(
            machine.wii_bluetooth_diagnostics().l2cap_signals_delivered,
            1
        );
        assert_eq!(
            machine.wii_bluetooth_diagnostics().l2cap_signals_received,
            0
        );

        let timeout = bluetooth_control(&mut machine.ram, bt, &[0x37, 0x0c, 4, 2, 1, 0x80, 0x0c]);
        assert_eq!(submit_ipc(&mut machine, ctrl_request, &timeout), 7);
        assert_eq!(submit_ipc(&mut machine, irq_request, &interrupt), 8);
        assert_eq!(
            machine.ram.read_bytes(event_buffer, 8).unwrap(),
            &[0x0e, 6, 1, 0x37, 0x0c, 0, 2, 1]
        );

        send_ipc(&mut machine, irq_request, &interrupt);
        assert!(machine.set_wii_remote_enabled(2, false));
        assert_eq!(read_ipc_reply(&mut machine, irq_request, IOCTLV), 6);
        assert_eq!(
            machine.ram.read_bytes(event_buffer, 6).unwrap(),
            &[5, 4, 0, 2, 1, 0x13]
        );
        assert_eq!(submit_ipc(&mut machine, 0x1000, &seek), 0);
        assert_eq!(
            submit_ipc(&mut machine, 0x1000, &settings_read),
            sysconf::SIZE as i32
        );
        assert_eq!(machine.ram.read(dinf, 1), Some(0));
    }

    #[test]
    fn bluetooth_pal_startup_configures_controller_before_enabling_page_scan() {
        let mut machine = BootMachine::default();
        assert!(machine.set_wii_remote_enabled(0, true));
        let fd = open_bluetooth(&mut machine);
        let control_request = 0x1400;
        let interrupt_request = 0x1800;
        let interrupt = bluetooth_interrupt(&mut machine.ram, fd, 0x1a00, 260);
        let mut local_name = [0; 251];
        local_name[..6].copy_from_slice(&[0x13, 0x0c, 248, b'W', b'i', b'i']);
        let commands: [&[u8]; 12] = [
            &[3, 0x0c, 0],
            &[5, 0x10, 0],
            &[0x24, 0x0c, 3, 4, 0, 0],
            &local_name,
            &[0x0a, 0x0c, 1, 1],
            &[0x33, 0x0c, 7, 0x53, 1, 0, 10, 0, 0, 0],
            &[1, 0x10, 0],
            &[9, 0x10, 0],
            &[3, 0x10, 0],
            &[0x45, 0x0c, 1, 1],
            &[0x47, 0x0c, 1, 0],
            &[0x43, 0x0c, 1, 1],
        ];
        for command in commands {
            let control = bluetooth_control(&mut machine.ram, fd, command);
            assert_eq!(
                submit_ipc(&mut machine, control_request, &control),
                command.len() as i32
            );
            let data_len = match command[..2] {
                [5, 0x10] => 7,
                [1 | 3, 0x10] => 8,
                [9, 0x10] => 6,
                _ => 0,
            };
            assert_eq!(
                submit_ipc(&mut machine, interrupt_request, &interrupt),
                6 + data_len
            );
            assert_eq!(
                machine.ram.read_bytes(0x1a00, 6).unwrap(),
                &[0x0e, 4 + data_len as u8, 1, command[0], command[1], 0]
            );
        }
        let read_name = bluetooth_control(&mut machine.ram, fd, &[0x14, 0x0c, 0]);
        assert_eq!(submit_ipc(&mut machine, control_request, &read_name), 3);
        assert_eq!(submit_ipc(&mut machine, interrupt_request, &interrupt), 254);
        assert_eq!(
            machine.ram.read_bytes(0x1a00, 6),
            Some(&[0x0e, 252, 1, 0x14, 0x0c, 0][..])
        );
        assert_eq!(machine.ram.read_bytes(0x1a06, 248), Some(&local_name[3..]));

        send_ipc(&mut machine, interrupt_request, &interrupt);
        assert_eq!(machine.read(IPC_REGISTERS + 4, 4).unwrap() & 4, 0);
        assert_eq!(machine.wii_bluetooth_diagnostics().accepted_links, 0);
        let inquiry_only = bluetooth_control(&mut machine.ram, fd, &[0x1a, 0x0c, 1, 1]);
        send_ipc(&mut machine, control_request, &inquiry_only);
        assert_eq!(read_ipc_reply(&mut machine, interrupt_request, IOCTLV), 6);
        assert_eq!(read_ipc_reply(&mut machine, control_request, IOCTLV), 4);
        send_ipc(&mut machine, interrupt_request, &interrupt);
        assert_eq!(machine.read(IPC_REGISTERS + 4, 4).unwrap() & 4, 0);

        let page_scan = bluetooth_control(&mut machine.ram, fd, &[0x1a, 0x0c, 1, 2]);
        send_ipc(&mut machine, control_request, &page_scan);
        assert_eq!(read_ipc_reply(&mut machine, interrupt_request, IOCTLV), 6);
        assert_eq!(read_ipc_reply(&mut machine, control_request, IOCTLV), 4);
        assert_eq!(submit_ipc(&mut machine, interrupt_request, &interrupt), 12);
        assert_eq!(
            machine.ram.read_bytes(0x1a00, 12).unwrap(),
            &[4, 10, 1, 0, 0x1f, 0x19, 0, 0, 4, 0x25, 0, 1]
        );
    }

    #[test]
    fn bluetooth_returns_only_matching_virtual_keys_before_command_complete() {
        let mut machine = BootMachine::default();
        assert!(machine.set_wii_remote_enabled(2, true));
        assert!(machine.set_wii_remote_enabled(0, true));
        let fd = open_bluetooth(&mut machine);
        let control_request = 0x1400;
        let interrupt_request = 0x1800;
        let buffer = 0x1a00;
        let interrupt = bluetooth_interrupt(&mut machine.ram, fd, buffer, 260);
        let read_all = [0x0d, 0x0c, 7, 0, 0, 0, 0, 0, 0, 1];

        send_ipc(&mut machine, interrupt_request, &interrupt);
        assert_eq!(machine.read(IPC_REGISTERS + 4, 4).unwrap() & 4, 0);
        let control = bluetooth_control(&mut machine.ram, fd, &read_all);
        send_ipc(&mut machine, control_request, &control);
        assert_eq!(read_ipc_reply(&mut machine, interrupt_request, IOCTLV), 47);
        assert_eq!(read_ipc_reply(&mut machine, control_request, IOCTLV), 10);
        let event = machine.ram.read_bytes(buffer, 47).unwrap();
        assert_eq!(&event[..9], &[0x15, 45, 2, 1, 0, 0x1f, 0x19, 0, 0]);
        assert_eq!(&event[25..31], &[1, 0, 0x1f, 0x19, 0, 2]);
        let slot_two_key: [u8; 16] = event[31..47].try_into().unwrap();
        assert_ne!(&event[9..25], &slot_two_key);
        assert_eq!(submit_ipc(&mut machine, interrupt_request, &interrupt), 10);
        assert_eq!(
            machine.ram.read_bytes(buffer, 10).unwrap(),
            &[0x0e, 8, 1, 0x0d, 0x0c, 0, 4, 0, 2, 0]
        );

        let reset = bluetooth_control(&mut machine.ram, fd, &[3, 0x0c, 0]);
        assert_eq!(submit_ipc(&mut machine, control_request, &reset), 3);
        assert_eq!(submit_ipc(&mut machine, interrupt_request, &interrupt), 6);
        let read_slot_two = [0x0d, 0x0c, 7, 1, 0, 0x1f, 0x19, 0, 2, 0];
        let control = bluetooth_control(&mut machine.ram, fd, &read_slot_two);
        assert_eq!(submit_ipc(&mut machine, control_request, &control), 10);
        assert_eq!(submit_ipc(&mut machine, interrupt_request, &interrupt), 25);
        let event = machine.ram.read_bytes(buffer, 25).unwrap();
        assert_eq!(&event[..9], &[0x15, 23, 1, 1, 0, 0x1f, 0x19, 0, 2]);
        assert_eq!(&event[9..], &slot_two_key);
        assert_eq!(submit_ipc(&mut machine, interrupt_request, &interrupt), 10);
        assert_eq!(
            machine.ram.read_bytes(buffer, 10).unwrap(),
            &[0x0e, 8, 1, 0x0d, 0x0c, 0, 4, 0, 1, 0]
        );

        assert!(machine.set_wii_remote_enabled(2, false));
        assert_eq!(submit_ipc(&mut machine, control_request, &control), 10);
        assert_eq!(submit_ipc(&mut machine, interrupt_request, &interrupt), 10);
        assert_eq!(
            machine.ram.read_bytes(buffer, 10).unwrap(),
            &[0x0e, 8, 1, 0x0d, 0x0c, 0, 4, 0, 0, 0]
        );
    }

    #[test]
    fn bluetooth_startup_page_timeout_and_empty_key_store_use_command_complete() {
        let mut machine = BootMachine::default();
        machine.enable_ios();
        let fd = open_bluetooth(&mut machine);
        let control_request = 0x1400;
        let interrupt_request = 0x1800;
        let interrupt = bluetooth_interrupt(&mut machine.ram, fd, 0x1a00, 32);

        let exchanges: &[(&[u8], u8, &[u8])] = &[
            (&[0x18, 0x0c, 2, 0, 0x80], 0, &[]),
            (&[0x0d, 0x0c, 7, 0, 0, 0, 0, 0, 0, 1], 0, &[4, 0, 0, 0]),
            (
                &[0x0d, 0x0c, 7, 1, 0, 0x1f, 0x19, 0, 0, 0],
                0,
                &[4, 0, 0, 0],
            ),
            (&[0x0d, 0x0c, 7, 0, 0, 0, 0, 0, 0, 2], 0x12, &[]),
            (&[0x0d, 0x0c, 6, 0, 0, 0, 0, 0, 0], 0x12, &[]),
            (&[0x18, 0x0c, 2, 0, 0], 0x12, &[]),
            (&[0x18, 0x0c, 1, 0x80], 0x12, &[]),
            (&[0x17, 0x0c, 0], 0, &[0, 0x80]),
            (&[0x03, 0x0c, 0], 0, &[]),
            (&[0x17, 0x0c, 0], 0, &[0, 0x20]),
            (&[0x0d, 0x0c, 7, 0, 0, 0, 0, 0, 0, 1], 0, &[4, 0, 0, 0]),
        ];
        for &(command, status, data) in exchanges {
            let control = bluetooth_control(&mut machine.ram, fd, command);
            assert_eq!(
                submit_ipc(&mut machine, control_request, &control),
                command.len() as i32
            );
            assert_eq!(
                submit_ipc(&mut machine, interrupt_request, &interrupt),
                (6 + data.len()) as i32
            );
            assert_eq!(
                machine.ram.read_bytes(0x1a00, 6),
                Some(
                    &[
                        0x0e,
                        4 + data.len() as u8,
                        1,
                        command[0],
                        command[1],
                        status
                    ][..]
                )
            );
            assert_eq!(machine.ram.read_bytes(0x1a06, data.len()), Some(data));
        }

        send_ipc(&mut machine, interrupt_request, &interrupt);
        assert_eq!(machine.read(IPC_REGISTERS + 4, 4).unwrap() & 4, 0);
    }

    #[test]
    fn bluetooth_usb_arms_acl_in_before_reset_without_consuming_hci_events() {
        let mut machine = BootMachine::default();
        machine.enable_ios();
        let fd = open_bluetooth(&mut machine);
        let ctrl_request = 0x1400;
        let irq_request = 0x1800;
        let acl_request = 0x1840;
        let irq_output = 0x1a00;
        let acl_output = 0x1c00;
        machine.ram.dma_bytes(acl_output, 32).unwrap().fill(0xcc);
        let interrupt = bluetooth_interrupt(&mut machine.ram, fd, irq_output, 32);
        send_ipc(&mut machine, irq_request, &interrupt);

        let overlap = bluetooth_acl_in(&mut machine.ram, fd, irq_output, 32);
        assert_eq!(submit_ipc(&mut machine, acl_request, &overlap), INVALID);
        let bulk = bluetooth_acl_in(&mut machine.ram, fd, acl_output, 32);
        assert!(machine.ram.write(0x1b84, 2, 31));
        assert_eq!(submit_ipc(&mut machine, acl_request, &bulk), INVALID);
        assert!(machine.ram.write(0x1b84, 2, 32));
        assert!(machine.ram.write(0x1b80, 1, 0x02));
        assert_eq!(submit_ipc(&mut machine, acl_request, &bulk), INVALID);
        assert!(machine.ram.write(0x1b80, 1, USB_ACL_DATA_IN));
        send_ipc(&mut machine, acl_request, &bulk);
        assert_eq!(machine.read(IPC_REGISTERS + 4, 4).unwrap() & 4, 0);

        let reset = bluetooth_control(&mut machine.ram, fd, &[0x03, 0x0c, 0]);
        send_ipc(&mut machine, ctrl_request, &reset);
        assert_eq!(read_ipc_reply(&mut machine, irq_request, IOCTLV), 6);
        assert_eq!(read_ipc_reply(&mut machine, ctrl_request, IOCTLV), 3);
        assert_eq!(
            machine.ram.read_bytes(irq_output, 6).unwrap(),
            &[0x0e, 4, 1, 0x03, 0x0c, 0]
        );
        assert_eq!(machine.ram.read(acl_request, 4), Some(IOCTLV));
        assert_eq!(machine.ram.read_bytes(acl_output, 32).unwrap(), &[0xcc; 32]);
        assert_eq!(submit_ipc(&mut machine, 0x1860, &bulk), QUEUE_FULL);
        let overlapping_interrupt = bluetooth_interrupt(&mut machine.ram, fd, acl_output, 32);
        assert_eq!(
            submit_ipc(&mut machine, irq_request, &overlapping_interrupt),
            INVALID
        );

        let close = [CLOSE, 0, fd, 0, 0, 0, 0, 0];
        assert_eq!(submit_ipc(&mut machine, 0x1000, &close), 0);
        assert_eq!(machine.ram.read(acl_request, 4), Some(IOCTLV));
        assert_eq!(open_bluetooth(&mut machine), fd);
        send_ipc(&mut machine, 0x1860, &bulk);
        assert_eq!(machine.read(IPC_REGISTERS + 4, 4).unwrap() & 4, 0);
        assert_eq!(submit_ipc(&mut machine, 0x1000, &close), 0);
        assert_eq!(machine.ram.read_bytes(acl_output, 32).unwrap(), &[0xcc; 32]);
    }

    #[test]
    fn bluetooth_usb_replies_independently_before_or_after_interrupt_arming() {
        let mut machine = BootMachine::default();
        machine.enable_ios();
        let fd = open_bluetooth(&mut machine);
        let irq_request = 0x1800;
        let ctrl_request = 0x1400;
        let output = 0x1a00;
        machine.ram.dma_bytes(output, 32).unwrap().fill(0xcc);
        let interrupt = bluetooth_interrupt(&mut machine.ram, fd, output, 32);
        send_ipc(&mut machine, irq_request, &interrupt);
        assert_eq!(machine.read(IPC_REGISTERS + 4, 4).unwrap() & 4, 0);
        assert_eq!(machine.ram.read(irq_request, 4), Some(IOCTLV));
        assert_eq!(submit_ipc(&mut machine, 0x1820, &interrupt), QUEUE_FULL);

        let malformed = bluetooth_control(&mut machine.ram, fd, &[0x03, 0x0c, 1]);
        assert_eq!(submit_ipc(&mut machine, ctrl_request, &malformed), INVALID);
        assert_eq!(machine.ram.read_bytes(output, 32).unwrap(), &[0xcc; 32]);
        let reset = bluetooth_control(&mut machine.ram, fd, &[0x03, 0x0c, 0]);
        send_ipc(&mut machine, ctrl_request, &reset);
        assert_eq!(read_ipc_reply(&mut machine, irq_request, IOCTLV), 6);
        assert_eq!(read_ipc_reply(&mut machine, ctrl_request, IOCTLV), 3);
        assert_eq!(
            machine.ram.read_bytes(output, 7).unwrap(),
            &[0x0e, 4, 1, 0x03, 0x0c, 0, 0xcc]
        );
        assert_eq!(machine.ram.read_bytes(0x1700, 3).unwrap(), &[0x03, 0x0c, 0]);

        let read_bd_addr = bluetooth_control(&mut machine.ram, fd, &[0x09, 0x10, 0]);
        assert_eq!(submit_ipc(&mut machine, ctrl_request, &read_bd_addr), 3);
        assert_eq!(
            submit_ipc(&mut machine, ctrl_request, &read_bd_addr),
            QUEUE_FULL
        );
        assert_eq!(submit_ipc(&mut machine, irq_request, &interrupt), 12);
        assert_eq!(
            machine.ram.read_bytes(output, 13).unwrap(),
            &[
                0x0e, 10, 1, 0x09, 0x10, 0, 0x11, 0x02, 0x19, 0x79, 0, 0xff, 0xcc
            ]
        );
    }

    #[test]
    fn bluetooth_usb_validates_vectors_and_retains_an_event_after_a_short_read() {
        let mut machine = BootMachine::default();
        machine.enable_ios();
        let fd = open_bluetooth(&mut machine);
        let ctrl_request = 0x1400;
        let irq_request = 0x1800;
        let output = 0x1a00;
        let reset = bluetooth_control(&mut machine.ram, fd, &[0x03, 0x0c, 0]);
        assert!(machine.ram.write(0x1690, 2, 0x0400));
        assert_eq!(submit_ipc(&mut machine, ctrl_request, &reset), INVALID);
        assert!(machine.ram.write(0x1690, 2, 0x0300));
        assert!(machine.ram.write(0x1680, 1, 0xa0));
        assert_eq!(submit_ipc(&mut machine, ctrl_request, &reset), INVALID);
        assert!(machine.ram.write(0x1680, 1, USB_HCI_COMMAND_OUT));
        assert_eq!(submit_ipc(&mut machine, ctrl_request, &reset), 3);

        machine.ram.dma_bytes(output, 8).unwrap().fill(0xcc);
        let mut interrupt = bluetooth_interrupt(&mut machine.ram, fd, output, 5);
        assert_eq!(submit_ipc(&mut machine, irq_request, &interrupt), INVALID);
        assert_eq!(machine.ram.read_bytes(output, 8).unwrap(), &[0xcc; 8]);
        interrupt = bluetooth_interrupt(&mut machine.ram, fd, irq_request + 4, 8);
        assert_eq!(submit_ipc(&mut machine, irq_request, &interrupt), INVALID);
        interrupt = bluetooth_interrupt(&mut machine.ram, fd, 0x17ff_fff0, 32);
        assert_eq!(submit_ipc(&mut machine, irq_request, &interrupt), INVALID);
        interrupt = bluetooth_interrupt(&mut machine.ram, fd, output, 8);
        assert!(machine.ram.write(0x1980, 1, 0x82));
        assert_eq!(submit_ipc(&mut machine, irq_request, &interrupt), INVALID);
        assert!(machine.ram.write(0x1980, 1, USB_HCI_EVENT_IN));
        assert_eq!(submit_ipc(&mut machine, irq_request, &interrupt), 6);
        assert_eq!(
            machine.ram.read_bytes(output, 8).unwrap(),
            &[0x0e, 4, 1, 0x03, 0x0c, 0, 0xcc, 0xcc]
        );
    }

    #[test]
    fn bluetooth_usb_close_releases_pending_transfers_and_disc_mount_preserves_them() {
        let root = TestDirectory::new();
        let disc = root.path().join("test.wiirdisc");
        write_disc_with_title(&disc, 0x0001_0000_5445_5354);
        let mut machine = BootMachine::default();
        machine.enable_ios();
        let fd = open_bluetooth(&mut machine);
        let ctrl_request = 0x1400;
        let irq_request = 0x1800;
        let output = 0x1a00;
        let interrupt = bluetooth_interrupt(&mut machine.ram, fd, output, 32);
        let reset = bluetooth_control(&mut machine.ram, fd, &[0x03, 0x0c, 0]);
        send_ipc(&mut machine, irq_request, &interrupt);
        machine.mount_disc(&disc).unwrap();
        send_ipc(&mut machine, ctrl_request, &reset);
        assert_eq!(read_ipc_reply(&mut machine, irq_request, IOCTLV), 6);
        assert_eq!(read_ipc_reply(&mut machine, ctrl_request, IOCTLV), 3);

        machine.ram.dma_bytes(output, 32).unwrap().fill(0xcc);
        send_ipc(&mut machine, irq_request, &interrupt);
        let close = [CLOSE, 0, fd, 0, 0, 0, 0, 0];
        assert_eq!(submit_ipc(&mut machine, 0x1000, &close), 0);
        assert_eq!(machine.ram.read(irq_request, 4), Some(IOCTLV));
        assert_eq!(
            submit_ipc(&mut machine, ctrl_request, &reset),
            BAD_DESCRIPTOR
        );
        assert_eq!(open_bluetooth(&mut machine), fd);
        assert_eq!(submit_ipc(&mut machine, ctrl_request, &reset), 3);
        assert_eq!(machine.ram.read_bytes(output, 32).unwrap(), &[0xcc; 32]);

        // Closing with a queued event discards it for the next handle as well.
        assert_eq!(submit_ipc(&mut machine, 0x1000, &close), 0);
        assert_eq!(open_bluetooth(&mut machine), fd);
        send_ipc(&mut machine, irq_request, &interrupt);
        assert_eq!(machine.read(IPC_REGISTERS + 4, 4).unwrap() & 4, 0);
    }

    fn write_disc_with_title(path: &Path, title: u64) {
        const TMD: usize = 64;
        const TABLE: usize = TMD + 0x80 + 0x54;
        let mut bytes = [0_u8; TABLE + 64];
        bytes[..8].copy_from_slice(b"WIIRDISC");
        bytes[8..12].copy_from_slice(&1_u32.to_le_bytes());
        bytes[12..16].copy_from_slice(&1_u32.to_le_bytes());
        bytes[16..24].copy_from_slice(&(TABLE as u64).to_le_bytes());
        bytes[TMD..TMD + 4].copy_from_slice(&0x0001_0002_u32.to_be_bytes());
        bytes[TMD + 0x80 + 0x4c..TABLE].copy_from_slice(&title.to_be_bytes());
        bytes[TABLE..TABLE + 4].copy_from_slice(&crate::TMD.to_le_bytes());
        bytes[TABLE + 16..TABLE + 24].copy_from_slice(&(TMD as u64).to_le_bytes());
        bytes[TABLE + 24..TABLE + 32].copy_from_slice(&((TABLE - TMD) as u64).to_le_bytes());
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn resort_safe_open_replaces_title_data_only_after_scratch_close_and_rename() {
        const TITLE: u64 = 0x0001_0000_5350_3250;
        const SAVE: &[u8] = b"/title/00010000/53503250/data/save.bin";
        const FOREIGN: &[u8] = b"/title/00010000/524D3850/data/save.bin";
        const TEMP_DIR: &[u8] = b"/tmp/sys/00000000";
        const TEMP_FILE: &[u8] = b"/tmp/sys/00000000/save.bin";
        let root = TestDirectory::new();
        let disc = root.path().join("resort.wrd");
        write_disc_with_title(&disc, TITLE);
        let persistent = NandSave::open(root.path(), TITLE).unwrap();
        persistent
            .create_file(SAVE, SaveAttributes::default())
            .unwrap();
        persistent.write_at(SAVE, 0, b"old").unwrap();

        let mut machine = BootMachine::default();
        machine.enable_ios();
        machine.mount_disc(&disc).unwrap();
        machine.set_save_directory(root.path()).unwrap();
        let request = 0x1000;
        let input = 0x1100;
        let output = 0x1200;
        let submit = |machine: &mut BootMachine, words: &[u32]| submit_ipc(machine, request, words);
        write_nand_path(&mut machine.ram, input, b"/dev/fs");
        let fs = submit(&mut machine, &[OPEN, 0, 0, input, 0, 0, 0, 0]) as u32;
        assert_eq!(fs, FIRST_FD as u32);
        let create = |machine: &mut BootMachine, op, path, attrs| {
            write_nand_path(&mut machine.ram, input + FS_ATTR_PATH as u32, path);
            machine
                .ram
                .dma_bytes(input + FS_ATTR_MODES as u32, 4)
                .unwrap()
                .copy_from_slice(attrs);
            submit(
                machine,
                &[IOCTL, 0, fs, op, input, FS_ATTR_BYTES as u32, 0, 0],
            )
        };
        let open = |machine: &mut BootMachine, path, mode| {
            write_nand_path(&mut machine.ram, input, path);
            submit(machine, &[OPEN, 0, 0, input, mode, 0, 0, 0])
        };

        // The SDK tolerates an already present /tmp/sys and copies the original's attributes.
        assert_eq!(
            create(
                &mut machine,
                FS_CREATE_DIRECTORY,
                b"/tmp/sys",
                &[3, 3, 3, 0]
            ),
            0
        );
        assert_eq!(
            create(
                &mut machine,
                FS_CREATE_DIRECTORY,
                b"/tmp/sys",
                &[3, 3, 3, 0]
            ),
            FS_ALREADY_EXISTS
        );
        assert_eq!(
            create(
                &mut machine,
                FS_CREATE_DIRECTORY,
                b"/tmp/unrelated",
                &[3, 0, 0, 0]
            ),
            FS_ACCESS_DENIED
        );
        assert_eq!(
            create(
                &mut machine,
                FS_CREATE_DIRECTORY,
                b"/tmp/sys/../escape",
                &[3, 0, 0, 0]
            ),
            FS_INVALID
        );
        write_nand_path(&mut machine.ram, input, SAVE);
        assert_eq!(
            submit(
                &mut machine,
                &[IOCTL, 0, fs, FS_GET_ATTRIBUTES, input, 64, output, 74]
            ),
            0
        );
        let attrs: [u8; 4] = machine
            .ram
            .read_bytes(output + FS_ATTR_MODES as u32, 4)
            .unwrap()
            .try_into()
            .unwrap();
        let original = open(&mut machine, SAVE, MODE_READ) as u32;
        assert_eq!(
            create(&mut machine, FS_CREATE_DIRECTORY, TEMP_DIR, &[3, 0, 0, 0]),
            0
        );
        assert_eq!(create(&mut machine, FS_CREATE_FILE, TEMP_FILE, &attrs), 0);
        let scratch = open(&mut machine, TEMP_FILE, MODE_READ | MODE_WRITE) as u32;
        assert_eq!((original, scratch), (fs + 1, fs + 2));
        assert_eq!(
            submit(&mut machine, &[READ, 0, original, output, 3, 0, 0, 0]),
            3
        );
        assert_eq!(
            submit(&mut machine, &[WRITE, 0, scratch, output, 3, 0, 0, 0]),
            3
        );
        assert_eq!(submit(&mut machine, &[SEEK, 0, scratch, 0, 0, 0, 0, 0]), 0);
        assert_eq!(
            submit(&mut machine, &[READ, 0, scratch, output, 3, 0, 0, 0]),
            3
        );
        assert_eq!(machine.ram.read_bytes(output, 3).unwrap(), b"old");
        assert_eq!(submit(&mut machine, &[SEEK, 0, scratch, 0, 0, 0, 0, 0]), 0);
        machine
            .ram
            .dma_bytes(output, 3)
            .unwrap()
            .copy_from_slice(b"new");
        assert_eq!(
            submit(&mut machine, &[WRITE, 0, scratch, output, 3, 0, 0, 0]),
            3
        );

        write_nand_path(&mut machine.ram, input, TEMP_FILE);
        write_nand_path(&mut machine.ram, input + 64, SAVE);
        let rename = [IOCTL, 0, fs, FS_RENAME, input, 128, 0, 0];
        assert_eq!(submit(&mut machine, &rename), FS_IN_USE);
        assert_eq!(submit(&mut machine, &[CLOSE, 0, scratch, 0, 0, 0, 0, 0]), 0);
        assert_eq!(
            submit(&mut machine, &[CLOSE, 0, original, 0, 0, 0, 0, 0]),
            0
        );
        write_nand_path(&mut machine.ram, input + 64, FOREIGN);
        assert_eq!(submit(&mut machine, &rename), FS_ACCESS_DENIED);
        write_nand_path(&mut machine.ram, input + 64, SAVE);
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(root.path().join(format!("{TITLE:016x}.nand-save.lock")))
            .unwrap();
        lock.try_lock().unwrap();
        assert_eq!(submit(&mut machine, &rename), FS_IN_USE);
        let mut saved = [0; 3];
        assert_eq!(persistent.read(SAVE, 0, &mut saved), Ok(3));
        assert_eq!(&saved, b"old");
        drop(lock);
        assert_eq!(submit(&mut machine, &rename), 0);
        assert_eq!(persistent.read(SAVE, 0, &mut saved), Ok(3));
        assert_eq!(&saved, b"new");
        assert_eq!(submit(&mut machine, &rename), FS_NOT_FOUND);
        write_nand_path(&mut machine.ram, input, TEMP_DIR);
        assert_eq!(
            submit(&mut machine, &[IOCTL, 0, fs, FS_DELETE, input, 64, 0, 0]),
            0
        );
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 3);

        machine.mount_disc(&disc).unwrap();
        machine.set_save_directory(root.path()).unwrap();
        assert_eq!(open(&mut machine, TEMP_FILE, MODE_READ), FS_NOT_FOUND);
        assert_eq!(
            create(
                &mut machine,
                FS_CREATE_DIRECTORY,
                b"/tmp/sys",
                &[3, 3, 3, 0]
            ),
            0
        );
    }

    #[test]
    fn guest_ipc_saves_reopens_renames_and_isolates_the_mounted_title() {
        const TITLE_ID: u64 = 0x0001_0000_5445_5354;
        const ROOT: &[u8] = b"/title/00010000/54455354/data";
        const FOLDER: &[u8] = b"/title/00010000/54455354/data/slot";
        const FILE: &[u8] = b"/title/00010000/54455354/data/slot/save";
        const RENAMED: &[u8] = b"/title/00010000/54455354/data/slot/backup";
        const FOREIGN: &[u8] = b"/title/00010000/54455355/data/slot/save";
        let root = TestDirectory::new();
        let disc = root.path().join("test.wiirdisc");
        let foreign_disc = root.path().join("foreign.wiirdisc");
        write_disc_with_title(&disc, TITLE_ID);
        write_disc_with_title(&foreign_disc, TITLE_ID + 1);
        let mut machine = BootMachine::default();
        machine.mount_disc(&disc).unwrap();
        machine.enable_ios();

        let request = 0x1000;
        let input = 0x1100;
        let output = 0x1200;
        let list = 0x1300;
        let inodes = 0x1400;
        let submit = |machine: &mut BootMachine, words: &[u32]| submit_ipc(machine, request, words);
        write_nand_path(&mut machine.ram, input, b"/dev/fs");
        let fs = submit(&mut machine, &[OPEN, 0, 0, input, 0, 0, 0, 0]) as u32;
        assert_eq!(fs, FIRST_FD as u32);

        let create = |machine: &mut BootMachine, op, path, attrs| {
            write_nand_path(&mut machine.ram, input + FS_ATTR_PATH as u32, path);
            machine
                .ram
                .dma_bytes(input + FS_ATTR_MODES as u32, 4)
                .unwrap()
                .copy_from_slice(attrs);
            submit(
                machine,
                &[IOCTL, 0, fs, op, input, FS_ATTR_BYTES as u32, 0, 0],
            )
        };
        assert_eq!(
            create(&mut machine, FS_CREATE_DIRECTORY, FOLDER, &[3, 0, 0, 0]),
            FS_INVALID
        );
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 2);
        machine.set_save_directory(root.path()).unwrap();
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 2);

        assert_eq!(
            create(&mut machine, FS_CREATE_FILE, FOREIGN, &[3, 0, 0, 0]),
            FS_ACCESS_DENIED
        );
        assert_eq!(
            create(&mut machine, FS_CREATE_DIRECTORY, FOLDER, &[3, 0, 0, 0]),
            0
        );
        assert_eq!(create(&mut machine, FS_CREATE_FILE, FILE, &[3, 1, 0, 7]), 0);
        assert_eq!(
            create(&mut machine, FS_CREATE_FILE, FILE, &[3, 1, 0, 7]),
            FS_ALREADY_EXISTS
        );
        write_nand_path(&mut machine.ram, input, FILE);
        assert_eq!(
            submit(
                &mut machine,
                &[IOCTL, 0, fs, FS_GET_ATTRIBUTES, input, 64, output, 74]
            ),
            0
        );
        assert_eq!(
            machine.ram.read_bytes(output + FS_ATTR_MODES as u32, 4),
            Some(&[3, 1, 0, 7][..])
        );

        let fd = submit(&mut machine, &[OPEN, 0, 0, input, 3, 0, 0, 0]) as u32;
        let read_only = submit(&mut machine, &[OPEN, 0, 0, input, 1, 0, 0, 0]) as u32;
        assert_eq!((fd, read_only), (fs + 1, fs + 2));
        machine
            .ram
            .dma_bytes(output, 5)
            .unwrap()
            .copy_from_slice(b"hello");
        assert_eq!(
            submit(&mut machine, &[WRITE, 0, read_only, output, 5, 0, 0, 0]),
            FS_ACCESS_DENIED
        );
        assert_eq!(
            submit(&mut machine, &[WRITE, 0, fd, 0x17ff_ffff, 5, 0, 0, 0]),
            FS_INVALID
        );
        assert_eq!(submit(&mut machine, &[WRITE, 0, fd, output, 5, 0, 0, 0]), 5);
        assert_eq!(
            submit(
                &mut machine,
                &[IOCTL, 0, fd, FS_GET_FILE_STATS, 0, 0, output, 8]
            ),
            0
        );
        assert_eq!(machine.ram.read(output, 4), Some(5));
        assert_eq!(machine.ram.read(output + 4, 4), Some(5));
        assert_eq!(
            submit(&mut machine, &[SEEK, 0, fd, (-2_i32) as u32, 2, 0, 0, 0]),
            3
        );
        assert_eq!(
            submit(&mut machine, &[SEEK, 0, fd, 9, 0, 0, 0, 0]),
            FS_INVALID
        );
        machine.ram.dma_bytes(output, 8).unwrap().fill(0xcc);
        assert_eq!(submit(&mut machine, &[READ, 0, fd, output, 8, 0, 0, 0]), 2);
        assert_eq!(
            machine.ram.read_bytes(output, 8).unwrap(),
            b"lo\xcc\xcc\xcc\xcc\xcc\xcc"
        );
        assert_eq!(
            submit(&mut machine, &[READ, 0, read_only, output, 2, 0, 0, 0]),
            2
        );
        assert_eq!(machine.ram.read_bytes(output, 2).unwrap(), b"he");
        assert_eq!(
            submit(&mut machine, &[IOCTL, 0, fs, FS_DELETE, input, 64, 0, 0]),
            FS_IN_USE
        );
        assert_eq!(submit(&mut machine, &[CLOSE, 0, fd, 0, 0, 0, 0, 0]), 0);
        assert_eq!(
            submit(&mut machine, &[CLOSE, 0, read_only, 0, 0, 0, 0, 0]),
            0
        );

        write_nand_path(&mut machine.ram, input + 64, FOREIGN);
        let rename = [IOCTL, 0, fs, FS_RENAME, input, 128, 0, 0];
        assert_eq!(submit(&mut machine, &rename), FS_ACCESS_DENIED);
        write_nand_path(&mut machine.ram, input + 64, RENAMED);
        assert_eq!(submit(&mut machine, &rename), 0);
        assert_eq!(
            submit(&mut machine, &[OPEN, 0, 0, input, 1, 0, 0, 0]),
            FS_NOT_FOUND
        );

        write_nand_path(&mut machine.ram, input, ROOT);
        write_words(&mut machine.ram, list, &[input, 64, output, 4, inodes, 4]);
        assert_eq!(
            submit(&mut machine, &[IOCTLV, 0, fs, FS_GET_USAGE, 1, 2, list, 0]),
            0
        );
        assert_eq!(machine.ram.read(output, 4), Some(1));
        assert_eq!(machine.ram.read(inodes, 4), Some(3));
        write_nand_path(&mut machine.ram, input, FOLDER);
        write_words(&mut machine.ram, list, &[input, 64, inodes, 4]);
        assert_eq!(
            submit(
                &mut machine,
                &[IOCTLV, 0, fs, FS_READ_DIRECTORY, 1, 1, list, 0]
            ),
            0
        );
        assert_eq!(machine.ram.read(inodes, 4), Some(1));

        machine.mount_disc(&foreign_disc).unwrap();
        machine.set_save_directory(root.path()).unwrap();
        write_nand_path(&mut machine.ram, input, RENAMED);
        assert_eq!(
            submit(&mut machine, &[OPEN, 0, 0, input, 1, 0, 0, 0]),
            NO_DEVICE
        );
        machine.mount_disc(&disc).unwrap();
        machine.set_save_directory(root.path()).unwrap();
        let reopened = submit(&mut machine, &[OPEN, 0, 0, input, 1, 0, 0, 0]) as u32;
        assert_eq!(reopened, fd);
        assert_eq!(
            submit(&mut machine, &[READ, 0, reopened, output, 8, 0, 0, 0]),
            5
        );
        assert_eq!(machine.ram.read_bytes(output, 5).unwrap(), b"hello");
    }

    #[test]
    fn dev_fs_reports_attributes_for_the_virtual_sysconf_file() {
        let mut machine = BootMachine::default();
        machine.enable_ios();
        let request = 0x1000;
        let path = 0x1100;
        let output = 0x1200;
        let submit = |machine: &mut BootMachine, words: &[u32]| submit_ipc(machine, request, words);

        write_nand_path(&mut machine.ram, path, b"/dev/fs");
        let fd = submit(&mut machine, &[OPEN, 0, 0, path, 0, 0, 0, 0]);
        assert_eq!(fd, FIRST_FD);

        let getattr = [IOCTL, 0, fd as u32, FS_GET_ATTRIBUTES, path, 64, output, 74];
        machine.ram.dma_bytes(output, 76).unwrap().fill(0xcc);
        write_nand_path(&mut machine.ram, path, SYSCONF_PATH);
        assert_eq!(submit(&mut machine, &getattr), 0);
        assert_eq!(machine.ram.read_bytes(output, 70).unwrap(), &[0; 70]);
        assert_eq!(
            machine.ram.read_bytes(output + 70, 6).unwrap(),
            &[1, 1, 1, 0, 0xcc, 0xcc]
        );

        machine.ram.dma_bytes(output, 76).unwrap().fill(0xcc);
        write_nand_path(&mut machine.ram, path, b"/shared2/sys/absent");
        assert_eq!(submit(&mut machine, &getattr), FS_NOT_FOUND);
        write_nand_path(&mut machine.ram, path, b"/shared2/../SYSCONF");
        assert_eq!(submit(&mut machine, &getattr), FS_INVALID);
        assert_eq!(machine.ram.read_bytes(output, 76).unwrap(), &[0xcc; 76]);

        write_nand_path(&mut machine.ram, path, SYSCONF_PATH);
        let mut short = getattr;
        short[7] = 73;
        assert_eq!(submit(&mut machine, &short), FS_INVALID);
        assert_eq!(machine.ram.read_bytes(output, 76).unwrap(), &[0xcc; 76]);
    }

    #[test]
    fn virtual_nand_directory_listing_and_usage_follow_the_mounted_title() {
        let mut ram = WiiRam::default();
        let title = Some(0x0001_0000_5445_5354);
        let request = 0x1000;
        let list = 0x1100;
        let path = 0x1200;
        let size = 0x1300;
        let names = 0x1400;
        let count = 0x1500;
        write_nand_path(&mut ram, path, b"/title/00010000/54455354");
        write_words(
            &mut ram,
            request,
            &[IOCTLV, 0, 3, FS_READ_DIRECTORY, 1, 1, list, 0],
        );
        write_words(&mut ram, list, &[path, 64, count, 4]);
        assert_eq!(
            fs_request(&mut ram, IOCTLV, request, None, None, &[]),
            FS_NOT_FOUND
        );
        assert_eq!(fs_request(&mut ram, IOCTLV, request, title, None, &[]), 0);
        assert_eq!(ram.read(count, 4), Some(2));

        write_words(&mut ram, request + 16, &[2, 2]);
        write_words(&mut ram, size, &[2]);
        write_words(&mut ram, list, &[path, 64, size, 4, names, 26, count, 4]);
        assert_eq!(fs_request(&mut ram, IOCTLV, request, title, None, &[]), 0);
        assert_eq!(ram.read_bytes(names, 13).unwrap(), b"data\0content\0");
        assert_eq!(ram.read(count, 4), Some(2));

        write_words(&mut ram, size, &[1]);
        write_words(&mut ram, list + 20, &[13]);
        assert_eq!(fs_request(&mut ram, IOCTLV, request, title, None, &[]), 0);
        assert_eq!(ram.read_bytes(names, 5).unwrap(), b"data\0");
        assert_eq!(ram.read(count, 4), Some(1));

        write_words(&mut ram, size, &[0]);
        write_words(&mut ram, list + 16, &[0, 0]);
        assert_eq!(fs_request(&mut ram, IOCTLV, request, title, None, &[]), 0);
        assert_eq!(ram.read(count, 4), Some(0));

        write_nand_path(&mut ram, path, b"/shared2");
        write_words(&mut ram, request + 12, &[FS_GET_USAGE, 1, 2]);
        write_words(&mut ram, list, &[path, 64, size, 4, count, 4]);
        assert_eq!(fs_request(&mut ram, IOCTLV, request, title, None, &[]), 0);
        assert_eq!(ram.read(size, 4), Some(49)); // SYSCONF plus 48 clusters for the Mii database.
        assert_eq!(ram.read(count, 4), Some(6)); // Four directories and two files.

        write_nand_path(&mut ram, path, SYSCONF_PATH);
        assert_eq!(
            fs_request(&mut ram, IOCTLV, request, title, None, &[]),
            FS_INVALID
        );
        assert_eq!(ram.read(size, 4), Some(49));
        assert_eq!(ram.read(count, 4), Some(6));
    }

    #[test]
    fn ios_serves_a_read_only_empty_face_library_with_a_valid_checksum() {
        let mut machine = BootMachine::default();
        machine.enable_ios();
        let request = 0x1000;
        let path = 0x1100;
        let buffer = 0x2000;
        let submit = |machine: &mut BootMachine, words: &[u32]| submit_ipc(machine, request, words);

        write_nand_path(&mut machine.ram, path, b"/dev/fs");
        let fs = submit(&mut machine, &[OPEN, 0, 0, path, 0, 0, 0, 0]) as u32;
        let getattr = [IOCTL, 0, fs, FS_GET_ATTRIBUTES, path, 64, buffer, 74];
        for expected in [&b"/shared2/menu/FaceLib"[..], RFL_DATABASE_PATH] {
            write_nand_path(&mut machine.ram, path, expected);
            assert_eq!(submit(&mut machine, &getattr), 0);
            assert_eq!(
                machine.ram.read_bytes(buffer + 70, 4).unwrap(),
                &[1, 1, 1, 0]
            );
        }

        for mode in [MODE_WRITE, MODE_READ | MODE_WRITE] {
            assert_eq!(
                submit(&mut machine, &[OPEN, 0, 0, path, mode, 0, 0, 0]),
                FS_ACCESS_DENIED
            );
        }
        let fd = submit(&mut machine, &[OPEN, 0, 0, path, MODE_READ, 0, 0, 0]);
        assert_eq!(fd, FIRST_FD + 1);
        let fd = fd as u32;
        let size = 0xbe6c0;
        let read = [READ, 0, fd, buffer, size + 1, 0, 0, 0];
        assert!(machine.ram.write(buffer + size, 1, 0xcc));
        assert_eq!(submit(&mut machine, &read), size as i32);
        let data = machine.ram.read_bytes(buffer, size as usize + 1).unwrap();
        assert_eq!(&data[..4], b"RNOD");
        assert_eq!(data[0x1cec], 0x80);
        assert_eq!(&data[0x1d00..0x1d08], b"RNHD\xff\xff\xff\xff");
        for slot in data[0x1d10..0x1f1d0].chunks_exact(12) {
            assert_eq!(slot, &[0x7f, 0xff, 0x7f, 0xff, 0, 0, 0, 0, 0, 0, 0, 0]);
        }
        // CRC-16/CCITT computed independently over the legacy empty layout.
        assert_eq!(&data[0x1f1de..0x1f1e0], &[0x9a, 0xff]);
        assert_eq!(data[size as usize], 0xcc);
        assert_eq!(submit(&mut machine, &read), 0);

        let seek = [SEEK, 0, fd, (-2_i32) as u32, 2, 0, 0, 0];
        assert_eq!(submit(&mut machine, &seek), size as i32 - 2);
        let stats = [IOCTL, 0, fd, FS_GET_FILE_STATS, 0, 0, buffer, 8];
        assert_eq!(submit(&mut machine, &stats), 0);
        assert_eq!(machine.ram.read(buffer, 4), Some(size));
        assert_eq!(machine.ram.read(buffer + 4, 4), Some(size - 2));
        assert_eq!(
            submit(&mut machine, &[WRITE, 0, fd, buffer, 2, 0, 0, 0]),
            FS_ACCESS_DENIED
        );
        assert_eq!(submit(&mut machine, &[READ, 0, fd, buffer, 2, 0, 0, 0]), 2);
        assert_eq!(machine.ram.read(buffer, 2), Some(0));
        assert_eq!(submit(&mut machine, &[CLOSE, 0, fd, 0, 0, 0, 0, 0]), 0);
    }

    #[test]
    fn ios_serves_a_read_only_system_configuration_with_independent_file_positions() {
        let mut ram = WiiRam::default();
        let mut ios = Ios::default();
        let path = 0x1000;
        let name = b"/shared2/sys/SYSCONF\0";
        ram.dma_bytes(path, name.len())
            .unwrap()
            .copy_from_slice(name);
        let mut disc = DiscInterface::default();
        assert_eq!(ios.open(&ram, path, 2, &mut disc), FS_ACCESS_DENIED);
        let fd = ios.open(&ram, path, 1, &mut disc);
        let other = ios.open(&ram, path, 1, &mut disc);
        assert_ne!(fd, other);
        let request = 0x2000;
        let output = 0x3000;
        assert!(ram.write(request + 12, 4, output));
        assert!(ram.write(request + 16, 4, sysconf::SIZE as u32));
        assert_eq!(
            ios.system_file_request(&mut ram, READ, request, fd, SystemFile::Sysconf, 0),
            sysconf::SIZE as i32
        );
        assert!(matches!(
            ios.descriptors[(other - FIRST_FD) as usize],
            Some(Device::SystemFile(SystemFile::Sysconf, 0))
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
            ios.system_file_request(
                &mut ram,
                SEEK,
                request,
                fd,
                SystemFile::Sysconf,
                sysconf::SIZE
            ),
            sysconf::SIZE as i32 - 4
        );
        assert!(ram.write(request + 12, 4, 11));
        assert!(ram.write(request + 24, 4, output));
        assert!(ram.write(request + 28, 4, 8));
        assert_eq!(
            ios.system_file_request(
                &mut ram,
                IOCTL,
                request,
                fd,
                SystemFile::Sysconf,
                sysconf::SIZE - 4
            ),
            0
        );
        assert_eq!(ram.read(output, 4), Some(sysconf::SIZE as u32));
        assert_eq!(ram.read(output + 4, 4), Some(sysconf::SIZE as u32 - 4));
    }

    #[test]
    fn guest_ipc_reads_the_mounted_discs_console_settings() {
        let directory = TestDirectory::new();
        let disc = directory.path().join("pal.wrd");
        let mut image = [0_u8; 132];
        image[..8].copy_from_slice(b"WIIRDISC");
        image[8..12].copy_from_slice(&1_u32.to_le_bytes());
        image[12..16].copy_from_slice(&1_u32.to_le_bytes());
        image[16..24].copy_from_slice(&68_u64.to_le_bytes());
        image[64..68].copy_from_slice(b"RM8P");
        image[68..72].copy_from_slice(&crate::RAW.to_le_bytes());
        image[84..92].copy_from_slice(&64_u64.to_le_bytes());
        image[92..100].copy_from_slice(&4_u64.to_le_bytes());
        std::fs::write(&disc, image).unwrap();

        let mut machine = BootMachine::default();
        machine.enable_ios();
        machine.mount_disc(disc).unwrap();
        let request = 0x1000;
        let path = 0x1100;
        let buffer = 0x1200;
        write_nand_path(&mut machine.ram, path, CONSOLE_SETTINGS_PATH);
        let open = [OPEN, 0, 0, path, MODE_WRITE, 0, 0, 0];
        assert_eq!(submit_ipc(&mut machine, request, &open), FS_ACCESS_DENIED);
        let open = [OPEN, 0, 0, path, MODE_READ, 0, 0, 0];
        let fd = submit_ipc(&mut machine, request, &open);
        assert!(fd >= FIRST_FD);
        let fd = fd as u32;
        let read = [READ, 0, fd, buffer, 0x120, 0, 0, 0];
        assert_eq!(submit_ipc(&mut machine, request, &read), 0x100);
        let data = machine.ram.read_bytes(buffer, 0x100).unwrap();
        assert_eq!(data, &sysconf::console_settings(b'P'));
        assert_eq!(&data[..6], &[0xbb, 0xa6, 0xac, 0x92, 0x9a, 0x0b]);
        let plain: Vec<_> = data
            .iter()
            .enumerate()
            .map(|(index, encoded)| encoded ^ (0x73b5_dbfa_u32.rotate_left(index as u32) as u8))
            .collect();
        assert!(plain.starts_with(b"AREA=EUR\r\nMODEL=RVL-001(EUR)\r\n"));
        let video_and_game = b"VIDEO=PAL\r\nGAME=EU\r\n\0";
        assert!(
            plain
                .windows(video_and_game.len())
                .any(|row| row == video_and_game)
        );
        assert_eq!(submit_ipc(&mut machine, request, &read), 0);
        let close = [CLOSE, 0, fd, 0, 0, 0, 0, 0];
        assert_eq!(submit_ipc(&mut machine, request, &close), 0);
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
