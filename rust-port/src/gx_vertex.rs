// SPDX-License-Identifier: GPL-3.0-or-later
//! Decoded GX vertices and the renderer interface for FIFO draws.

pub use crate::gx_framebuffer::GxRenderTarget;
use crate::gx_tev::GxTevRegisters;
use crate::gx_texture::GxTlut;
use crate::memory::WiiRam;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GxTopology {
    Quads,
    Triangles,
    TriangleStrip,
    TriangleFan,
    Lines,
    LineStrip,
    Points,
}

impl GxTopology {
    pub(crate) fn from_opcode(opcode: u8) -> Self {
        match (opcode >> 3) & 7 {
            0 | 1 => Self::Quads,
            2 => Self::Triangles,
            3 => Self::TriangleStrip,
            4 => Self::TriangleFan,
            5 => Self::Lines,
            6 => Self::LineStrip,
            _ => Self::Points,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GxVertex {
    /// An all-ones position index suppresses this vertex on GX.
    /// The other attributes are still consumed and decoded.
    pub position: Option<[f32; 3]>,
    pub position_matrix: u8,
    pub normal: Option<[f32; 3]>,
    pub colors: [Option<[u8; 4]>; 2],
    /// TEX0 attribute and matrix selection.
    pub texture_coordinate: Option<[f32; 2]>,
    pub texture_matrix: u8,
    /// TEX1 attribute and matrix selection.
    pub texture_coordinate_1: Option<[f32; 2]>,
    pub texture_matrix_1: u8,
}

pub struct GxDraw<'a> {
    pub topology: GxTopology,
    pub vertices: &'a [GxVertex],
    pub bp: &'a [u32; 256],
    pub tev_registers: &'a GxTevRegisters,
    pub xf: &'a [u32],
    /// Read-only guest RAM when available for texture sampling.
    pub guest_ram: Option<&'a WiiRam>,
    /// Loaded palette state for draws that read indexed textures.
    pub tlut: Option<&'a GxTlut>,
    pub target: GxRenderTarget<'a>,
}

/// Receives a completed draw in FIFO order with its current GPU state.
/// Implementations must report unsupported draws to the decoder.
pub trait GxDrawSink: Send {
    fn draw(&mut self, draw: GxDraw<'_>) -> Result<(), &'static str>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GxVertexError {
    UnsupportedAttribute(&'static str),
    InvalidFormat {
        attribute: &'static str,
        format: u8,
    },
    UnmappedIndex {
        array: usize,
        index: u16,
        address: u32,
    },
    IncompleteVertex,
    VertexAllocation,
}

impl std::fmt::Display for GxVertexError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::UnsupportedAttribute(name) => write!(formatter, "unsupported attribute {name}"),
            Self::InvalidFormat { attribute, format } => {
                write!(formatter, "unsupported {attribute} format {format}")
            }
            Self::UnmappedIndex {
                array,
                index,
                address,
            } => {
                write!(
                    formatter,
                    "array {array} index {index} points to unmapped RAM at {address:#010x}"
                )
            }
            Self::IncompleteVertex => write!(formatter, "incomplete vertex data"),
            Self::VertexAllocation => write!(formatter, "unable to allocate the vertex buffer"),
        }
    }
}

#[derive(Clone, Copy)]
enum Source {
    Direct,
    Index8,
    Index16,
}

impl Source {
    fn field(value: u32, shift: u8) -> Option<Self> {
        match (value >> shift) & 3 {
            0 => None,
            1 => Some(Self::Direct),
            2 => Some(Self::Index8),
            _ => Some(Self::Index16),
        }
    }

    fn packed_len(self, direct_len: usize) -> usize {
        match self {
            Self::Direct => direct_len,
            Self::Index8 => 1,
            Self::Index16 => 2,
        }
    }

    fn read<'a>(
        self,
        stream: &mut &'a [u8],
        direct_len: usize,
        array: usize,
        cp: &[u32; 256],
        ram: &'a WiiRam,
    ) -> Result<Option<&'a [u8]>, GxVertexError> {
        let packed = take(stream, self.packed_len(direct_len))?;
        let index = match self {
            Self::Direct => return Ok(Some(packed)),
            Self::Index8 => u16::from(packed[0]),
            Self::Index16 => u16::from_be_bytes([packed[0], packed[1]]),
        };
        if array == 0 && (matches!(self, Self::Index8) && index == 255 || index == u16::MAX) {
            return Ok(None);
        }
        let base = cp[0xa0 + array] & 0x1fff_ffff;
        let stride = cp[0xb0 + array] & 255;
        let address = base + u32::from(index) * stride;
        (address < 0x1400_0000)
            .then(|| ram.read_bytes(address, direct_len))
            .flatten()
            .map(Some)
            .ok_or(GxVertexError::UnmappedIndex {
                array,
                index,
                address,
            })
    }
}

