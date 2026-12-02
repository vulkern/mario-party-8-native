// SPDX-License-Identifier: GPL-3.0-or-later
//! Decode a texture from a local Wii disc banner.

use std::io::{self, Write};

pub const MAX_OPENING_BYTES: usize = 4 * 1024 * 1024;
pub const MP8_WORDMARK: &str = "arc/timg/pmaripa_baunner_title01.tpl";
const MAX_INFLATED_BYTES: usize = 8 * 1024 * 1024;
const MAX_U8_ENTRIES: usize = 16_384;
const MAX_TPL_SIDE: usize = 1_024;

/// A decoded banner image with top-down, straight-alpha RGBA pixels.
pub struct BannerImage {
    width: usize,
    height: usize,
    rgba: Vec<u8>,
}

impl BannerImage {
    pub fn dimensions(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    pub fn rgba(&self) -> &[u8] {
        &self.rgba
    }

    /// Write a top-down 32-bit BMP with an explicit alpha mask.
    pub fn write_bmp(&self, mut output: impl Write) -> io::Result<()> {
        const DIB_BYTES: usize = 108;
        const PIXEL_OFFSET: usize = 14 + DIB_BYTES;
        let mut header = [0; PIXEL_OFFSET];
        let mut put = |offset: usize, value: u32| {
            header[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        };
        put(2, (PIXEL_OFFSET + self.rgba.len()) as u32);
        put(10, PIXEL_OFFSET as u32);
        put(14, DIB_BYTES as u32);
        put(18, self.width as u32);
        put(22, -(self.height as i32) as u32);
        put(26, 32 << 16 | 1); // Bits per pixel, planes.
        put(30, 3); // BI_BITFIELDS.
        put(34, self.rgba.len() as u32);
        put(54, 0x00ff_0000);
        put(58, 0x0000_ff00);
        put(62, 0x0000_00ff);
        put(66, 0xff00_0000);
        put(70, 0x7352_4742); // LCS_sRGB.
        header[..2].copy_from_slice(b"BM");
        output.write_all(&header)?;
        let mut row = vec![0; self.width * 4];
        for pixels in self.rgba.chunks_exact(row.len()) {
            for (rgba, bgra) in pixels.chunks_exact(4).zip(row.chunks_exact_mut(4)) {
                bgra.copy_from_slice(&[rgba[2], rgba[1], rgba[0], rgba[3]]);
            }
            output.write_all(&row)?;
        }
        Ok(())
    }
}

/// Extract the first RGB5A3 image of a named TPL from the `meta/banner.bin`
/// archive in an extracted `opening.bnr`.
pub fn extract_banner_texture(opening: &[u8], texture_path: &str) -> io::Result<BannerImage> {
    if opening.len() > MAX_OPENING_BYTES || opening.get(0x40..0x44) != Some(b"IMET") {
        return Err(invalid("unsupported opening.bnr IMET header or size"));
    }
    let archive_offset = be_u32(opening, 0x44)?;
    if archive_offset < 0x5c {
        return Err(invalid("invalid opening.bnr archive offset"));
    }
    let outer = opening
        .get(archive_offset..)
        .ok_or_else(|| invalid("missing opening.bnr archive"))?;
    let banner = u8_file(outer, "meta/banner.bin")?;
    if banner.get(..4) != Some(b"IMD5") || be_u32(banner, 4)? != banner.len().saturating_sub(32) {
        return Err(invalid("invalid banner.bin IMD5 header or size"));
    }
    let compressed = banner
        .get(32..)
        .ok_or_else(|| invalid("truncated banner.bin IMD5 header"))?;
    let archive = inflate_lz10(compressed)?;
    decode_tpl(u8_file(&archive, texture_path)?)
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn slice(bytes: &[u8], offset: usize, length: usize) -> io::Result<&[u8]> {
    offset
        .checked_add(length)
        .and_then(|end| bytes.get(offset..end))
        .ok_or_else(|| invalid("truncated Wii banner resource"))
}

fn be_u32(bytes: &[u8], offset: usize) -> io::Result<usize> {
    Ok(u32::from_be_bytes(slice(bytes, offset, 4)?.try_into().unwrap()) as usize)
}

fn be_u16(bytes: &[u8], offset: usize) -> io::Result<u16> {
    Ok(u16::from_be_bytes(
        slice(bytes, offset, 2)?.try_into().unwrap(),
    ))
}

fn u8_file<'a>(bytes: &'a [u8], wanted: &str) -> io::Result<&'a [u8]> {
    if be_u32(bytes, 0)? != 0x55aa_382d {
        return Err(invalid("invalid U8 archive magic"));
    }
    let root = be_u32(bytes, 4)?;
    let header = slice(bytes, root, be_u32(bytes, 8)?)?;
    let data_start = be_u32(bytes, 12)?;
    let count = be_u32(header, 8)?;
    if root < 32
        || root + header.len() > data_start
        || data_start > bytes.len()
        || !(1..=MAX_U8_ENTRIES).contains(&count)
        || be_u32(header, 0)? != 0x0100_0000
        || be_u32(header, 4)? != 0
    {
        return Err(invalid("invalid U8 archive header or root"));
    }
    let nodes = slice(header, 0, count * 12)?;
    let names = &header[nodes.len()..];
    let target: Vec<&[u8]> = wanted.split('/').map(str::as_bytes).collect();
    let mut stack = vec![(0, count, true)];
    let mut found = None;
    for entry in 1..count {
        while stack.last().is_some_and(|&(_, end, _)| entry == end) {
            stack.pop();
        }
        let &(parent, parent_end, matches_parent) = stack.last().unwrap();
        let node = entry * 12;
        let kind = be_u32(nodes, node)?;
        let offset = be_u32(nodes, node + 4)?;
        let size = be_u32(nodes, node + 8)?;
        let name = names
            .get((kind & 0x00ff_ffff)..)
            .and_then(|encoded| encoded.get(..encoded.iter().take(256).position(|&b| b == 0)?))
            .filter(|name| {
                !name.is_empty() && *name != b"." && *name != b".." && !name.contains(&b'/')
            })
            .ok_or_else(|| invalid("invalid U8 entry name"))?;
        let depth = stack.len();
        let matches = matches_parent && target.get(depth - 1) == Some(&name);
        match kind >> 24 {
            1 if offset == parent && entry < size && size <= parent_end => {
                stack.push((entry, size, matches));
            }
            0 if offset >= data_start => {
                let file = slice(bytes, offset, size)?;
                if matches && depth == target.len() && found.replace(file).is_some() {
                    return Err(invalid("duplicate U8 texture path"));
                }
            }
            _ => return Err(invalid("invalid U8 entry bounds or type")),
        }
    }
    found.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no U8 resource {wanted}")))
}

fn inflate_lz10(bytes: &[u8]) -> io::Result<Vec<u8>> {
    if bytes.get(..5) != Some(b"LZ77\x10") {
        return Err(invalid("unsupported banner.bin compression"));
    }
    let [low, mid, high] = *slice(bytes, 5, 3)? else {
        unreachable!()
    };
    let length = u32::from_le_bytes([low, mid, high, 0]) as usize;
    if !(1..=MAX_INFLATED_BYTES).contains(&length) {
        return Err(invalid("invalid banner.bin inflated size"));
    }
    let mut output = Vec::with_capacity(length);
    let mut source = 8;
    while output.len() < length {
        let group = slice(bytes, source, 1)?[0];
        source += 1;
        for bit in (0..8).rev() {
            if output.len() == length {
                break;
            }
            if group & (1 << bit) == 0 {
                output.push(slice(bytes, source, 1)?[0]);
                source += 1;
                continue;
            }
            let [first, second] = *slice(bytes, source, 2)? else {
                unreachable!()
            };
            source += 2;
            let run = usize::from(first >> 4) + 3;
            let distance = usize::from(first & 15) * 256 + usize::from(second) + 1;
            if distance > output.len() || run > length - output.len() {
                return Err(invalid("invalid LZ10 back-reference"));
            }
            for _ in 0..run {
                output.push(output[output.len() - distance]);
            }
        }
    }
    Ok(output)
}

fn decode_tpl(bytes: &[u8]) -> io::Result<BannerImage> {
    if be_u32(bytes, 0)? != 0x0020_af30 {
        return Err(invalid("invalid banner TPL magic"));
    }
    let count = be_u32(bytes, 4)?;
    let table_offset = be_u32(bytes, 8)?;
    if !(1..=MAX_U8_ENTRIES).contains(&count) || table_offset < 12 {
        return Err(invalid("invalid banner TPL image table"));
    }
    let table = slice(bytes, table_offset, count * 8)?;
    let image_offset = be_u32(table, 0)?;
    if image_offset < table_offset + table.len() || be_u32(table, 4)? != 0 {
        return Err(invalid("invalid or paletted banner TPL image"));
    }
    let image = slice(bytes, image_offset, 36)?;
    let height = usize::from(be_u16(image, 0)?);
    let width = usize::from(be_u16(image, 2)?);
    if be_u32(image, 4)? != 5
        || !(1..=MAX_TPL_SIDE).contains(&width)
        || !(1..=MAX_TPL_SIDE).contains(&height)
    {
        return Err(invalid("unsupported banner TPL layout (expected RGB5A3)"));
    }
    let data = be_u32(image, 8)?;
    if data < image_offset + image.len() {
        return Err(invalid("invalid banner TPL data offset"));
    }
    let tiles_per_row = width.div_ceil(4);
    let tiles = slice(bytes, data, tiles_per_row * height.div_ceil(4) * 32)?;
    let mut rgba = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        for x in 0..width {
            let tile = y / 4 * tiles_per_row + x / 4;
            let pixel = y % 4 * 4 + x % 4;
            rgba.extend_from_slice(&rgb5a3(be_u16(tiles, tile * 32 + pixel * 2)?));
        }
    }
    Ok(BannerImage {
        width,
        height,
        rgba,
    })
}

