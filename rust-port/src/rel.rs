// SPDX-License-Identifier: GPL-3.0-or-later
//! Read executable sections from the Wii SDK's linked REL module list.
//!
//! The guest owns linking and relocation. A snapshot borrows that guest RAM
//! after linking and should be refreshed when the guest changes the module list.

use std::io::{self, ErrorKind};
use std::ops::Range;

use crate::memory::{MEM1_SIZE, MEM2_SIZE, WiiRam};

const MODULE_QUEUE: u32 = 0x8000_30c8;
const REL_HEADER_V1: u32 = 0x40;
const SECTION_ENTRY_BYTES: u32 = 8;
const MAX_LINKED_MODULES: usize = 256;
const MAX_REL_SECTIONS: u32 = 256;
const EXECUTABLE: u32 = 1;

/// One executable section, with the guest linker's relocations applied.
#[derive(Debug, Eq, PartialEq)]
pub struct LinkedRelText<'a> {
    /// Wii REL module number. Different REL files can share a module number.
    pub module_id: u32,
    /// Zero-based index in the linked module's section table.
    pub section_index: u32,
    /// Cached guest execution address.
    pub address: u32,
    /// Big-endian PowerPC instruction bytes borrowed from guest RAM.
    pub bytes: &'a [u8],
}

/// Snapshot the executable sections of the live Wii SDK REL module queue.
///
/// Results follow the order of the queue and each module's section table.
/// An empty queue yields an empty vector. A malformed list or section table
/// yields an InvalidData error without exposing a partial snapshot.
pub fn linked_text(ram: &WiiRam) -> io::Result<Vec<LinkedRelText<'_>>> {
    let queue = cached_bytes(ram, MODULE_QUEUE, 8, "module queue")?;
    let mut current = word(queue, 0);
    let tail = word(queue, 4);
    let mut previous = 0;
    let mut visited = Vec::new();
    let mut text = Vec::new();
    let mut ranges = Vec::new();

    while current != 0 {
        if visited.len() == MAX_LINKED_MODULES {
            return Err(invalid("linked REL queue exceeds its module limit"));
        }
        if visited.contains(&current) {
            return Err(invalid(format!(
                "linked REL queue cycles at {current:#010x}"
            )));
        }
        visited.push(current);
        let header = cached_bytes(ram, current, REL_HEADER_V1, "module header")?;
        if word(header, 8) != previous {
            return Err(invalid(format!(
                "linked REL at {current:#010x} has an inconsistent previous pointer"
            )));
        }
        let module_id = word(header, 0);
        if module_id == 0 {
            return Err(invalid(format!(
                "linked REL at {current:#010x} uses the reserved module ID zero"
            )));
        }
        let header_len = match word(header, 0x1c) {
            1 => REL_HEADER_V1,
            2 => 0x48,
            3 => 0x4c,
            _ => {
                return Err(invalid(format!(
                    "linked REL at {current:#010x} has an unsupported header version"
                )));
            }
        };
        cached_bytes(ram, current, header_len, "module header")?;
        let header_end = current + header_len;
        ranges.push(current..header_end);
        let count = word(header, 0x0c);
        if !(1..=MAX_REL_SECTIONS).contains(&count) {
            return Err(invalid(format!(
                "linked REL at {current:#010x} has an invalid section count"
            )));
        }
        let table = word(header, 0x10);
        let table_len = count * SECTION_ENTRY_BYTES;
        let table_data = cached_bytes(ram, table, table_len, "linked section table")?;
        if table < header_end || cached_bank_end(current) != cached_bank_end(table) {
            return Err(invalid(format!(
                "linked REL at {current:#010x} has a section table outside its image"
            )));
        }
        ranges.push(table..table + table_len);
        for (index, entry) in table_data
            .chunks_exact(SECTION_ENTRY_BYTES as usize)
            .enumerate()
        {
            let packed_address = word(entry, 0);
            if packed_address & EXECUTABLE == 0 {
                continue;
            }
            let address = packed_address & !EXECUTABLE;
            let size = word(entry, 4);
            if size == 0 || size & 3 != 0 {
                return Err(invalid(format!(
                    "linked REL {module_id} section {index} has an invalid text length"
                )));
            }
            let bytes = cached_bytes(ram, address, size, "linked executable section")?;
            if address < header_end || cached_bank_end(current) != cached_bank_end(address) {
                return Err(invalid(format!(
                    "linked REL {module_id} section {index} lies outside its image"
                )));
            }
            text.push(LinkedRelText {
                module_id,
                section_index: index as u32,
                address,
                bytes,
            });
            ranges.push(address..address + size);
        }
        previous = current;
        current = word(header, 4);
    }
    if previous != tail {
        return Err(invalid(
            "linked REL queue tail does not match its last module",
        ));
    }
    validate_nonoverlapping(&mut ranges)?;
    Ok(text)
}