#[derive(Clone, Copy)]
struct Vector {
    source: Source,
    format: u8,
    count: usize,
    scale: f32,
    bytes: usize,
    array: usize,
}

impl Vector {
    fn from_vat(
        source: Source,
        format: u8,
        count: usize,
        fraction: u8,
        array: usize,
        name: &'static str,
    ) -> Result<Self, GxVertexError> {
        let component_bytes = match format {
            0 | 1 => 1,
            2 | 3 => 2,
            4 => 4,
            _ => {
                return Err(GxVertexError::InvalidFormat {
                    attribute: name,
                    format,
                });
            }
        };
        Ok(Self {
            source,
            format,
            count,
            scale: 1.0 / (1_u32 << fraction) as f32,
            bytes: count * component_bytes,
            array,
        })
    }

    fn packed_len(self) -> usize {
        self.source.packed_len(self.bytes)
    }

    fn read<'a, const N: usize>(
        self,
        stream: &mut &'a [u8],
        cp: &[u32; 256],
        ram: &'a WiiRam,
    ) -> Result<Option<[f32; N]>, GxVertexError> {
        let Some(input) = self.source.read(stream, self.bytes, self.array, cp, ram)? else {
            return Ok(None);
        };
        let mut output = [0.0; N];
        for (target, bytes) in output
            .iter_mut()
            .zip(input.chunks_exact(self.bytes / self.count))
        {
            *target = match self.format {
                0 => f32::from(bytes[0]) * self.scale,
                1 => f32::from(bytes[0] as i8) * self.scale,
                2 => f32::from(u16::from_be_bytes([bytes[0], bytes[1]])) * self.scale,
                3 => f32::from(i16::from_be_bytes([bytes[0], bytes[1]])) * self.scale,
                _ => f32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            };
        }
        Ok(Some(output))
    }
}

#[derive(Clone, Copy)]
struct Color {
    source: Source,
    format: u8,
    bytes: usize,
    array: usize,
}

impl Color {
    fn from_vat(source: Source, vat: u32, index: usize) -> Result<Self, GxVertexError> {
        let shift = 13 + index * 4;
        let format = ((vat >> (shift + 1)) & 7) as u8;
        let bytes = match format {
            0 | 3 => 2,
            1 | 4 => 3,
            2 | 5 => 4,
            _ => {
                return Err(GxVertexError::InvalidFormat {
                    attribute: "color",
                    format,
                });
            }
        };
        Ok(Self {
            source,
            format,
            bytes,
            array: 2 + index,
        })
    }

    fn packed_len(self) -> usize {
        self.source.packed_len(self.bytes)
    }

    fn read<'a>(
        self,
        stream: &mut &'a [u8],
        cp: &[u32; 256],
        ram: &'a WiiRam,
    ) -> Result<Option<[u8; 4]>, GxVertexError> {
        let Some(input) = self.source.read(stream, self.bytes, self.array, cp, ram)? else {
            return Ok(None);
        };
        let expand5 = |value: u32| ((value << 3) | (value >> 2)) as u8;
        let expand6 = |value: u32| ((value << 2) | (value >> 4)) as u8;
        let rgba = match self.format {
            0 => {
                let bits = u32::from(u16::from_be_bytes([input[0], input[1]]));
                [
                    expand5(bits >> 11),
                    expand6((bits >> 5) & 63),
                    expand5(bits & 31),
                    255,
                ]
            }
            1 | 2 => [input[0], input[1], input[2], 255],
            3 => [input[0] >> 4, input[0] & 15, input[1] >> 4, input[1] & 15].map(|part| part * 17),
            4 => {
                let bits = u32::from_be_bytes([0, input[0], input[1], input[2]]);
                [18, 12, 6, 0].map(|shift| expand6((bits >> shift) & 63))
            }
            _ => [input[0], input[1], input[2], input[3]],
        };
        Ok(Some(rgba))
    }
}

