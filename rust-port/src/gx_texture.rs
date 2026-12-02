// SPDX-License-Identifier: GPL-3.0-or-later
//! Read-only sampling of tiled, unpaletted textures from a RAM-backed GX unit.
//!
//! The tiled layout and sampler conventions are documented by Dolphin's
//! [texel decoder](https://github.com/dolphin-emu/dolphin/blob/master/Source/Core/VideoCommon/TextureDecoder_Common.cpp)
//! and [software sampler](https://github.com/dolphin-emu/dolphin/blob/master/Source/Core/VideoBackends/Software/TextureSampler.cpp).

use std::fmt;

use crate::memory::WiiRam;

const PLANE_BYTES: usize = 32;
const MAG_LINEAR: u32 = 1 << 4;
const MIN_LINEAR: u32 = 1 << 7;
const UNSUPPORTED_FILTER: u32 = (3 << 5) | (3 << 19);
const TLUT_ADDRESS_MASK: u32 = (1 << 10) - 1;
const TLUT_BANK_BYTES: usize = 512;
const TLUT_LINE_BYTES: usize = 32;

/// The GX palette memory populated by BP writes to LOADTLUT1.
/// The backing store expands only when a command writes to a new range.
#[derive(Default)]
pub struct GxTlut {
    bytes: Vec<u8>,
    loaded_lines: Vec<bool>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GxTlutLoadError {
    pub address: u32,
    pub bytes: usize,
}

impl fmt::Display for GxTlutLoadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "GX TLUT load of {} bytes at {:#010x} extends outside mapped RAM",
            self.bytes, self.address
        )
    }
}

impl std::error::Error for GxTlutLoadError {}

impl GxTlut {
    /// Snapshot guest RAM on each LOADTLUT1 write, using the current LOADTLUT0 value.
    /// Register layout and transfer units follow Dolphin's `BPMEM_LOADTLUT1` implementation.
    pub fn load(&mut self, src_bp: u32, dst_bp: u32, ram: &WiiRam) -> Result<(), GxTlutLoadError> {
        let lines = ((dst_bp >> 10) & 0x7ff) as usize;
        if lines == 0 {
            return Ok(());
        }
        let bytes = lines * TLUT_LINE_BYTES;
        let address = (src_bp & 0x00ff_ffff) << 5;
        let snapshot = ram
            .read_bytes(address, bytes)
            .ok_or(GxTlutLoadError { address, bytes })?;
        let start = (dst_bp & TLUT_ADDRESS_MASK) as usize * TLUT_BANK_BYTES;
        let end = start + bytes;
        if end > self.bytes.len() {
            self.bytes.resize(end, 0);
            self.loaded_lines.resize(end / TLUT_LINE_BYTES, false);
        }
        self.bytes[start..end].copy_from_slice(snapshot);
        self.loaded_lines[start / TLUT_LINE_BYTES..end / TLUT_LINE_BYTES].fill(true);
        Ok(())
    }

    /// Return a palette range only once all its lines are initialized by a load.
    /// `set_tlut_bp` provides the 512-byte bank offset used by the texture unit.
    pub fn palette_bytes(&self, set_tlut_bp: u32, bytes: usize) -> Option<&[u8]> {
        let start = (set_tlut_bp & TLUT_ADDRESS_MASK) as usize * TLUT_BANK_BYTES;
        let end = start.checked_add(bytes)?;
        let lines = self
            .loaded_lines
            .get(start / TLUT_LINE_BYTES..end.div_ceil(TLUT_LINE_BYTES))?;
        lines
            .iter()
            .all(|loaded| *loaded)
            .then(|| &self.bytes[start..end])
    }
}

#[derive(Clone, Copy)]
enum TextureFormat {
    I4,
    I8,
    Rgb565,
    Rgb5A3,
    Rgba8,
    Cmpr,
}

impl TextureFormat {
    fn from_bp(format: u8) -> Result<Self, GxTextureError> {
        match format {
            0 => Ok(Self::I4),
            1 => Ok(Self::I8),
            4 => Ok(Self::Rgb565),
            5 => Ok(Self::Rgb5A3),
            6 => Ok(Self::Rgba8),
            14 => Ok(Self::Cmpr),
            _ => Err(GxTextureError::Format(format)),
        }
    }