fn cached_bank_end(address: u32) -> Option<u32> {
    const MEM1_BASE: u32 = 0x8000_0000;
    const MEM2_BASE: u32 = 0x9000_0000;
    const MEM1_END: u32 = MEM1_BASE + MEM1_SIZE;
    const MEM2_END: u32 = MEM2_BASE + MEM2_SIZE;
    match address {
        MEM1_BASE..MEM1_END => Some(MEM1_END),
        MEM2_BASE..MEM2_END => Some(MEM2_END),
        _ => None,
    }
}

fn cached_bytes<'a>(ram: &'a WiiRam, address: u32, size: u32, label: &str) -> io::Result<&'a [u8]> {
    let range_error = || invalid(format!("invalid REL {label} range at {address:#010x}"));
    let end = address.checked_add(size).ok_or_else(range_error)?;
    if address & 3 != 0 || cached_bank_end(address).is_none_or(|bank_end| end > bank_end) {
        return Err(range_error());
    }
    ram.read_bytes(address, size as usize)
        .ok_or_else(range_error)
}

fn validate_nonoverlapping(ranges: &mut [Range<u32>]) -> io::Result<()> {
    ranges.sort_unstable_by_key(|range| range.start);
    if let Some(overlap) = ranges.windows(2).find(|pair| pair[0].end > pair[1].start) {
        return Err(invalid(format!(
            "linked REL snapshots overlap at {:#010x}",
            overlap[1].start
        )));
    }
    Ok(())
}

