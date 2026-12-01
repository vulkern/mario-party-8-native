// SPDX-License-Identifier: GPL-3.0-or-later
use mp8_disc::loader::{
    DISC_HEADER, DiscBoot, Dol, FirmwareMemory, ProgramMemory, initialize_firmware,
};
use mp8_disc::settings::{list, parse};
use std::collections::BTreeMap;

fn put(data: &mut [u8], offset: usize, value: u32) {
    data[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
}

#[derive(Default)]
struct Memory {
    ram: BTreeMap<u32, u8>,
    words: BTreeMap<u32, u32>,
    hardware: Vec<(u32, u32, u32)>,
    region: Option<u8>,
    revisions: u32,
}

impl ProgramMemory for Memory {
    fn zero(&mut self, address: u32, bytes: u32) {
        for offset in 0..bytes {
            self.ram.insert(address + offset, 0);
        }
    }

    fn copy(&mut self, address: u32, data: &[u8]) {
        for (offset, &byte) in data.iter().enumerate() {
            self.ram.insert(address + offset as u32, byte);
        }
    }
}

impl FirmwareMemory for Memory {
    fn copy(&mut self, address: u32, data: &[u8]) {
        ProgramMemory::copy(self, address, data);
    }

    fn word(&mut self, address: u32, value: u32) {
        self.words.insert(address, value);
    }

    fn hardware(&mut self, address: u32, value: u32, bytes: u32) {
        self.hardware.push((address, value, bytes));
    }

    fn settings_raw(&mut self, out: &mut [u8; 0x100]) -> bool {
        out[0] = 0x42;
        true
    }

    fn pal_video(&mut self, region: u8) -> bool {
        self.region = Some(region);
        region == b'P'
    }

    fn ios_revision(&mut self) -> u32 {
        self.revisions += 1;
        0x1234
    }
}

#[test]
fn dol_zeros_bss_then_loads_sections_including_mem2() {
    let mut image = [0; 0x140];
    for (offset, value) in [
        (0, 0x100),
        (4, 0x120),
        (0x48, 0x80004002),
        (0x4c, 0x90002000),
        (0x90, 4),
        (0x94, 2),
        (0xd8, 0x80004000),
        (0xdc, 8),
        (0xe0, 0x80004002),
    ] {
        put(&mut image, offset, value);
    }
    image[0x100..0x104].copy_from_slice(b"code");
    image[0x120..0x122].copy_from_slice(b"m2");
    let dol = Dol::parse(&image).unwrap();
    assert_eq!(dol.entry(), 0x80004002);
    assert_eq!(dol.program().len(), 0x122);
    let mut machine = mp8_disc::machine::BootMachine::default();
    assert!(machine.ram.write(0xc0004000, 4, u32::MAX));
    dol.load(&mut machine.ram);
    assert_eq!(machine.ram.read(0xc0004000, 4), Some(0x0000636f));
    assert_eq!(machine.ram.read(0xd0002000, 2), Some(0x6d32));
    assert!(machine.ram.write(0xe0000000, 1, 0xfe));
    assert_eq!(machine.ram.read(0x20000000, 4), Some(0xfe000000));
    assert!(!machine.ram.write(0x817ffffe, 4, u32::MAX));
    assert_eq!(machine.ram.read(0x817ffffe, 2), Some(0));
    assert_eq!(machine.ram.read(0xcc000000, 4), None);
    assert!(machine.ram.write_wide(0x90002001, 8, 0x0123_4567_89ab_cdef));
    assert_eq!(
        machine.ram.read_wide(0xd0002001, 8),
        Some(0x0123_4567_89ab_cdef)
    );
    assert!(machine.ram.write(0x817ffffc, 4, 0x0123_4567));
    assert!(!machine.ram.write_wide(0x817ffffc, 8, u64::MAX));
    assert_eq!(machine.ram.read(0x817ffffc, 4), Some(0x0123_4567));
    assert_eq!(machine.read_spr(920), Some(0));
    assert!(machine.write_spr(920, 0x80000000));
    assert_eq!(machine.read_spr(920), Some(0x80000000));
    assert!(!machine.write_spr(921, 0));
    assert_eq!(machine.read_spr(921), None);
    assert!(machine.write_spr(1008, 0x8800));
    assert_eq!(machine.read_spr(1008), Some(0x8800));
    assert!(machine.write_spr(1011, 0x8200_0000));
    assert_eq!(machine.read_spr(1011), Some(0x8200_0000));
    assert_eq!(machine.read_spr(1008), Some(0x8800));
    assert_eq!(machine.read_spr(1017), Some(0));
    assert!(machine.write_spr(1017, 0x0020_0001));
    assert_eq!(machine.read_spr(1017), Some(0x0020_0000));
    assert!(machine.write_spr(1017, 0x8000_0000));
    assert_eq!(machine.read_spr(1017), Some(0x8000_0000));
    assert!(machine.write_spr(542, 0xe00001fe));
    assert!(machine.write_spr(543, 0xe0000002));
    assert_eq!(machine.read_spr(542), Some(0xe00001fe));
    assert_eq!(machine.read_spr(543), Some(0xe0000002));
    assert_eq!(machine.read_spr(575), Some(0));
    assert!(machine.write_spr(575, 0x1000_0002));
    assert_eq!(machine.read_spr(575), Some(0x1000_0002));
    assert_eq!(machine.read_spr(543), Some(0xe0000002));
    assert_eq!(machine.read_spr(544), None);
    assert!(!machine.write_spr(559, 1));
    for offset in [0, 1, 2, 4, 5, 6] {
        let value = 0x8000_0000 | u32::from(offset);
        assert!(machine.write_spr(952 + offset, value));
        assert_eq!(machine.read_spr(952 + offset), Some(value));
        assert_eq!(machine.read_spr(936 + offset), Some(value));
        assert!(!machine.write_spr(936 + offset, 0));
    }
    assert!(machine.write_spr(912, 7));
    assert!(machine.write_spr(919, 5));
    assert_eq!(machine.read_spr(912), Some(7));
    assert_eq!(machine.read_spr(913), Some(0));
    assert_eq!(machine.read_spr(919), Some(5));

    assert!(!machine.zero_cache_block(0xe0000001, true));
    assert_eq!(machine.ram.read(0xe0000000, 1), Some(0xfe));
    assert!(machine.write_spr(920, 0x10000000));
    assert!(!machine.zero_cache_block(0x80000001, true));
    assert!(machine.ram.write(0xe0000020, 1, 0x12));
    assert!(machine.zero_cache_block(0xe000001f, true));
    assert_eq!(machine.ram.read(0xe0000000, 4), Some(0));
    assert_eq!(machine.ram.read(0xe0000020, 1), Some(0x12));

    let mut memory = Memory::default();
    dol.load(&mut memory);
    let mem1: Vec<_> = (0x80004000..0x80004008)
        .map(|address| memory.ram[&address])
        .collect();
    assert_eq!(mem1, b"\0\0code\0\0");
    assert_eq!(memory.ram[&0x90002000], b'm');
    assert_eq!(memory.ram[&0x90002001], b'2');

    assert!(Dol::parse(&image[..0xff]).is_err());
    assert!(Dol::parse(&image[..0x121]).is_err());
    put(&mut image, 0x4c, 0x93ffffff);
    assert!(Dol::parse(&image).is_err());
    put(&mut image, 4, u32::MAX);
    assert!(Dol::program_bytes(&image).is_err());
}

#[test]
fn firmware_sets_aligned_arena_and_video_state_for_ios_families() {
    let mut header = [0; DISC_HEADER];
    put(&mut header, 0x420, 0x80000010);
    put(&mut header, 0x424, 0x40000000);
    put(&mut header, 0x428, 7);
    let layout = DiscBoot::from_header(&header).unwrap();
    assert_eq!(layout.program_offset, 0x2_0000_0040);
    assert_eq!(layout.table_offset, 0x1_0000_0000);
    assert_eq!(layout.table_bytes, 28);
    let table = [0x33; 28];
    for (ios, mem2_end, region) in [
        (9, 0x93400000, b'P'),
        (28, 0x93800000, b'E'),
        (53, 0x93600000, b'J'),
    ] {
        header[3] = region;
        let mut memory = Memory::default();
        initialize_firmware(&mut memory, &header, &table, ios).unwrap();
        assert_eq!(memory.region, Some(region));
        assert_eq!(memory.ram[&0x80003183], region);
        assert_eq!(memory.ram[&0x80003800], 0x42);
        assert_eq!(memory.words[&0x80000034], 0x817fec40);
        assert_eq!(memory.ram[&0x817fec40], 0x33);
        assert_eq!(memory.words[&0x80003120], mem2_end);
        assert_eq!(memory.words[&0x80003128], mem2_end - 0x20000);
        assert_eq!(memory.words[&0x80003130], mem2_end - 0x20000);
        assert_eq!(memory.words[&0x80003140], (ios << 16) | 0x1234);
        assert_eq!(memory.words[&0x80003188], (ios << 16) | 0x1234);
        assert_eq!(
            memory.words.get(&0x8000314c).copied(),
            (ios >= 28).then_some(mem2_end + 0x20000)
        );
        assert_eq!(memory.revisions, 2);
        assert_eq!(memory.words[&0x800000cc], u32::from(region == b'P'));
        assert_eq!(memory.hardware.len(), if region == b'P' { 3 } else { 0 });
    }
    put(&mut header, 0x428, u32::MAX);
    assert!(DiscBoot::from_header(&header).is_err());
}

#[test]
fn settings_preserve_byte_values_comments_and_the_first_error_line() {
    let mut seen = Vec::new();
    let input = b" root = 1\r\n [ player1 ] # notes\r\n pointer = mouse\r\n path = rom=\xff\r\n";
    parse(input, |section, key, value| {
        seen.push((section.to_vec(), key.to_vec(), value.to_vec()));
        true
    })
    .unwrap();
    assert_eq!(
        seen,
        vec![
            (b"".to_vec(), b"root".to_vec(), b"1".to_vec()),
            (b"player1".to_vec(), b"pointer".to_vec(), b"mouse".to_vec()),
            (b"player1".to_vec(), b"path".to_vec(), b"rom=\xff".to_vec()),
        ]
    );
    assert_eq!(
        parse(b"# comment\n[valid]\n[bad] trailer", |_, _, _| true)
            .unwrap_err()
            .line,
        3
    );
    assert_eq!(parse(b"\nkey = nope", |_, _, _| false).unwrap_err().line, 2);
    assert!(parse(&[b' '; 511], |_, _, _| true).is_ok());
    assert!(parse(&[b' '; 512], |_, _, _| true).is_err());
    let values: Vec<_> = list(b", 0 , , two ,,").collect();
    assert_eq!(values, [&b"0"[..], &b"two"[..]]);
    assert_eq!(list(&[b'x'; 40]).next().unwrap().len(), 31);
}