    // Log2 width, log2 height and byte length of a complete tile.
    fn tile_layout(self) -> (usize, usize, usize) {
        match self {
            Self::I4 | Self::Cmpr => (3, 3, 32),
            Self::I8 => (3, 2, 32),
            Self::Rgb565 | Self::Rgb5A3 => (2, 2, 32),
            Self::Rgba8 => (2, 2, 64),
        }
    }

    fn decode(self, tile: &[u8], index: usize) -> [u8; 4] {
        match self {
            Self::I4 => {
                let shift = 4 * (1 - index % 2);
                let intensity = ((tile[index / 2] >> shift) & 15) * 17;
                [intensity; 4]
            }
            Self::I8 => [tile[index]; 4],
            Self::Rgb565 | Self::Rgb5A3 => {
                let word = u16::from_be_bytes([tile[2 * index], tile[2 * index + 1]]);
                if matches!(self, Self::Rgb565) {
                    rgb565(word)
                } else if word & 0x8000 != 0 {
                    [
                        expand_5((word >> 10) & 31),
                        expand_5((word >> 5) & 31),
                        expand_5(word & 31),
                        255,
                    ]
                } else {
                    let nibble = |shift: usize| (((word >> shift) & 15) * 17) as u8;
                    let alpha = (word >> 12) as u8;
                    [
                        nibble(8),
                        nibble(4),
                        nibble(0),
                        (alpha << 5) | (alpha << 2) | (alpha >> 1),
                    ]
                }
            }
            Self::Rgba8 => {
                let ar = index * 2;
                let gb = ar + PLANE_BYTES;
                [tile[ar + 1], tile[gb], tile[gb + 1], tile[ar]]
            }
            Self::Cmpr => decode_cmpr(tile, index),
        }
    }
}

fn expand_5(value: u16) -> u8 {
    ((value << 3) | (value >> 2)) as u8
}

fn rgb565(word: u16) -> [u8; 4] {
    let green = (word >> 5) & 63;
    [
        expand_5(word >> 11),
        ((green << 2) | (green >> 4)) as u8,
        expand_5(word & 31),
        255,
    ]
}

fn decode_cmpr(tile: &[u8], index: usize) -> [u8; 4] {
    let x = index & 7;
    let y = index >> 3;
    // Each 8×8 tile contains four 4×4 blocks in row order.
    let block = ((y >> 2) * 2 + (x >> 2)) * 8;
    let first = u16::from_be_bytes([tile[block], tile[block + 1]]);
    let second = u16::from_be_bytes([tile[block + 2], tile[block + 3]]);
    let row = tile[block + 4 + (y & 3)];
    let selector = (row >> (6 - 2 * (x & 3))) & 3;
    if selector < 2 {
        return rgb565(if selector == 0 { first } else { second });
    }
    let a = rgb565(first);
    let b = rgb565(second);
    if first > second {
        let (heavy, light) = if selector == 2 { (a, b) } else { (b, a) };
        return std::array::from_fn(|i| {
            ((5 * u16::from(heavy[i]) + 3 * u16::from(light[i])) >> 3) as u8
        });
    }

    // In three-color mode the transparent index retains the same RGB
    // midpoint as index two. Signed division rounds an odd midpoint toward
    // the first endpoint, matching Dolphin's software texel decoder.
    let average = |i: usize| {
        let start = i16::from(a[i]);
        (start + (i16::from(b[i]) - start) / 2) as u8
    };
    [
        average(0),
        average(1),
        average(2),
        if selector == 2 { 255 } else { 0 },
    ]
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GxTextureError {
    TextureUnit(u8),
    Format(u8),
    WrapMode,
    Filter,
    ManualTextureMemory,
    UnmappedImage { address: u32, bytes: usize },
}

impl GxTextureError {
    pub const fn message(self) -> &'static str {
        match self {
            Self::TextureUnit(_) => "GX texture unit exceeds BP range",
            Self::Format(_) => "unsupported GX texture format",
            Self::WrapMode => "GX texture sampler requires clamp on both axes",
            Self::Filter => {
                "GX texture sampler requires matching min/mag filters without mipmaps or anisotropy"
            }
            Self::ManualTextureMemory => "GX texture sampler requires a RAM-backed texture",
            Self::UnmappedImage { .. } => "GX texture image extends outside mapped RAM",
        }
    }
}

