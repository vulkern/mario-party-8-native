// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest RAM for the Rust Wii machine. MMIO is handled separately.

use std::ops::Range;

use crate::loader::ProgramMemory;

pub(crate) const MEM1_SIZE: u32 = 24 << 20;
pub(crate) const MEM2_SIZE: u32 = 64 << 20;
pub(crate) const LOCKED_CACHE: u32 = 0x20000000;
pub(crate) const LOCKED_CACHE_SIZE: u32 = 0x4000;
const BANKS: [(u32, u32); 3] = [
    (0, MEM1_SIZE),
    (0x10000000, MEM2_SIZE),
    (LOCKED_CACHE, LOCKED_CACHE_SIZE),
];

/// Map the Wii runtime's physical, cached and uncached aliases into their
/// backing banks. An access must fit entirely inside one bank.
fn locate(address: u32, size: usize) -> Option<(usize, Range<usize>)> {
    let physical = address & 0x3fff_ffff;
    BANKS
        .iter()
        .enumerate()
        .find_map(|(index, &(base, length))| {
            let start = physical.checked_sub(base)? as usize;
            let end = start.checked_add(size)?;
            (start < length as usize && end <= length as usize).then_some((index, start..end))
        })
}

pub(crate) fn contains(address: u32, bytes: usize) -> bool {
    locate(address, bytes).is_some()
}

pub struct WiiRam {
    banks: [Box<[u8]>; 3],
}

impl Default for WiiRam {
    fn default() -> Self {
        Self {
            banks: BANKS.map(|(_, size)| vec![0; size as usize].into_boxed_slice()),
        }
    }
}

impl WiiRam {
    pub(crate) fn read_bytes(&self, address: u32, bytes: usize) -> Option<&[u8]> {
        let (bank, range) = locate(address, bytes)?;
        Some(&self.banks[bank][range])
    }

    pub(crate) fn dma_bytes(&mut self, address: u32, bytes: usize) -> Option<&mut [u8]> {
        let (bank, range) = locate(address, bytes)?;
        Some(&mut self.banks[bank][range])
    }

    pub(crate) fn copy_dma(&mut self, from: u32, to: u32, bytes: usize) -> Option<()> {
        let (source, source_range) = locate(from, bytes)?;
        let (destination, destination_range) = locate(to, bytes)?;
        if source == destination {
            self.banks[source].copy_within(source_range, destination_range.start);
            return Some(());
        }
        let (lower, upper) = self.banks.split_at_mut(source.max(destination));
        let (source, destination) = if source < destination {
            (&lower[source], &mut upper[0])
        } else {
            (&upper[0], &mut lower[destination])
        };
        destination[destination_range].copy_from_slice(&source[source_range]);
        Some(())
    }

    pub(crate) fn zero_cache_block(&mut self, address: u32) -> bool {
        let Some((bank, range)) = locate(address & !31, 32) else {
            return false;
        };
        self.banks[bank][range].fill(0);
        true
    }

    pub fn read(&self, address: u32, bytes: u8) -> Option<u32> {
        if bytes > 4 {
            return None;
        }
        self.read_wide(address, bytes).map(|value| value as u32)
    }

    pub fn write(&mut self, address: u32, bytes: u8, value: u32) -> bool {
        bytes <= 4 && self.write_wide(address, bytes, u64::from(value))
    }

    pub fn read_wide(&self, address: u32, bytes: u8) -> Option<u64> {
        let width = width(bytes)?;
        let mut word = [0; 8];
        word[8 - width..].copy_from_slice(self.read_bytes(address, width)?);
        Some(u64::from_be_bytes(word))
    }

    pub fn write_wide(&mut self, address: u32, bytes: u8, value: u64) -> bool {
        let Some(width) = width(bytes) else {
            return false;
        };
        let Some((bank, range)) = locate(address, width) else {
            return false;
        };
        self.banks[bank][range].copy_from_slice(&value.to_be_bytes()[8 - width..]);
        true
    }
}

impl ProgramMemory for WiiRam {
    fn zero(&mut self, address: u32, length: u32) {
        let (bank, range) = locate(address, length as usize).expect("validated DOL BSS");
        self.banks[bank][range].fill(0);
    }

    fn copy(&mut self, address: u32, data: &[u8]) {
        let (bank, range) = locate(address, data.len()).expect("validated DOL section");
        self.banks[bank][range].copy_from_slice(data);
    }
}

fn width(bytes: u8) -> Option<usize> {
    match bytes {
        1 | 2 | 4 | 8 => Some(usize::from(bytes)),
        _ => None,
    }
}