pub(crate) struct VertexLayout {
    position_matrix: bool,
    texture_matrix: bool,
    texture_matrix_1: bool,
    position: Vector,
    normal: Option<Vector>,
    colors: [Option<Color>; 2],
    texture: Option<Vector>,
    texture_1: Option<Vector>,
    pub(crate) packed_len: usize,
}

impl VertexLayout {
    /// Supports position, one normal, both colors, and the first two texture sets.
    /// Other vertex attributes stop decoding before consuming the packet.
    pub(crate) fn from_cp(cp: &[u32; 256], vat_index: usize) -> Result<Self, GxVertexError> {
        let lo = cp[0x50];
        let hi = cp[0x60];
        let vat = cp[0x70 + vat_index];
        if lo & 0x1f8 != 0 || hi & 0xfff0 != 0 {
            return Err(GxVertexError::UnsupportedAttribute(
                "texture coordinate or matrix set 2–7",
            ));
        }
        let position_matrix = lo & 1 != 0;
        let texture_matrix = lo & 2 != 0;
        let texture_matrix_1 = lo & 4 != 0;
        let fraction = |shift: u8| ((vat >> shift) & 31) as u8;
        let dequantize = vat & (1 << 30) != 0;
        let position = Vector::from_vat(
            Source::field(lo, 9).ok_or(GxVertexError::UnsupportedAttribute("missing position"))?,
            ((vat >> 1) & 7) as u8,
            if vat & 1 == 0 { 2 } else { 3 },
            if dequantize { fraction(4) } else { 0 },
            0,
            "position",
        )?;
        let normal = if let Some(source) = Source::field(lo, 11) {
            if vat & (1 << 9) != 0 {
                return Err(GxVertexError::UnsupportedAttribute(
                    "normal with tangent and binormal",
                ));
            }
            let format = ((vat >> 10) & 7) as u8;
            let fraction = [7, 6, 15, 14, 0, 0, 0, 0][usize::from(format)];
            Some(Vector::from_vat(source, format, 3, fraction, 1, "normal")?)
        } else {
            None
        };
        let colors = [
            Source::field(lo, 13)
                .map(|source| Color::from_vat(source, vat, 0))
                .transpose()?,
            Source::field(lo, 15)
                .map(|source| Color::from_vat(source, vat, 1))
                .transpose()?,
        ];
        let texture = Source::field(hi, 0)
            .map(|source| {
                Vector::from_vat(
                    source,
                    ((vat >> 22) & 7) as u8,
                    if vat & (1 << 21) == 0 { 1 } else { 2 },
                    if dequantize { fraction(25) } else { 0 },
                    4,
                    "texture coordinate",
                )
            })
            .transpose()?;
        let texture_1 = Source::field(hi, 2)
            .map(|source| {
                // TEX1 occupies the low nine bits of the independent VAT B word.
                let vat_b = cp[0x80 + vat_index];
                let format = ((vat_b >> 1) & 7) as u8;
                let fraction = if dequantize || format >= 2 {
                    ((vat_b >> 4) & 31) as u8
                } else {
                    0
                };
                Vector::from_vat(
                    source,
                    format,
                    if vat_b & 1 == 0 { 1 } else { 2 },
                    fraction,
                    5,
                    "texture coordinate 1",
                )
            })
            .transpose()?;
        let packed_len = usize::from(position_matrix)
            + usize::from(texture_matrix)
            + usize::from(texture_matrix_1)
            + position.packed_len()
            + normal.map_or(0, Vector::packed_len)
            + colors
                .into_iter()
                .flatten()
                .map(Color::packed_len)
                .sum::<usize>()
            + texture.map_or(0, Vector::packed_len)
            + texture_1.map_or(0, Vector::packed_len);
        Ok(Self {
            position_matrix,
            texture_matrix,
            texture_matrix_1,
            position,
            normal,
            colors,
            texture,
            texture_1,
            packed_len,
        })
    }