impl fmt::Display for GxTextureError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message())?;
        match *self {
            Self::TextureUnit(unit) => write!(formatter, " (unit {unit})"),
            Self::Format(format) => write!(formatter, " (format {format:#x})"),
            Self::UnmappedImage { address, bytes } => {
                write!(formatter, " ({bytes} bytes at {address:#010x})")
            }
            _ => Ok(()),
        }
    }
}

impl std::error::Error for GxTextureError {}

/// A level-zero texture view, including the final padded tile on each axis.
/// The RAM borrow covers the draw, so its image cannot change while sampling.
pub struct GxTexture<'a> {
    bytes: &'a [u8],
    format: TextureFormat,
    linear: bool,
    width: usize,
    height: usize,
    tiles_per_row: usize,
    tile_x_shift: usize,
    tile_y_shift: usize,
    tile_bytes: usize,
}

/// The name originally used when the sampler supported only RGBA8.
pub type GxRgba8Texture<'a> = GxTexture<'a>;

impl<'a> GxTexture<'a> {
    /// Validate the unit's complete base image before accessing any texels.
    pub fn from_bp(bp: &[u32; 256], unit: u8, ram: &'a WiiRam) -> Result<Self, GxTextureError> {
        if unit >= 8 {
            return Err(GxTextureError::TextureUnit(unit));
        }
        let unit_offset = usize::from(unit & 3) + if unit < 4 { 0 } else { 0x20 };
        let mode = bp[0x80 + unit_offset];
        if mode & 0x0f != 0 {
            return Err(GxTextureError::WrapMode);
        }
        let linear = mode & MAG_LINEAR != 0;
        // Matching filters avoid a minification/magnification decision when sampling level zero.
        if mode & UNSUPPORTED_FILTER != 0 || linear != (mode & MIN_LINEAR != 0) {
            return Err(GxTextureError::Filter);
        }
        if bp[0x8c + unit_offset] & (1 << 21) != 0 {
            return Err(GxTextureError::ManualTextureMemory);
        }
        let image = bp[0x88 + unit_offset];
        let format = TextureFormat::from_bp(((image >> 20) & 15) as u8)?;
        let (tile_x_shift, tile_y_shift, tile_bytes) = format.tile_layout();
        let width = (image & 0x3ff) as usize + 1;
        let height = ((image >> 10) & 0x3ff) as usize + 1;
        let tiles_per_row = width.div_ceil(1 << tile_x_shift);
        let byte_count = tiles_per_row * height.div_ceil(1 << tile_y_shift) * tile_bytes;
        let address = (bp[0x94 + unit_offset] & 0x00ff_ffff) << 5;
        let bytes = ram
            .read_bytes(address, byte_count)
            .ok_or(GxTextureError::UnmappedImage {
                address,
                bytes: byte_count,
            })?;
        Ok(Self {
            bytes,
            format,
            linear,
            width,
            height,
            tiles_per_row,
            tile_x_shift,
            tile_y_shift,
            tile_bytes,
        })
    }

    /// Sample scaled GX texture coordinates with seven fractional bits using the BP filter.
    pub fn sample(&self, s: i32, t: i32) -> [u8; 4] {
        if !self.linear {
            return self.sample_nearest(s, t);
        }

        // Linear filtering measures its weights from the centers of the texels.
        let s = i64::from(s) - 64;
        let t = i64::from(t) - 64;
        let left = (s >> 7) as i32;
        let top = (t >> 7) as i32;
        let s_weight = (s & 127) as u32;
        let t_weight = (t & 127) as u32;
        let top_left = self.texel(left, top);
        let top_right = self.texel(left + 1, top);
        let bottom_left = self.texel(left, top + 1);
        let bottom_right = self.texel(left + 1, top + 1);
        std::array::from_fn(|channel| {
            let top = u32::from(top_left[channel]) * (128 - s_weight)
                + u32::from(top_right[channel]) * s_weight;
            let bottom = u32::from(bottom_left[channel]) * (128 - s_weight)
                + u32::from(bottom_right[channel]) * s_weight;
            ((top * (128 - t_weight) + bottom * t_weight) >> 14) as u8
        })
    }

    /// Explicit nearest sampling of scaled GX texture coordinates with seven fractional bits.
    pub fn sample_nearest(&self, s: i32, t: i32) -> [u8; 4] {
        self.texel(s >> 7, t >> 7)
    }

