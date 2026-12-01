// SPDX-License-Identifier: GPL-3.0-or-later
//! DOL loading and Wii firmware boot state, adapted from Wii Recomp's loader.c.

use std::io::{self, ErrorKind};

use crate::memory::{MEM1_SIZE, MEM2_SIZE, contains};

pub const DOL_HEADER: usize = 0x100;
pub const DISC_HEADER: usize = 0x440;

const TEXT_SECTIONS: usize = 7;
const SECTIONS: usize = 18;
const MEM1_END: u32 = 0x81800000;
const ARENA_HIGH_BEFORE_TABLE: u32 = 0x817fec60;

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