fn word(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: u32 = 0x8000_4000;
    const SECOND: u32 = 0x9000_2000;
    const TABLE_OFFSET: u32 = 0x4c;
    const TEXT_OFFSET: u32 = 0x100;
    const NOP: u32 = 0x6000_0000;
    const RETURN: u32 = 0x4e80_0020;

    fn queue(ram: &mut WiiRam, head: u32, tail: u32) {
        assert!(ram.write(MODULE_QUEUE, 4, head));
        assert!(ram.write(MODULE_QUEUE + 4, 4, tail));
    }

    fn module(ram: &mut WiiRam, address: u32, id: u32, previous: u32, next: u32) {
        for (offset, value) in [
            (0, id),
            (4, next),
            (8, previous),
            (0x0c, 3),
            (0x10, address + TABLE_OFFSET),
            (0x1c, 3),
            (TABLE_OFFSET + 8, address + TEXT_OFFSET + EXECUTABLE),
            (TABLE_OFFSET + 12, 8),
            (TABLE_OFFSET + 16, address + TEXT_OFFSET + 8),
            (TABLE_OFFSET + 20, 4),
            (TEXT_OFFSET, NOP),
            (TEXT_OFFSET + 4, RETURN),
        ] {
            assert!(ram.write(address + offset, 4, value));
        }
    }

    #[test]
    fn reads_linked_code_in_both_banks_and_ignores_an_unlinked_header() {
        let mut ram = WiiRam::default();
        assert!(linked_text(&ram).unwrap().is_empty());
        module(&mut ram, FIRST, 1, 0, SECOND);
        module(&mut ram, SECOND, 1, FIRST, 0);
        queue(&mut ram, FIRST, SECOND);
        let expected = [0x60, 0, 0, 0, 0x4e, 0x80, 0, 0x20];
        assert_eq!(
            linked_text(&ram).unwrap(),
            [
                LinkedRelText {
                    module_id: 1,
                    section_index: 1,
                    address: FIRST + TEXT_OFFSET,
                    bytes: &expected,
                },
                LinkedRelText {
                    module_id: 1,
                    section_index: 1,
                    address: SECOND + TEXT_OFFSET,
                    bytes: &expected,
                },
            ]
        );
        // OSUnlink removes the first header from the queue before reusing RAM.
        queue(&mut ram, SECOND, SECOND);
        assert!(ram.write(SECOND + 8, 4, 0));
        assert!(ram.write(SECOND + TEXT_OFFSET, 4, RETURN));
        assert_eq!(ram.read(FIRST + 4, 4), Some(SECOND));
        let remaining = linked_text(&ram).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].address, SECOND + TEXT_OFFSET);
        assert_eq!(&remaining[0].bytes[..4], &RETURN.to_be_bytes());
    }

    fn rejected(ram: &WiiRam, detail: &str) {
        let error = linked_text(ram).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert!(error.to_string().contains(detail), "{error}");
    }

    #[test]
    fn rejects_inconsistent_links_and_lists_beyond_the_limit() {
        let mut ram = WiiRam::default();
        queue(&mut ram, 0, FIRST);
        rejected(&ram, "tail");
        module(&mut ram, FIRST, 1, 0, SECOND);
        module(&mut ram, SECOND, 2, 0, 0);
        queue(&mut ram, FIRST, SECOND);
        rejected(&ram, "previous");
        assert!(ram.write(SECOND + 8, 4, FIRST));
        assert!(ram.write(SECOND + 4, 4, FIRST));
        rejected(&ram, "cycles");

        let stride = 0x200;
        for index in 0..=MAX_LINKED_MODULES as u32 {
            let address = FIRST + index * stride;
            let previous = if index == 0 { 0 } else { address - stride };
            let next = if index == MAX_LINKED_MODULES as u32 {
                0
            } else {
                address + stride
            };
            module(&mut ram, address, index + 1, previous, next);
        }
        queue(&mut ram, FIRST, FIRST + MAX_LINKED_MODULES as u32 * stride);
        rejected(&ram, "module limit");
    }

    #[test]
    fn rejects_relative_or_aliased_tables_and_bad_text_ranges() {
        let mut ram = WiiRam::default();
        module(&mut ram, FIRST, 1, 0, 0);
        queue(&mut ram, FIRST | 0x4000_0000, FIRST | 0x4000_0000);
        rejected(&ram, "module header range");
        queue(&mut ram, FIRST, FIRST);
        let text_entry = FIRST + TABLE_OFFSET + 8;
        for (offset, value, detail) in [
            (0x10, TABLE_OFFSET, "section table range"),
            (0x10, FIRST, "outside its image"),
            (0x0c, MAX_REL_SECTIONS + 1, "section count"),
            (0x1c, 4, "header version"),
            (text_entry - FIRST, 0x817f_fffd, "executable section range"),
            (text_entry - FIRST, SECOND + 1, "outside its image"),
            (text_entry - FIRST, FIRST + TABLE_OFFSET + 1, "overlap"),
            (text_entry + 4 - FIRST, 6, "text length"),
        ] {
            let address = FIRST + offset;
            let original = ram.read(address, 4).unwrap();
            assert!(ram.write(address, 4, value));
            rejected(&ram, detail);
            assert!(ram.write(address, 4, original));
        }
        assert_eq!(linked_text(&ram).unwrap().len(), 1);
    }
}