    fn texel(&self, x: i32, y: i32) -> [u8; 4] {
        let x = x.clamp(0, self.width as i32 - 1) as usize;
        let y = y.clamp(0, self.height as i32 - 1) as usize;
        let tile = (y >> self.tile_y_shift) * self.tiles_per_row + (x >> self.tile_x_shift);
        let in_tile_x = x & ((1 << self.tile_x_shift) - 1);
        let in_tile_y = y & ((1 << self.tile_y_shift) - 1);
        let texel = (in_tile_y << self.tile_x_shift) | in_tile_x;
        let start = tile * self.tile_bytes;
        self.format
            .decode(&self.bytes[start..start + self.tile_bytes], texel)
    }
}

/// The regular TEX0 generator, with a nonprojective ST result and optional Q-preserving post matrix.
pub(crate) struct GxTexCoord0 {
    post: Option<[[f64; 4]; 2]>,
    scale: [f64; 2],
}

impl GxTexCoord0 {
    pub(crate) fn from_state(bp: &[u32; 256], xf: &[u32]) -> Result<Self, &'static str> {
        if xf.len() <= 0x1050 {
            return Err("incomplete GX texture transform state");
        }
        if bp[0] & 15 != 1 || xf[0x103f] & 15 != 1 {
            return Err("GX software requires one TEX0 coordinate generator");
        }
        if xf[0x1040] & 0xff6 != (5 << 7) {
            return Err("GX software requires a regular TEX0 ST/AB11 generator");
        }
        if (bp[0x30] | bp[0x31]) & (3 << 16) != 0 {
            return Err("GX software TEX0 range bias or cylindrical wrap");
        }
        let post = if xf[0x1012] & 1 != 0 {
            let info = xf[0x1050];
            let row = (info & 63) as usize;
            if info & (1 << 8) != 0 || row > 61 {
                return Err("GX software TEX0 post matrix normalization or range");
            }
            let first = 0x500 + row * 4;
            let [a, b, q] = matrix_rows(xf, first);
            if q[0] != 0.0 || q[1] != 0.0 || q[2] + q[3] != 1.0 {
                return Err("GX software TEX0 post matrix must preserve Q=1");
            }
            Some([a, b])
        } else {
            None
        };
        Ok(Self {
            post,
            scale: [bp[0x30], bp[0x31]].map(|value| f64::from((value & 0xffff) + 1)),
        })
    }

    pub(crate) fn transform(
        &self,
        coordinates: [f32; 2],
        matrix: u8,
        xf: &[u32],
    ) -> Result<[f64; 2], &'static str> {
        if matrix > 62 {
            return Err("GX software TEX0 matrix crosses XF position memory");
        }
        let first = usize::from(matrix) * 4;
        let coordinates = coordinates.map(f64::from);
        let apply = |[a, b]: [[f64; 4]; 2], [s, t]: [f64; 2]| {
            [a, b].map(|row| row[0] * s + row[1] * t + row[2] + row[3])
        };
        let uv = apply(matrix_rows(xf, first), coordinates);
        let uv = self.post.map_or(uv, |post| apply(post, uv));
        let uv = [uv[0] * self.scale[0], uv[1] * self.scale[1]];
        if !uv
            .iter()
            .all(|coordinate| (-65536.0..65536.0).contains(coordinate))
        {
            return Err("GX software TEX0 coordinate outside the signed 17.7 range");
        }
        Ok(uv)
    }
}

