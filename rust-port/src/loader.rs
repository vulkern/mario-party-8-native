// SPDX-License-Identifier: GPL-3.0-or-later
//! DOL loading and Wii firmware boot state, adapted from Wii Recomp's loader.c.

use std::io::{self, ErrorKind, Read, Seek};

use crate::memory::{MEM1_SIZE, MEM2_SIZE, contains};
use crate::{Disc, TMD};

pub const DOL_HEADER: usize = 0x100;
pub const DISC_HEADER: usize = 0x440;

const TEXT_SECTIONS: usize = 7;
const SECTIONS: usize = 18;
const MEM1_END: u32 = 0x81800000;
const ARENA_HIGH_BEFORE_TABLE: u32 = 0x817fec60;
const EXEC_INFO_POINTER: u32 = 0x800000f4;
const EXEC_ARG_OFFSET: usize = 0x1000;
pub(crate) const WII_BI2_SIZE: usize = 0x2000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Section {
    file_offset: u32,
    address: u32,
    size: u32,
}

pub struct Dol<'a> {
    bytes: &'a [u8],
    sections: [Section; SECTIONS],
    bss: (u32, u32),
    entry: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DiscBoot {
    pub program_offset: u64,
    pub table_offset: u64,
    pub table_bytes: u32,
}

impl DiscBoot {
    pub fn from_header(header: &[u8]) -> io::Result<Self> {
        if header.len() < DISC_HEADER {
            return Err(invalid("the disc header is cut short"));
        }
        let table_bytes = word(header, 0x428)
            .checked_mul(4)
            .ok_or_else(|| invalid("the file table is too large"))?;
        table_address(table_bytes as usize)?;
        Ok(Self {
            program_offset: u64::from(word(header, 0x420)) << 2,
            table_offset: u64::from(word(header, 0x424)) << 2,
            table_bytes,
        })
    }
}

impl<'a> Dol<'a> {
    pub fn program_bytes(header: &[u8]) -> io::Result<usize> {
        if header.len() < DOL_HEADER {
            return Err(invalid("the DOL header is cut short"));
        }
        let mut end = DOL_HEADER;
        for section in 0..SECTIONS {
            let size = word(header, 0x90 + section * 4);
            if size != 0 {
                let offset = word(header, section * 4);
                let section_end = offset
                    .checked_add(size)
                    .ok_or_else(|| invalid("a DOL section extends past 4 GiB"))?;
                end = end.max(section_end as usize);
            }
        }
        Ok(end)
    }

    pub fn parse(image: &'a [u8]) -> io::Result<Self> {
        let length = Self::program_bytes(image)?;
        let bytes = image
            .get(..length)
            .ok_or_else(|| invalid("the DOL program is cut short"))?;
        let sections = std::array::from_fn(|i| Section {
            file_offset: word(bytes, i * 4),
            address: word(bytes, 0x48 + i * 4),
            size: word(bytes, 0x90 + i * 4),
        });
        for section in sections.iter().filter(|section| section.size != 0) {
            validate_guest_range(section.address, section.size)?;
        }
        let bss = (word(bytes, 0xd8), word(bytes, 0xdc));
        if bss.1 != 0 {
            validate_guest_range(bss.0, bss.1)?;
        }
        Ok(Self {
            bytes,
            sections,
            bss,
            entry: word(bytes, 0xe0),
        })
    }