fn rgb5a3(word: u16) -> [u8; 4] {
    if word & 0x8000 != 0 {
        let expand = |shift| {
            let component = ((word >> shift) & 31u16) as u8;
            (component << 3) | (component >> 2)
        };
        [expand(10), expand(5), expand(0), 255]
    } else {
        let expand = |shift| (((word >> shift) & 15u16) as u8) * 17;
        let alpha = (word >> 12) as u8;
        [
            expand(8),
            expand(4),
            expand(0),
            (alpha << 5) | (alpha << 2) | (alpha >> 1),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(bytes: &mut [u8], offset: usize, value: u32) {
        bytes[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
    }

    fn nested_u8(path: &str, payload: &[u8]) -> Vec<u8> {
        let parts: Vec<_> = path.split('/').collect();
        let count = parts.len() + 1;
        let mut archive = vec![0; 32 + count * 12 + 1];
        put(&mut archive, 0, 0x55aa_382d);
        put(&mut archive, 4, 32);
        put(&mut archive, 32, 0x0100_0000);
        put(&mut archive, 40, count as u32);
        let names_offset = 32 + count * 12;
        for (index, part) in parts.iter().enumerate() {
            let node = 32 + (index + 1) * 12;
            let name = (archive.len() - names_offset) as u32;
            archive.extend_from_slice(part.as_bytes());
            archive.push(0);
            if index + 1 < parts.len() {
                put(&mut archive, node, 0x0100_0000 | name);
                put(&mut archive, node + 4, index as u32);
                put(&mut archive, node + 8, count as u32);
            } else {
                let offset = archive.len() as u32;
                put(&mut archive, node, name);
                put(&mut archive, node + 4, offset);
                put(&mut archive, node + 8, payload.len() as u32);
            }
        }
        let data_offset = archive.len() as u32;
        put(&mut archive, 8, data_offset - 32);
        put(&mut archive, 12, data_offset);
        archive.extend_from_slice(payload);
        archive
    }

    #[test]
    fn extracts_nested_texels_without_padding_and_preserves_bmp_alpha() {
        let mut tpl = vec![0; 56 + 2 * 32];
        put(&mut tpl, 0, 0x0020_af30);
        put(&mut tpl, 4, 1);
        put(&mut tpl, 8, 12);
        put(&mut tpl, 12, 20);
        put(&mut tpl, 20, (2 << 16) | 5); // Height 2, width 5 in two 4×4 tiles.
        put(&mut tpl, 24, 5); // RGB5A3.
        put(&mut tpl, 28, 56);
        tpl[56..58].copy_from_slice(&0xfc1fu16.to_be_bytes());
        tpl[64..66].copy_from_slice(&0x20f0u16.to_be_bytes());
        tpl[88..90].copy_from_slice(&0x000fu16.to_be_bytes());
        let inner = nested_u8(MP8_WORDMARK, &tpl);
        let mut imd5 = vec![0; 32];
        imd5[..4].copy_from_slice(b"IMD5");
        imd5.extend_from_slice(b"LZ77\x10");
        imd5.extend_from_slice(&(inner.len() as u32).to_le_bytes()[..3]);
        for group in inner.chunks(8) {
            imd5.push(0);
            imd5.extend_from_slice(group);
        }
        let compressed = (imd5.len() - 32) as u32;
        put(&mut imd5, 4, compressed);
        let mut opening = vec![0; 0x600];
        opening[0x40..0x44].copy_from_slice(b"IMET");
        put(&mut opening, 0x44, 0x600);
        opening.extend_from_slice(&nested_u8("meta/banner.bin", &imd5));

        let image = extract_banner_texture(&opening, MP8_WORDMARK).unwrap();
        assert_eq!(image.dimensions(), (5, 2));
        assert_eq!(&image.rgba()[..4], &[255, 0, 255, 255]);
        assert_eq!(&image.rgba()[16..24], &[0, 0, 255, 0, 0, 255, 0, 73]);
        let mut bmp = Vec::new();
        image.write_bmp(&mut bmp).unwrap();
        assert_eq!(&bmp[22..26], &(-2i32).to_le_bytes());
        assert_eq!(&bmp[66..70], &0xff00_0000u32.to_le_bytes());
        assert_eq!(bmp.len(), 162);
        assert_eq!(&bmp[138..146], &[255, 0, 0, 0, 0, 255, 0, 73]);

        assert_eq!(
            extract_banner_texture(&opening, "arc/timg/missing.tpl")
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::NotFound
        );
        opening.pop();
        assert!(extract_banner_texture(&opening, MP8_WORDMARK).is_err());
    }

    #[test]
    fn lz10_checks_back_references_and_exact_output_size() {
        // One literal plus a four-byte overlapping reference to that literal.
        let encoded = b"LZ77\x10\x05\x00\x00\x40A\x10\x00";
        assert_eq!(inflate_lz10(encoded).unwrap(), b"AAAAA");
        assert!(inflate_lz10(&encoded[..11]).is_err());
        let mut bad_distance = *encoded;
        bad_distance[11] = 1;
        assert!(inflate_lz10(&bad_distance).is_err());
        let mut bad_size = *encoded;
        bad_size[5] = 4;
        assert!(inflate_lz10(&bad_size).is_err());
    }
}