fn matrix_rows<const N: usize>(xf: &[u32], first: usize) -> [[f64; 4]; N] {
    std::array::from_fn(|row| {
        std::array::from_fn(|column| f64::from(f32::from_bits(xf[first + row * 4 + column])))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADDRESS: u32 = 0x2000;

    #[test]
    fn tlut_load_snapshots_ram_and_repeated_commands_refresh_the_same_bank() {
        let mut ram = WiiRam::default();
        let source = 0x1000_2000;
        let bank = 0x220;
        let select = bank | (1 << 10); // SetTLUT selects the same bank with RGB565 entries.
        let dest = bank | (6 << 10);
        let mut tlut = GxTlut::default();
        assert!(tlut.palette_bytes(select, 176).is_none());
        ram.dma_bytes(source, 192).unwrap().fill(0xb4);
        tlut.load(source >> 5, dest, &ram).unwrap();
        ram.dma_bytes(source, 192).unwrap().fill(0x28);
        // The PAL demoboot CI8 texture needs 88 entries, or six loaded lines.
        assert_eq!(tlut.palette_bytes(select, 176), Some(&[0xb4; 176][..]));
        assert!(tlut.palette_bytes(select, 193).is_none());
        assert!(tlut.palette_bytes(bank - 1, 32).is_none());

        tlut.load(source >> 5, dest, &ram).unwrap();
        assert_eq!(tlut.palette_bytes(select, 176), Some(&[0x28; 176][..]));
    }

    #[test]
    fn tlut_load_tracks_overlaps_and_keeps_valid_data_after_unmapped_transfers() {
        let mut ram = WiiRam::default();
        ram.dma_bytes(ADDRESS, 544).unwrap().fill(0x71);
        let mut tlut = GxTlut::default();
        let bank = 9;
        tlut.load(ADDRESS >> 5, bank | (17 << 10), &ram).unwrap();
        assert_eq!(tlut.palette_bytes(bank + 1, 32), Some(&[0x71; 32][..]));

        ram.dma_bytes(ADDRESS, 32).unwrap().fill(0x8e);
        tlut.load(ADDRESS >> 5, (bank + 1) | (1 << 10), &ram)
            .unwrap();
        let combined = tlut.palette_bytes(bank, 544).unwrap();
        assert_eq!(&combined[..512], &[0x71; 512]);
        assert_eq!(&combined[512..], &[0x8e; 32]);

        let edge = 0x017f_ffe0;
        assert_eq!(
            tlut.load(edge >> 5, (bank + 1) | (2 << 10), &ram),
            Err(GxTlutLoadError {
                address: edge,
                bytes: 64,
            })
        );
        tlut.load(0x00ff_ffff, bank + 1, &ram).unwrap();
        assert_eq!(tlut.palette_bytes(bank + 1, 32), Some(&[0x8e; 32][..]));
        assert!(tlut.palette_bytes(bank + 1, 33).is_none());
        assert!(tlut.palette_bytes(bank, usize::MAX).is_none());
    }

    #[test]
    fn decodes_i4_and_i8_with_their_distinct_tile_heights() {
        let mut ram = WiiRam::default();
        let bytes = ram.dma_bytes(ADDRESS, 128).unwrap();
        bytes.fill(0xee);
        for (offset, byte) in [
            (0, 0x2d),
            (1, 55),
            (4, 0xba),
            (8, 91),
            (32, 0x34),
            (64, 0x78),
            (96, 0x6f),
        ] {
            bytes[offset] = byte;
        }
        let mut bp = [0; 256];
        bp[0x94] = ADDRESS >> 5;
        for (format, height, expected) in [
            (0, 9, [34, 221, 187, 51, 119, 102]),
            (1, 5, [45, 55, 91, 52, 120, 111]),
        ] {
            bp[0x88] = (format << 20) | ((height - 1) << 10) | 8;
            let texture = GxTexture::from_bp(&bp, 0, &ram).unwrap();
            let coords = [
                (0, 0),
                (1, 0),
                (0, 1),
                (8, 0),
                (0, height - 1),
                (8, height - 1),
            ];
            for ((x, y), gray) in coords.into_iter().zip(expected) {
                assert_eq!(texture.sample_nearest(x << 7, (y << 7) as i32), [gray; 4]);
            }
        }
    }

    #[test]
    fn decodes_big_endian_rgb565_and_both_rgb5a3_layouts() {
        let mut ram = WiiRam::default();
        let bytes = ram.dma_bytes(ADDRESS, 64).unwrap();
        bytes[..2].copy_from_slice(&[0x6c, 0xe3]);
        bytes[2..4].copy_from_slice(&[0xe4, 0xa9]);
        bytes[32..34].copy_from_slice(&[0x5a, 0x3c]); // First pixel of the second 4×4 tile.
        let mut bp = [0; 256];
        bp[0x94] = ADDRESS >> 5;
        bp[0x88] = (4 << 20) | 4;
        let texture = GxTexture::from_bp(&bp, 0, &ram).unwrap();
        assert_eq!(texture.sample_nearest(0, 0), [107, 158, 24, 255]);

        bp[0x88] = (5 << 20) | 4;
        let texture = GxTexture::from_bp(&bp, 0, &ram).unwrap();
        assert_eq!(texture.sample_nearest(128, 0), [206, 41, 74, 255]);
        assert_eq!(texture.sample_nearest(4 << 7, 0), [170, 51, 204, 182]);
    }

    #[test]
    fn filters_rgb5a3_at_texel_centers_with_integer_rgba_weights_and_edge_clamp() {
        let mut ram = WiiRam::default();
        let bytes = ram.dma_bytes(ADDRESS, 32).unwrap();
        bytes.fill(0x33);
        for (offset, pixel) in [(0, 0xfc00_u16), (2, 0x83e0), (8, 0x801f), (10, 0x0fff)] {
            bytes[offset..offset + 2].copy_from_slice(&pixel.to_be_bytes());
        }
        let mut bp = [0; 256];
        bp[0x88] = (5 << 20) | (1 << 10) | 1;
        bp[0x94] = ADDRESS >> 5;
        let nearest = GxTexture::from_bp(&bp, 0, &ram).unwrap();
        assert_eq!(nearest.sample(128, 64), [0, 255, 0, 255]);

        bp[0x80] = MAG_LINEAR | MIN_LINEAR;
        let linear = GxTexture::from_bp(&bp, 0, &ram).unwrap();
        for (s, t, expected) in [
            (64, 64, [255, 0, 0, 255]),
            (96, 64, [191, 63, 0, 255]),
            (128, 128, [127, 127, 127, 191]),
            (96, 160, [95, 63, 191, 207]),
            (192, 192, [255, 255, 255, 0]),
            (i32::MIN, 128, [127, 0, 127, 255]),
            (i32::MAX, i32::MAX, [255, 255, 255, 0]),
        ] {
            assert_eq!(linear.sample(s, t), expected, "{s}, {t}");
        }
    }

    #[test]
    fn decodes_cmpr_selectors_and_transparent_midpoint_across_padded_tiles() {
        let mut ram = WiiRam::default();
        let bytes = ram.dma_bytes(ADDRESS, 128).unwrap();
        for (offset, first, second, selectors) in [
            (0, 0xf800_u16, 0x001f_u16, [0x1b, 0xe4, 0, 0]),
            (8, 0x001f, 0xf800, [0x1b, 0, 0, 0]),
            (16, 0x07e0, 0, [0; 4]),
            (24, 0xffff, 0, [0; 4]),
            (32, 0x07ff, 0, [0; 4]),
            (64, 0xffe0, 0, [0; 4]),
            (96, 0xf81f, 0xf81f, [0xc0, 0, 0, 0]),
        ] {
            bytes[offset..offset + 2].copy_from_slice(&first.to_be_bytes());
            bytes[offset + 2..offset + 4].copy_from_slice(&second.to_be_bytes());
            bytes[offset + 4..offset + 8].copy_from_slice(&selectors);
        }
        let mut bp = [0; 256];
        bp[0x88] = (14 << 20) | (8 << 10) | 8; // 9×9 image in four 8×8 tiles.
        bp[0x94] = ADDRESS >> 5;
        let texture = GxTexture::from_bp(&bp, 0, &ram).unwrap();
        for (x, y, expected) in [
            (0, 0, [255, 0, 0, 255]),
            (1, 0, [0, 0, 255, 255]),
            (2, 0, [159, 0, 95, 255]),
            (3, 0, [95, 0, 159, 255]),
            (0, 1, [95, 0, 159, 255]),
            (4, 0, [0, 0, 255, 255]),
            (6, 0, [127, 0, 128, 255]),
            (7, 0, [127, 0, 128, 0]),
            (0, 4, [0, 255, 0, 255]),
            (4, 4, [255, 255, 255, 255]),
            (8, 0, [0, 255, 255, 255]),
            (0, 8, [255, 255, 0, 255]),
            (8, 8, [255, 0, 255, 0]),
        ] {
            assert_eq!(texture.sample_nearest(x << 7, y << 7), expected, "{x}, {y}");
        }
    }

    #[test]
    fn reads_both_rgba8_planes_across_padded_tiles_and_clamps_to_valid_texels() {
        let mut ram = WiiRam::default();
        let bytes = ram.dma_bytes(ADDRESS, 256).unwrap();
        bytes.fill(0xee);
        for (ar, gb, [r, g, b, a]) in [
            (0, 32, [11, 22, 33, 44]),    // (0, 0)
            (2, 34, [16, 27, 38, 49]),    // (1, 0)
            (14, 46, [1, 2, 3, 4]),       // (3, 1)
            (72, 104, [51, 62, 73, 84]),  // (4, 1)
            (128, 160, [21, 32, 43, 54]), // (0, 4)
            (192, 224, [91, 82, 73, 64]), // (4, 4)
        ] {
            bytes[ar..ar + 2].copy_from_slice(&[a, r]);
            bytes[gb..gb + 2].copy_from_slice(&[g, b]);
        }

        let mut bp = [0; 256];
        bp[0x88] = (6 << 20) | (4 << 10) | 4; // 5×5 pixels, four tiles.
        bp[0x94] = ADDRESS >> 5;
        let texture = GxTexture::from_bp(&bp, 0, &ram).unwrap();
        assert_eq!(texture.sample_nearest(127, 0), [11, 22, 33, 44]);
        assert_eq!(texture.sample_nearest(128, 0), [16, 27, 38, 49]);
        assert_eq!(texture.sample_nearest(3 << 7, 1 << 7), [1, 2, 3, 4]);
        assert_eq!(texture.sample_nearest(4 << 7, 1 << 7), [51, 62, 73, 84]);
        assert_eq!(texture.sample_nearest(i32::MIN, i32::MAX), [21, 32, 43, 54]);
        assert_eq!(texture.sample_nearest(i32::MAX, i32::MAX), [91, 82, 73, 64]);

        bp[0x80] = MAG_LINEAR | MIN_LINEAR;
        let texture = GxTexture::from_bp(&bp, 0, &ram).unwrap();
        assert_eq!(texture.sample(4 << 7, 192), [26, 32, 38, 44]);
    }

    #[test]
    fn resolves_upper_bp_texture_units_and_mem2_image_addresses() {
        let mut ram = WiiRam::default();
        let address = 0x1000_2000;
        let bytes = ram.dma_bytes(address, 64).unwrap();
        bytes[..2].copy_from_slice(&[75, 25]);
        bytes[32..34].copy_from_slice(&[50, 100]);
        let mut bp = [0; 256];
        bp[0xab] = 6 << 20;
        bp[0xb7] = address >> 5;
        let texture = GxTexture::from_bp(&bp, 7, &ram).unwrap();
        assert_eq!(texture.sample_nearest(0, 0), [25, 50, 100, 75]);
        assert!(matches!(
            GxTexture::from_bp(&bp, 8, &ram),
            Err(GxTextureError::TextureUnit(8))
        ));
    }

    #[test]
    fn rejects_unsupported_state_and_a_tile_crossing_the_ram_bank_boundary() {
        let ram = WiiRam::default();
        let mut bp = [0; 256];
        bp[0x88] = 6 << 20; // Even a 1×1 image requires a complete tile.
        bp[0x94] = 0x017f_ffe0 >> 5;
        assert!(matches!(
            GxTexture::from_bp(&bp, 0, &ram),
            Err(GxTextureError::UnmappedImage {
                address: 0x017f_ffe0,
                bytes: 64
            })
        ));
        bp[0x88] = 0; // A complete padded I4 tile is 32 bytes and fits here.
        assert!(GxTexture::from_bp(&bp, 0, &ram).is_ok());
        bp[0x94] = ADDRESS >> 5;
        bp[0x88] = 8 << 20;
        assert!(matches!(
            GxTexture::from_bp(&bp, 0, &ram),
            Err(GxTextureError::Format(8))
        ));
        bp[0x88] = 6 << 20;
        bp[0x80] = 1;
        assert!(matches!(
            GxTexture::from_bp(&bp, 0, &ram),
            Err(GxTextureError::WrapMode)
        ));
        for filter in [
            MAG_LINEAR,
            MIN_LINEAR,
            MAG_LINEAR | MIN_LINEAR | (1 << 5),
            MAG_LINEAR | MIN_LINEAR | (1 << 6),
            1 << 19,
        ] {
            bp[0x80] = filter;
            assert!(matches!(
                GxTexture::from_bp(&bp, 0, &ram),
                Err(GxTextureError::Filter)
            ));
        }
        bp[0x80] = 0;
        bp[0x8c] = 1 << 21;
        assert!(matches!(
            GxTexture::from_bp(&bp, 0, &ram),
            Err(GxTextureError::ManualTextureMemory)
        ));
    }
}