    /// Signature verification uses the populated sections and header, without disc padding.
    pub fn program(&self) -> &'a [u8] {
        self.bytes
    }

    pub fn entry(&self) -> u32 {
        self.entry
    }

    /// Addresses and byte lengths of the initialized executable sections.
    pub fn text_sections(&self) -> impl Iterator<Item = (u32, usize)> + '_ {
        self.sections[..TEXT_SECTIONS]
            .iter()
            .filter(|section| section.size != 0)
            .map(|section| (section.address, section.size as usize))
    }

    /// Whether a range overlaps initialized sections or BSS, including aliases.
    pub fn overlaps_loaded_memory(&self, address: u32, size: u32) -> bool {
        let start = u64::from(address & 0x3fff_ffff);
        let end = start + u64::from(size);
        size != 0
            && self
                .sections
                .iter()
                .map(|section| (section.address, section.size))
                .chain([self.bss])
                .any(|(address, size)| {
                    let section_start = u64::from(address & 0x3fff_ffff);
                    size != 0 && start < section_start + u64::from(size) && section_start < end
                })
    }

    /// Return an instruction range backed by a single DOL text section.
    pub fn text_range(&self, address: u32, size: usize) -> io::Result<&'a [u8]> {
        if size == 0 || address & 3 != 0 || size & 3 != 0 {
            return Err(invalid(
                "a DOL code range must contain aligned, whole instructions",
            ));
        }
        self.section_range(&self.sections[..TEXT_SECTIONS], address, size)
            .ok_or_else(|| invalid("the requested range is outside a DOL text section"))
    }

    /// Read initialized program data without consulting guest memory or BSS.
    pub fn data_range(&self, address: u32, size: usize) -> io::Result<&'a [u8]> {
        self.section_range(&self.sections[TEXT_SECTIONS..], address, size)
            .ok_or_else(|| invalid("the requested range is outside a DOL data section"))
    }

    fn section_range(&self, sections: &[Section], address: u32, size: usize) -> Option<&'a [u8]> {
        let (section, at) = sections.iter().find_map(|section| {
            let at = address.checked_sub(section.address)? as usize;
            (at < section.size as usize
                && size <= section.size as usize - at
                && section.file_offset as usize >= DOL_HEADER)
                .then_some((section, at))
        })?;
        let from = section.file_offset as usize + at;
        Some(&self.bytes[from..from + size])
    }

    /// The small data sections can overlap BSS, so zeroing precedes the copies.
    pub fn load(&self, memory: &mut impl ProgramMemory) {
        if self.bss.1 != 0 {
            memory.zero(self.bss.0, self.bss.1);
        }
        for section in self.sections.iter().filter(|section| section.size != 0) {
            let from = section.file_offset as usize;
            memory.copy(
                section.address,
                &self.bytes[from..from + section.size as usize],
            );
        }
    }
}

pub trait ProgramMemory {
    fn zero(&mut self, address: u32, length: u32);
    fn copy(&mut self, address: u32, data: &[u8]);
}

pub trait FirmwareMemory {
    fn copy(&mut self, address: u32, data: &[u8]);
    fn word(&mut self, address: u32, value: u32);
    fn hardware(&mut self, address: u32, value: u32, bytes: u32);
    fn settings_raw(&mut self, out: &mut [u8; 0x100]) -> bool;
    fn pal_video(&mut self, region: u8) -> bool;
    fn ios_revision(&mut self) -> u32;
}

pub(crate) struct DiscFirmware {
    pub(crate) header: [u8; DISC_HEADER],
    pub(crate) table: Vec<u8>,
    pub(crate) ios: u32,
}

impl DiscFirmware {
    pub(crate) fn read<R: Read + Seek>(disc: &mut Disc<R>) -> io::Result<Self> {
        let mut header = [0; DISC_HEADER];
        disc.read_partition(0, &mut header)?;
        if word(&header, 0x18) != 0x5d1c9ea3 {
            return Err(invalid("the data partition has no Wii boot header"));
        }
        let boot = DiscBoot::from_header(&header)?;
        let mut table = vec![0; boot.table_bytes as usize];
        disc.read_partition(boot.table_offset, &mut table)?;

        let system = read_tmd_word(disc, 0x44)?;
        let ios = system as u32;
        if system >> 32 != 1 || ios == 0 || ios > u16::MAX as u32 {
            return Err(invalid("the title metadata has no valid IOS version"));
        }
        Ok(Self { header, table, ios })
    }
}