    pub(crate) fn decode<'a>(
        &self,
        mut stream: &'a [u8],
        count: u16,
        cp: &[u32; 256],
        ram: &'a WiiRam,
        output: &mut Vec<GxVertex>,
    ) -> Result<(), GxVertexError> {
        output.clear();
        output
            .try_reserve(usize::from(count))
            .map_err(|_| GxVertexError::VertexAllocation)?;
        let matrices = cp[0x30];
        for _ in 0..count {
            let position_matrix = if self.position_matrix {
                take(&mut stream, 1)?[0] & 63
            } else {
                (matrices & 63) as u8
            };
            let texture_matrix = if self.texture_matrix {
                take(&mut stream, 1)?[0] & 63
            } else {
                ((matrices >> 6) & 63) as u8
            };
            let texture_matrix_1 = if self.texture_matrix_1 {
                take(&mut stream, 1)?[0] & 63
            } else {
                ((matrices >> 12) & 63) as u8
            };
            let position = self.position.read(&mut stream, cp, ram)?;
            let normal = self
                .normal
                .map(|vector| vector.read(&mut stream, cp, ram))
                .transpose()?
                .flatten();
            let mut colors = [None; 2];
            for (slot, color) in colors.iter_mut().zip(self.colors) {
                if let Some(color) = color {
                    *slot = color.read(&mut stream, cp, ram)?;
                }
            }
            let texture_coordinate = self
                .texture
                .map(|vector| vector.read(&mut stream, cp, ram))
                .transpose()?
                .flatten();
            let texture_coordinate_1 = self
                .texture_1
                .map(|vector| vector.read(&mut stream, cp, ram))
                .transpose()?
                .flatten();
            output.push(GxVertex {
                position,
                position_matrix,
                normal,
                colors,
                texture_coordinate,
                texture_matrix,
                texture_coordinate_1,
                texture_matrix_1,
            });
        }
        Ok(())
    }
}

fn take<'a>(stream: &mut &'a [u8], bytes: usize) -> Result<&'a [u8], GxVertexError> {
    let (data, rest) = stream
        .split_at_checked(bytes)
        .ok_or(GxVertexError::IncompleteVertex)?;
    *stream = rest;
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_independent_tex0_and_tex1_matrices_and_indexed_coordinates() {
        let mut ram = WiiRam::default();
        let mut cp = [0; 256];
        let slot = 3;
        cp[0x30] = 10 | (20 << 6) | (30 << 12);
        cp[0x50] = 7 | (1 << 9); // Three matrix bytes, then direct XY position.
        cp[0x60] = 1 | (3 << 2); // Direct TEX0 and 16-bit indexed TEX1.
        cp[0x70 + slot] = (1 << 21) | (4 << 22); // TEX0 ST float.
        cp[0x80 + slot] = 1 | (3 << 1) | (2 << 4); // TEX1 ST signed short, /4.
        cp[0xa5] = 0x9000_2000;
        cp[0xb5] = 8;
        let tex1_address = 0x1000_2000 + 0x0102 * 8;
        assert!(ram.write(tex1_address, 4, 0xfffa_000a));

        let mut stream = vec![0xc3, 0xc6, 0xe9, 1, 2];
        stream.extend_from_slice(&0.25_f32.to_be_bytes());
        stream.extend_from_slice(&0.75_f32.to_be_bytes());
        stream.extend_from_slice(&[1, 2]);
        let layout = VertexLayout::from_cp(&cp, slot).unwrap();
        assert_eq!(layout.packed_len, stream.len());
        let mut output = Vec::new();
        layout.decode(&stream, 1, &cp, &ram, &mut output).unwrap();
        assert_eq!(
            output,
            [GxVertex {
                position: Some([1.0, 2.0, 0.0]),
                position_matrix: 3,
                normal: None,
                colors: [None; 2],
                texture_coordinate: Some([0.25, 0.75]),
                texture_matrix: 6,
                texture_coordinate_1: Some([-1.5, 2.5]),
                texture_matrix_1: 41,
            }]
        );

        cp[0x50] &= !7;
        let layout = VertexLayout::from_cp(&cp, slot).unwrap();
        assert_eq!(layout.packed_len, stream.len() - 3);
        layout
            .decode(&stream[3..], 1, &cp, &ram, &mut output)
            .unwrap();
        assert_eq!(output[0].position_matrix, 10);
        assert_eq!(output[0].texture_matrix, 20);
        assert_eq!(output[0].texture_matrix_1, 30);
        assert_eq!(output[0].texture_coordinate_1, Some([-1.5, 2.5]));

        cp[0xa5] = 0x017f_ffff;
        assert_eq!(
            layout.decode(&stream[3..], 1, &cp, &ram, &mut output),
            Err(GxVertexError::UnmappedIndex {
                array: 5,
                index: 0x0102,
                address: 0x017f_ffff + 0x0102 * 8,
            })
        );
        assert!(output.is_empty());
    }
}
