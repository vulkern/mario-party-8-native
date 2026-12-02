// SPDX-License-Identifier: GPL-3.0-or-later
//! Default Wii system settings in the on-console SYSCONF file format.

use crate::wii_remote_identity::BT_DINF_LEN;

pub(crate) const SIZE: usize = 0x4000;
pub(crate) const CONSOLE_SETTINGS_SIZE: usize = 0x100;
const NICKNAME: [u8; 22] = [
    0, b'W', 0, b'i', 0, b'i', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3,
];

// Entries whose values are shorter than the wire size are zero-padded.
const SETTINGS: &[(u8, &str, usize, &[u8])] = &[
    (1, "BT.DINF", BT_DINF_LEN, &[]),
    (1, "BT.CDIF", 0x205, &[]),
    (5, "BT.SENS", 4, &[0, 0, 0, 3]),
    (3, "BT.BAR", 1, &[1]),
    (3, "BT.SPKV", 1, &[0x58]),
    (3, "BT.MOT", 1, &[1]),
    (2, "IPL.NIK", 22, &NICKNAME),
    (3, "IPL.LNG", 1, &[1]),
    (3, "IPL.SND", 1, &[1]),
    (1, "IPL.SADR", 0x1008, &[0x6c]),
    (2, "IPL.PC", 0x4a, &[0, 4, 0x14]),
    (5, "IPL.CB", 4, &[]),
    (3, "IPL.AR", 1, &[1]),
    (3, "IPL.SSV", 1, &[1]),
    (7, "IPL.CD", 1, &[]),
    (7, "IPL.CD2", 1, &[]),
    (7, "IPL.EULA", 1, &[1]),
    (3, "IPL.UPT", 1, &[2]),
    (3, "IPL.PGS", 1, &[]),
    (3, "IPL.E60", 1, &[1]),
    (3, "IPL.DH", 1, &[]),
    (5, "IPL.INC", 4, &[0, 0, 0, 8]),
    (5, "IPL.FRC", 4, &[0, 0, 0, 0x28]),
    (2, "IPL.IDL", 2, &[0, 1]),
    (5, "NET.WCFG", 4, &[0, 0, 0, 1]),
    (5, "NET.CTPC", 4, &[]),
    (3, "WWW.RST", 1, &[]),
    (7, "MPLS.MOVIE", 1, &[1]),
];

pub(crate) fn image(bt_dinf: &[u8; BT_DINF_LEN]) -> Box<[u8]> {
    let mut image = vec![0; SIZE].into_boxed_slice();
    image[..4].copy_from_slice(b"SCv0");
    image[4..6].copy_from_slice(&(SETTINGS.len() as u16).to_be_bytes());
    let mut offset = 6 + (SETTINGS.len() + 1) * 2;
    for (index, &(kind, name, size, value)) in SETTINGS.iter().enumerate() {
        let value = if name == "BT.DINF" {
            &bt_dinf[..]
        } else {
            value
        };
        put_offset(&mut image, index, offset);
        image[offset] = kind << 5 | (name.len() as u8 - 1);
        offset += 1;
        image[offset..offset + name.len()].copy_from_slice(name.as_bytes());
        offset += name.len();
        match kind {
            1 => {
                image[offset..offset + 2].copy_from_slice(&((size - 1) as u16).to_be_bytes());
                offset += 2;
            }
            2 => {
                image[offset] = (size - 1) as u8;
                offset += 1;
            }
            _ => {}
        }
        image[offset..offset + value.len()].copy_from_slice(value);
        offset += size;
    }
    put_offset(&mut image, SETTINGS.len(), offset);
    image[SIZE - 4..].copy_from_slice(b"SCed");
    image
}

/// System Menu `setting.txt` image for the disc's region letter.
pub(crate) fn console_settings(region: u8) -> [u8; CONSOLE_SETTINGS_SIZE] {
    let (area, video, game, code) = match region {
        0 | b'E' | b'N' => ("USA", "NTSC", "US", "LU"),
        b'J' | b'W' => ("JPN", "NTSC", "JP", "LJ"),
        b'K' | b'Q' | b'T' => ("KOR", "NTSC", "KR", "LKH"),
        _ => ("EUR", "PAL", "EU", "LEH"),
    };
    let settings = format!(
        "AREA={area}\r\nMODEL=RVL-001({area})\r\nDVD=0\r\nMPCH=0x7FFE\r\nCODE={code}\r\nSERNO=000000000\r\nVIDEO={video}\r\nGAME={game}\r\n"
    );
    let mut bytes = [0; CONSOLE_SETTINGS_SIZE];
    bytes[..settings.len()].copy_from_slice(settings.as_bytes());
    let mut key = 0x73b5_dbfa_u32;
    for byte in &mut bytes {
        *byte ^= key as u8;
        key = key.rotate_left(1);
    }
    bytes
}

fn put_offset(image: &mut [u8], index: usize, offset: usize) {
    let at = 6 + index * 2;
    image[at..at + 2].copy_from_slice(&(offset as u16).to_be_bytes());
}