pub(crate) fn read_tmd_word<R: Read + Seek>(disc: &mut Disc<R>, offset: u64) -> io::Result<u64> {
    let entry = disc
        .entry(TMD, None)
        .ok_or_else(|| invalid("the disc has no title metadata"))?;
    let mut signature = [0; 4];
    if entry.size < 4 {
        return Err(invalid("the title metadata signature is truncated"));
    }
    disc.read_image(entry.image_offset, &mut signature)?;
    let body = match u32::from_be_bytes(signature) {
        0x0001_0000 => 0x240,
        0x0001_0001 => 0x140,
        0x0001_0002 => 0x80,
        _ => {
            return Err(invalid(
                "the title metadata signature format is unsupported",
            ));
        }
    };
    let field = body + offset;
    if field + 8 > entry.size {
        return Err(invalid("the title metadata field is truncated"));
    }
    let mut word = [0; 8];
    disc.read_image(entry.image_offset + field, &mut word)?;
    Ok(u64::from_be_bytes(word))
}

pub fn initialize_firmware(
    memory: &mut impl FirmwareMemory,
    header: &[u8],
    table: &[u8],
    ios: u32,
) -> io::Result<()> {
    let header = header
        .get(..0x20)
        .ok_or_else(|| invalid("the disc header is cut short"))?;
    let table_address = table_address(table.len())?;
    memory.copy(0x80000000, header);
    memory.copy(table_address, table);
    for (address, value) in [
        (0x80000018, 0x5d1c9ea3),
        (0x80000020, 0x0d15ea5e),
        (0x80000024, 1),
        (0x80000028, MEM1_SIZE),
        (0x8000002c, 0x23),
    ] {
        memory.word(address, value);
    }
    let mut settings = [0; 0x100];
    if memory.settings_raw(&mut settings) {
        memory.copy(0x80003800, &settings);
    }
    let pal = memory.pal_video(header[3]);
    memory.word(0x800000cc, u32::from(pal));
    if pal {
        memory.hardware(0xcc002002, 1, 2);
        memory.hardware(0xcc002030, (1 << 28) | (263 << 16) | 430, 4);
        memory.hardware(0xcc002034, (1 << 28) | (1 << 16) | 1, 4);
    }

    let mem2_end = match ios {
        0..=22 => 0x93400000_u32,
        28 => 0x93800000,
        _ => 0x93600000,
    };
    for (address, value) in [
        (0x80000030, 0),
        (0x80000034, table_address),
        (0x80000038, table_address),
        (0x8000003c, table.len() as u32),
        (0x800000f0, MEM1_SIZE),
        (EXEC_INFO_POINTER, 0),
        (0x800000f8, 243000000),
        (0x800000fc, 729000000),
        (0x80003100, MEM1_SIZE),
        (0x80003104, MEM1_SIZE),
        (0x80003108, MEM1_END),
        (0x8000310c, 0),
        (0x80003110, table_address),
        (0x80003118, MEM2_SIZE),
        (0x8000311c, MEM2_SIZE),
        (0x80003120, mem2_end),
        (0x80003124, 0x90000800),
        (0x80003128, mem2_end - 0x20000),
        (0x80003130, mem2_end - 0x20000),
        (0x80003134, mem2_end),
        (0x80003138, 0x11),
    ] {
        memory.word(address, value);
    }
    let revision = memory.ios_revision();
    memory.word(0x80003140, ios << 16 | revision);
    memory.word(0x80003144, 0x00123120);
    if ios >= 28 {
        memory.word(0x80003148, mem2_end);
        memory.word(0x8000314c, mem2_end + 0x20000);
    }
    let revision = memory.ios_revision();
    memory.word(0x80003188, ios << 16 | revision);
    memory.copy(0x80003180, &header[..4]);
    Ok(())
}

