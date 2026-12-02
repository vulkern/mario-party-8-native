// SPDX-License-Identifier: GPL-3.0-or-later
//! WIIRDISC v1 reader. The format and virtual drive behavior come from Wii Recomp.

mod aram;
mod audio_dma;
mod audio_interface;
mod boot_ffi;
mod command_processor;
mod disc_interface;
mod dsp_control;
mod dsp_core;
mod dsp_mailbox;
mod exi;
mod ffi;
mod gx_commands;
mod gx_framebuffer;
pub mod gx_software;
pub mod gx_tev;
pub mod gx_texture;
pub mod gx_vertex;
mod ios;
mod ipc;
pub mod loader;
pub mod machine;
pub mod memory;
mod memory_interface;
mod nand_save;
pub mod performance_report;
mod pixel_engine;
mod processor_interface;
pub mod recipes;
pub mod rel;
mod serial_interface;
pub mod settings;
mod sysconf;
pub mod video;
mod video_interface;
pub mod wii_banner;
pub mod wii_bluetooth;
pub mod wii_bluetooth_acl;
mod wii_remote_identity;
pub mod wii_remote_reports;

pub use nand_save::SaveError;

pub(crate) const TIME_BASE_HZ: u64 = 60_750_000;

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

pub const PARTITION: u32 = 1;
pub const RAW: u32 = 2;
pub const TICKET: u32 = 3;
pub const TMD: u32 = 4;
pub const NATIVE: u32 = 6;
pub const SHADERS: u32 = 7;
pub const RAW_SIZE: usize = 0x50000;

const RECORD_SIZE: usize = 64;
const MAX_ENTRIES: u32 = 16_384;
const FORMAT_VERSION: u32 = 1;
const READ_WINDOW_BYTES: usize = 128 * 1024;
const READ_WINDOW_COUNT: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Entry {
    pub kind: u32,
    pub disc_offset: u64,
    pub image_offset: u64,
    pub size: u64,
    name: [u8; 32],
}

impl Entry {
    /// Names are bytes because the packer can truncate a multibyte character.
    pub fn name(&self) -> &[u8] {
        let end = self.name.iter().position(|&byte| byte == 0).unwrap_or(32);
        &self.name[..end]
    }
}

pub struct Disc<R> {
    image: R,
    payload_end: u64,
    entries: Vec<Entry>,
    partition: Vec<Entry>,
    raw: Vec<u8>,
    partition_cache: Option<VecDeque<ReadWindow>>,
}

struct ReadWindow {
    offset: u64,
    data: Box<[u8]>,
}

impl Disc<File> {
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        Ok(Self::from_reader(File::open(path)?)?.with_partition_cache())
    }
}

impl<R: Read + Seek> Disc<R> {
    pub fn from_reader(mut image: R) -> io::Result<Self> {
        let length = image.seek(SeekFrom::End(0))?;
        image.seek(SeekFrom::Start(0))?;
        let mut row = [0; RECORD_SIZE];
        image.read_exact(&mut row)?;
        if &row[..8] != b"WIIRDISC" || le_u32(&row, 8) != FORMAT_VERSION {
            return Err(invalid("expected a WIIRDISC version 1 image"));
        }
        let count = le_u32(&row, 12);
        let table = le_u64(&row, 16);
        if count > MAX_ENTRIES || table < RECORD_SIZE as u64 {
            return Err(invalid("invalid entry count or table offset"));
        }
        check_span(table, u64::from(count) * RECORD_SIZE as u64, length)?;
        image.seek(SeekFrom::Start(table))?;

        let mut entries = Vec::with_capacity(count as usize);
        let mut partition = Vec::new();
        for _ in 0..count {
            image.read_exact(&mut row)?;
            let entry = Entry {
                kind: le_u32(&row, 0),
                disc_offset: le_u64(&row, 8),
                image_offset: le_u64(&row, 16),
                size: le_u64(&row, 24),
                name: row[32..].try_into().unwrap(),
            };
            if entry.image_offset < RECORD_SIZE as u64 {
                return Err(invalid("entry points into the header"));
            }
            check_span(entry.image_offset, entry.size, table)?;
            if entry.kind == PARTITION && entry.size != 0 {
                check_span(entry.disc_offset, entry.size, u64::MAX)?;
                partition.push(entry);
            }
            entries.push(entry);
        }
        partition.sort_unstable_by_key(|entry| entry.disc_offset);
        if partition
            .windows(2)
            .any(|pair| pair[0].disc_offset + pair[0].size > pair[1].disc_offset)
        {
            return Err(invalid("overlapping partition entries"));
        }

        let mut raw = vec![0; RAW_SIZE];
        for entry in entries
            .iter()
            .filter(|e| e.kind == RAW && e.disc_offset < RAW_SIZE as u64)
        {
            let start = entry.disc_offset as usize;
            let size = entry.size.min((RAW_SIZE - start) as u64) as usize;
            image.seek(SeekFrom::Start(entry.image_offset))?;
            image.read_exact(&mut raw[start..start + size])?;
        }
        // The virtual drive serves one data partition at 0x0f800000.
        for (offset, value) in [
            (0x40000, 1_u32),
            (0x40004, 0x40020 >> 2),
            (0x40020, 0x0f800000 >> 2),
            (0x40024, 0),
            (0x4fffc, 0xc3f81a8e),
        ] {
            raw[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
        }
        Ok(Self {
            image,
            payload_end: table,
            entries,
            partition,
            raw,
            partition_cache: None,
        })
    }

    /// Enable a bounded read-ahead cache for small partition reads.
    /// The raw header and large native libraries have separate read paths.
    pub fn with_partition_cache(mut self) -> Self {
        self.partition_cache = Some(VecDeque::new());
        self
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn into_reader(self) -> R {
        self.image
    }

    pub fn entry(&self, kind: u32, name: Option<&[u8]>) -> Option<Entry> {
        self.entries
            .iter()
            .rev()
            .copied()
            .find(|entry| entry.kind == kind && name.is_none_or(|name| name == entry.name()))
    }

    /// Number of partition rows, including any zero-length files.
    pub fn partition_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.kind == PARTITION)
            .count()
    }

