// SPDX-License-Identifier: GPL-3.0-or-later
use mp8_disc::{Disc, NATIVE, PARTITION, RAW, RAW_SIZE};
use std::cell::Cell;
use std::io::{self, Cursor, Read, Seek, SeekFrom};

fn header(count: u32, table: u64) -> [u8; 64] {
    let mut bytes = [0; 64];
    bytes[..8].copy_from_slice(b"WIIRDISC");
    bytes[8..12].copy_from_slice(&1_u32.to_le_bytes());
    bytes[12..16].copy_from_slice(&count.to_le_bytes());
    bytes[16..24].copy_from_slice(&table.to_le_bytes());
    bytes
}

fn row(kind: u32, disc: u64, offset: u64, size: u64, name: &[u8]) -> [u8; 64] {
    let mut bytes = [0; 64];
    bytes[..4].copy_from_slice(&kind.to_le_bytes());
    bytes[8..16].copy_from_slice(&disc.to_le_bytes());
    bytes[16..24].copy_from_slice(&offset.to_le_bytes());
    bytes[24..32].copy_from_slice(&size.to_le_bytes());
    bytes[32..32 + name.len()].copy_from_slice(name);
    bytes
}

#[test]
fn reads_sorted_partition_gaps_raw_header_and_native_entry() {
    let payload = b"RM8P01xyz123DLL";
    let table = (64 + payload.len()) as u64;
    let mut image = header(5, table).to_vec();
    image.extend(payload);
    for row in [
        row(RAW, 0, 64, 6, b"header.bin"),
        row(PARTITION, 7, 70, 3, b"later"),
        row(PARTITION, 3, 73, 3, b"first"),
        row(PARTITION, 6, table, 0, b"empty"),
        row(NATIVE, 0, 76, 3, b"windows-x86_64"),
    ] {
        image.extend(row);
    }
    let mut disc = Disc::from_reader(Cursor::new(image)).unwrap();
    assert_eq!(disc.partition_count(), 3);
    let mut data = [0xff; 10];
    disc.read_partition(2, &mut data).unwrap();
    assert_eq!(&data, b"\x00123\0xyz\0\0");
    disc.read_raw(0, &mut data[..6]).unwrap();
    assert_eq!(&data[..6], b"RM8P01");
    disc.read_raw(0x40000, &mut data[..8]).unwrap();
    assert_eq!(&data[..8], &[0, 0, 0, 1, 0, 1, 0, 8]);
    disc.read_raw((RAW_SIZE - 4) as u64, &mut data[..4])
        .unwrap();
    assert_eq!(data[..4], 0xc3f81a8e_u32.to_be_bytes());
    assert!(disc.read_raw(RAW_SIZE as u64, &mut data[..1]).is_err());

    let native = disc.entry(NATIVE, Some(b"windows-x86_64")).unwrap();
    disc.read_image(native.image_offset, &mut data[..3])
        .unwrap();
    assert_eq!(&data[..3], b"DLL");
    assert!(disc.entry(NATIVE, Some(b"linux-x86_64")).is_none());
}

#[test]
fn rejects_truncated_tables_and_invalid_entry_spans() {
    for entry in [
        row(PARTITION, 0, 63, 1, b""),
        row(PARTITION, 0, 64, 1, b""),
        row(PARTITION, 0, u64::MAX, 2, b""),
    ] {
        let mut image = header(1, 64).to_vec();
        image.extend(entry);
        assert!(Disc::from_reader(Cursor::new(image)).is_err());
    }
    assert!(Disc::from_reader(Cursor::new(header(1, 64))).is_err());
}

struct Sparse {
    position: u64,
    length: u64,
    regions: Vec<(u64, Vec<u8>)>,
}

impl Read for Sparse {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let count = self
            .length
            .saturating_sub(self.position)
            .min(buf.len() as u64) as usize;
        for (relative, byte) in buf[..count].iter_mut().enumerate() {
            let at = self.position + relative as u64;
            *byte = self
                .regions
                .iter()
                .find_map(|(start, region)| {
                    let index = usize::try_from(at.checked_sub(*start)?).ok()?;
                    region.get(index).copied()
                })
                .unwrap_or(0);
        }
        self.position += count as u64;
        Ok(count)
    }
}

impl Seek for Sparse {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.position = match position {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::End(offset) => self.length.checked_add_signed(offset),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
        }
        .ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.position)
    }
}

#[test]
fn reads_table_and_payload_beyond_four_gibibytes() {
    let data = 0x1_0000_0020;
    let table = data + 32;
    let image = Sparse {
        position: 0,
        length: table + 64,
        regions: vec![
            (0, header(1, table).to_vec()),
            (data, b"wide".to_vec()),
            (table, row(PARTITION, data, data, 4, b"wide").to_vec()),
        ],
    };
    let mut disc = Disc::from_reader(image).unwrap();
    let mut out = [0xff; 6];
    disc.read_partition(data - 1, &mut out).unwrap();
    assert_eq!(&out, b"\0wide\0");
    assert!(disc.read_partition(u64::MAX, &mut out).is_err());
}

#[test]
fn nearby_partition_reads_share_a_window_without_changing_padding() {
    struct Counted<'a> {
        bytes: Cursor<Vec<u8>>,
        reads: &'a Cell<usize>,
    }
    impl Read for Counted<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            self.reads.set(self.reads.get() + 1);
            self.bytes.read(out)
        }
    }
    impl Seek for Counted<'_> {
        fn seek(&mut self, offset: SeekFrom) -> io::Result<u64> {
            self.bytes.seek(offset)
        }
    }
    let reads = Cell::new(0);
    let table = 64 + 220_000;
    let mut image = header(2, table).to_vec();
    image.extend((0..220_000).map(|i| (i % 251) as u8));
    image.extend(row(PARTITION, 20, 64, 219_990, b"part"));
    image.extend(row(PARTITION, 220_020, table - 10, 10, b"next"));
    let mut disc = Disc::from_reader(Counted {
        bytes: Cursor::new(image),
        reads: &reads,
    })
    .unwrap()
    .with_partition_cache();
    reads.set(0);
    let mut out = [0u8; 4];
    for start in [20, 34, 700, 4000, 1150] {
        disc.read_partition(start, &mut out).unwrap();
        assert_eq!(
            out,
            std::array::from_fn(|index| ((start as usize - 20 + index) % 251) as u8)
        );
    }
    assert_eq!(reads.get(), 1);
    disc.read_partition(220_008, &mut out).unwrap();
    assert_eq!(&out[2..], &[0, 0]);
    disc.read_partition(220_020, &mut out).unwrap();
    assert_eq!(out[0], (219_990 % 251) as u8);
    assert_eq!(reads.get(), 3);
}