/// Supply the argument area normally installed by the Wii SDK's OSExec.
/// The guest CRT expands its relative string pointers in place and adopts
/// this block as the arena ceiling before it starts the secondary DOL.
pub(crate) fn install_exec_arguments(
    ram: &mut crate::memory::WiiRam,
    dol: &Dol<'_>,
    mut boot: [u8; WII_BI2_SIZE],
    arguments: &[&str],
) -> io::Result<()> {
    if arguments.is_empty() {
        return Ok(());
    }
    let invalid_args = || invalid("Wii execution arguments exceed their boot block");
    let strings = arguments
        .len()
        .checked_add(2)
        .and_then(|words| words.checked_mul(4))
        .and_then(|bytes| EXEC_ARG_OFFSET.checked_add(bytes))
        .ok_or_else(invalid_args)?;
    if strings > WII_BI2_SIZE {
        return Err(invalid_args());
    }
    boot[EXEC_ARG_OFFSET..].fill(0);
    boot[8..12].copy_from_slice(&(EXEC_ARG_OFFSET as u32).to_be_bytes());
    boot[EXEC_ARG_OFFSET..EXEC_ARG_OFFSET + 4]
        .copy_from_slice(&(arguments.len() as u32).to_be_bytes());
    let mut cursor = strings;
    for (index, argument) in arguments.iter().enumerate() {
        if argument.as_bytes().contains(&0) {
            return Err(invalid("a Wii execution argument contains an embedded NUL"));
        }
        if argument.len() >= WII_BI2_SIZE - cursor {
            return Err(invalid_args());
        }
        let pointer = EXEC_ARG_OFFSET + 4 + index * 4;
        let offset = cursor as u32;
        boot[pointer..pointer + 4].copy_from_slice(&offset.to_be_bytes());
        boot[cursor..cursor + argument.len()].copy_from_slice(argument.as_bytes());
        cursor += argument.len() + 1;
    }
    let fst = ram.read(0x8000_0038, 4).ok_or_else(invalid_args)?;
    let low = ram.read(0x8000_0030, 4).ok_or_else(invalid_args)?;
    let base = fst
        .checked_sub(WII_BI2_SIZE as u32)
        .filter(|&address| fst & 31 == 0 && address >= low.max(0x8000_4000) && fst < MEM1_END)
        .ok_or_else(|| invalid("no MEM1 space below the Wii file table for execution arguments"))?;
    if dol.overlaps_loaded_memory(base, fst - base) {
        return Err(invalid(
            "the Wii execution argument block overlaps loaded DOL memory",
        ));
    }
    ram.copy(base, &boot);
    assert!(ram.write(EXEC_INFO_POINTER, 4, base));
    assert!(ram.write(0x8000_0034, 4, base));
    assert!(ram.write(0x8000_3110, 4, base));
    Ok(())
}

fn table_address(bytes: usize) -> io::Result<u32> {
    let bytes = u32::try_from(bytes).map_err(|_| invalid("the file table is too large"))?;
    if bytes > ARENA_HIGH_BEFORE_TABLE - 0x80000000 {
        return Err(invalid("the file table does not fit in MEM1"));
    }
    Ok((ARENA_HIGH_BEFORE_TABLE - bytes) & !31)
}

fn validate_guest_range(address: u32, size: u32) -> io::Result<()> {
    if !contains(address, size as usize) {
        return Err(invalid("a DOL section extends beyond guest RAM"));
    }
    Ok(())
}

