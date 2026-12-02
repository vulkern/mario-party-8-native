// SPDX-License-Identifier: GPL-3.0-or-later
//! Read-only RGBA8 sampling for an unfiltered, RAM-backed GX texture unit.
//!
//! The tiled layout and sampler conventions are documented by Dolphin's
//! [texel decoder](https://github.com/dolphin-emu/dolphin/blob/master/Source/Core/VideoCommon/TextureDecoder_Common.cpp)
//! and [software sampler](https://github.com/dolphin-emu/dolphin/blob/master/Source/Core/VideoBackends/Software/TextureSampler.cpp).

use std::fmt;

use crate::memory::WiiRam;

const RGBA8_FORMAT: u8 = 6;
const TILE_WIDTH: usize = 4;
const PLANE_BYTES: usize = 32;
const TILE_BYTES: usize = 2 * PLANE_BYTES;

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
            Self::Format(_) => "GX texture sampler requires RGBA8",
            Self::WrapMode => "GX texture sampler requires clamp on both axes",
            Self::Filter => {
                "GX texture sampler requires nearest filtering without mipmaps or anisotropy"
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
pub struct GxRgba8Texture<'a> {
    bytes: &'a [u8],
    width: usize,
    height: usize,
    tiles_per_row: usize,
}

impl<'a> GxRgba8Texture<'a> {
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
        if mode & (0xf0 | (3 << 19)) != 0 {
            return Err(GxTextureError::Filter);
        }
        if bp[0x8c + unit_offset] & (1 << 21) != 0 {
            return Err(GxTextureError::ManualTextureMemory);
        }
        let image = bp[0x88 + unit_offset];
        let format = ((image >> 20) & 15) as u8;
        if format != RGBA8_FORMAT {
            return Err(GxTextureError::Format(format));
        }
        let width = (image & 0x3ff) as usize + 1;
        let height = ((image >> 10) & 0x3ff) as usize + 1;
        let tiles_per_row = width.div_ceil(TILE_WIDTH);
        let byte_count = tiles_per_row * height.div_ceil(TILE_WIDTH) * TILE_BYTES;
        let address = (bp[0x94 + unit_offset] & 0x00ff_ffff) << 5;
        let bytes = ram
            .read_bytes(address, byte_count)
            .ok_or(GxTextureError::UnmappedImage {
                address,
                bytes: byte_count,
            })?;
        Ok(Self {
            bytes,
            width,
            height,
            tiles_per_row,
        })
    }

    /// Sample scaled GX texture coordinates with seven fractional bits.
    pub fn sample_nearest(&self, s: i32, t: i32) -> [u8; 4] {
        let x = (s >> 7).clamp(0, self.width as i32 - 1) as usize;
        let y = (t >> 7).clamp(0, self.height as i32 - 1) as usize;
        let tile = (y / TILE_WIDTH) * self.tiles_per_row + (x / TILE_WIDTH);
        let texel = (y % TILE_WIDTH) * TILE_WIDTH + (x % TILE_WIDTH);
        let ar = tile * TILE_BYTES + texel * 2;
        let gb = ar + PLANE_BYTES;
        [
            self.bytes[ar + 1],
            self.bytes[gb],
            self.bytes[gb + 1],
            self.bytes[ar],
        ]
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
        let texture = GxRgba8Texture::from_bp(&bp, 0, &ram).unwrap();
        assert_eq!(texture.sample_nearest(127, 0), [11, 22, 33, 44]);
        assert_eq!(texture.sample_nearest(128, 0), [16, 27, 38, 49]);
        assert_eq!(texture.sample_nearest(3 << 7, 1 << 7), [1, 2, 3, 4]);
        assert_eq!(texture.sample_nearest(4 << 7, 1 << 7), [51, 62, 73, 84]);
        assert_eq!(texture.sample_nearest(i32::MIN, i32::MAX), [21, 32, 43, 54]);
        assert_eq!(texture.sample_nearest(i32::MAX, i32::MAX), [91, 82, 73, 64]);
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
        let texture = GxRgba8Texture::from_bp(&bp, 7, &ram).unwrap();
        assert_eq!(texture.sample_nearest(0, 0), [25, 50, 100, 75]);
        assert!(matches!(
            GxRgba8Texture::from_bp(&bp, 8, &ram),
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
            GxRgba8Texture::from_bp(&bp, 0, &ram),
            Err(GxTextureError::UnmappedImage {
                address: 0x017f_ffe0,
                bytes: 64
            })
        ));
        bp[0x94] = ADDRESS >> 5;
        bp[0x88] = 14 << 20;
        assert!(matches!(
            GxRgba8Texture::from_bp(&bp, 0, &ram),
            Err(GxTextureError::Format(14))
        ));
        bp[0x88] = 6 << 20;
        bp[0x80] = 1;
        assert!(matches!(
            GxRgba8Texture::from_bp(&bp, 0, &ram),
            Err(GxTextureError::WrapMode)
        ));
        for filter in [1 << 4, 1 << 5, 1 << 7, 1 << 19] {
            bp[0x80] = filter;
            assert!(matches!(
                GxRgba8Texture::from_bp(&bp, 0, &ram),
                Err(GxTextureError::Filter)
            ));
        }
        bp[0x80] = 0;
        bp[0x8c] = 1 << 21;
        assert!(matches!(
            GxRgba8Texture::from_bp(&bp, 0, &ram),
            Err(GxTextureError::ManualTextureMemory)
        ));
    }
}