    /// Read the partition address space. Padding between files reads as zero.
    pub fn read_partition(&mut self, mut offset: u64, mut out: &mut [u8]) -> io::Result<()> {
        check_span(offset, out.len() as u64, u64::MAX)?;
        let mut index = self
            .partition
            .partition_point(|entry| entry.disc_offset + entry.size <= offset);
        while !out.is_empty() {
            let Some(entry) = self.partition.get(index).copied() else {
                out.fill(0);
                break;
            };
            let count = if offset < entry.disc_offset {
                let count = (entry.disc_offset - offset).min(out.len() as u64) as usize;
                out[..count].fill(0);
                count
            } else {
                let inside = offset - entry.disc_offset;
                let count = (entry.size - inside).min(out.len() as u64) as usize;
                self.read_partition_piece(entry, inside, &mut out[..count])?;
                index += 1;
                count
            };
            offset += count as u64;
            out = &mut out[count..];
        }
        Ok(())
    }

    fn read_partition_piece(
        &mut self,
        entry: Entry,
        inside: u64,
        out: &mut [u8],
    ) -> io::Result<()> {
        let offset = entry.image_offset + inside;
        let Some(cache) = self.partition_cache.as_mut() else {
            return self.read_image(offset, out);
        };
        let width = READ_WINDOW_BYTES as u64;
        let window_start = inside / width * width;
        let skip = (inside - window_start) as usize;
        if out.len() > READ_WINDOW_BYTES - skip {
            return self.read_image(offset, out);
        }
        let start = entry.image_offset + window_start;
        let bytes = (entry.size - window_start).min(width) as usize;
        if let Some(index) = cache
            .iter()
            .position(|window| window.offset == start && window.data.len() == bytes)
        {
            let window = cache.remove(index).unwrap();
            out.copy_from_slice(&window.data[skip..skip + out.len()]);
            cache.push_front(window);
            return Ok(());
        }
        let mut data = vec![0; bytes].into_boxed_slice();
        if self.image.seek(SeekFrom::Start(start)).is_err()
            || self.image.read_exact(&mut data).is_err()
        {
            // Read-ahead is opportunistic. If adjacent data can't be fetched,
            // retry only the bytes the guest actually asked for.
            return self.read_image(offset, out);
        }
        out.copy_from_slice(&data[skip..skip + out.len()]);
        if cache.len() == READ_WINDOW_COUNT {
            cache.pop_back();
        }
        cache.push_front(ReadWindow {
            offset: start,
            data,
        });
        Ok(())
    }

    pub fn read_raw(&self, offset: u64, out: &mut [u8]) -> io::Result<()> {
        check_span(offset, out.len() as u64, RAW_SIZE as u64)?;
        let offset = offset as usize;
        out.copy_from_slice(&self.raw[offset..offset + out.len()]);
        Ok(())
    }

    pub fn read_image(&mut self, offset: u64, out: &mut [u8]) -> io::Result<()> {
        check_span(offset, out.len() as u64, self.payload_end)?;
        self.image.seek(SeekFrom::Start(offset))?;
        self.image.read_exact(out)
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn check_span(start: u64, size: u64, limit: u64) -> io::Result<()> {
    if start > limit || size > limit - start {
        return Err(invalid("read or entry extends beyond its address space"));
    }
    Ok(())
}

fn le_u32(row: &[u8; RECORD_SIZE], offset: usize) -> u32 {
    u32::from_le_bytes(row[offset..offset + 4].try_into().unwrap())
}

fn le_u64(row: &[u8; RECORD_SIZE], offset: usize) -> u64 {
    u64::from_le_bytes(row[offset..offset + 8].try_into().unwrap())
}