fn word(data: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(data[offset..offset + 4].try_into().unwrap())
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PARTITION;
    use std::io::Cursor;

    #[test]
    fn exec_arguments_match_the_guest_abi_below_the_file_table() {
        let image = [0; DOL_HEADER];
        let dol = Dol::parse(&image).unwrap();
        let mut ram = crate::memory::WiiRam::default();
        let fst = 0x817f_5920;
        let base = fst - WII_BI2_SIZE as u32;
        let mut boot = [0; WII_BI2_SIZE];
        boot[0x24..0x28].copy_from_slice(&5u32.to_be_bytes());
        assert!(ram.write(0x8000_0038, 4, fst));
        assert!(ram.write(fst, 4, 0x0100_0000));
        install_exec_arguments(&mut ram, &dol, boot, &["/EU/sys/resort", "second"]).unwrap();
        assert_eq!(ram.read(EXEC_INFO_POINTER, 4), Some(base));
        assert_eq!(ram.read(0x8000_0034, 4), Some(base));
        assert_eq!(ram.read(0x8000_3110, 4), Some(base));
        assert_eq!(ram.read(base + 8, 4), Some(0x1000));
        assert_eq!(ram.read(base + 0x0c, 4), Some(0));
        assert_eq!(ram.read(base + 0x24, 4), Some(5));
        assert_eq!(ram.read(base + 0x1000, 4), Some(2));
        assert_eq!(ram.read(base + 0x1004, 4), Some(0x1010));
        assert_eq!(ram.read(base + 0x1008, 4), Some(0x101f));
        assert_eq!(ram.read(base + 0x100c, 4), Some(0));
        assert_eq!(
            ram.read_bytes(base + 0x1010, 22),
            Some(b"/EU/sys/resort\0second\0".as_slice())
        );
        assert_eq!(ram.read(fst, 4), Some(0x0100_0000));

        let mut image = image;
        image[0xd8..0xdc].copy_from_slice(&base.to_be_bytes());
        image[0xdc..0xe0].copy_from_slice(&4u32.to_be_bytes());
        let conflicting = Dol::parse(&image).unwrap();
        assert!(install_exec_arguments(&mut ram, &conflicting, boot, &["/other/path"]).is_err());
        assert!(install_exec_arguments(&mut ram, &dol, boot, &["has\0nul"]).is_err());
        assert!(
            install_exec_arguments(&mut ram, &dol, boot, &[&"x".repeat(WII_BI2_SIZE)]).is_err()
        );
        assert_eq!(
            ram.read_bytes(base + 0x1010, 15),
            Some(b"/EU/sys/resort\0".as_slice())
        );
    }

    fn image(signature: u32, body: usize, system_end: usize) -> Vec<u8> {
        let partition = 0x40;
        let fst = 0x480;
        let tmd = partition + fst + 4;
        let metadata_bytes = body + system_end;
        let table = tmd + metadata_bytes;
        let mut bytes = vec![0; table + 2 * 64];
        bytes[..8].copy_from_slice(b"WIIRDISC");
        bytes[8..12].copy_from_slice(&1u32.to_le_bytes());
        bytes[12..16].copy_from_slice(&2u32.to_le_bytes());
        bytes[16..24].copy_from_slice(&(table as u64).to_le_bytes());
        for (slot, kind, from, size) in [
            (table, PARTITION, partition, fst + 4),
            (table + 64, TMD, tmd, metadata_bytes),
        ] {
            bytes[slot..slot + 4].copy_from_slice(&kind.to_le_bytes());
            bytes[slot + 16..slot + 24].copy_from_slice(&(from as u64).to_le_bytes());
            bytes[slot + 24..slot + 32].copy_from_slice(&(size as u64).to_le_bytes());
        }
        bytes[partition..partition + 4].copy_from_slice(b"TESX");
        for (offset, value) in [(0x18, 0x5d1c9ea3), (0x424, fst as u32 / 4), (0x428, 1)] {
            bytes[partition + offset..partition + offset + 4].copy_from_slice(&value.to_be_bytes());
        }
        bytes[partition + fst..tmd].copy_from_slice(b"fst!");
        bytes[tmd..tmd + 4].copy_from_slice(&signature.to_be_bytes());
        if system_end >= 0x4c {
            bytes[tmd + body + 0x44..tmd + body + 0x4c]
                .copy_from_slice(&0x0000_0001_0000_0038_u64.to_be_bytes());
        }
        bytes
    }

    #[test]
    fn disc_boot_reads_partition_table_and_signed_metadata_fields() {
        for (signature, body) in [
            (0x0001_0000, 0x240),
            (0x0001_0001, 0x140),
            (0x0001_0002, 0x80),
        ] {
            let mut disc = Disc::from_reader(Cursor::new(image(signature, body, 0x4c))).unwrap();
            let boot = DiscFirmware::read(&mut disc).unwrap();
            assert_eq!(&boot.header[..4], b"TESX");
            assert_eq!(boot.table, b"fst!");
            assert_eq!(boot.ios, 56);
        }
        let mut disc = Disc::from_reader(Cursor::new(image(0x0001_0001, 0x140, 0x4b))).unwrap();
        assert!(DiscFirmware::read(&mut disc).is_err());
    }
}
