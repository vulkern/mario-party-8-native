// SPDX-License-Identifier: GPL-3.0-or-later
//! The ordinary path of the GX texture environment (TEV).
//!
//! The integer combiner uses the equations documented by Dolphin's
//! [pixel shader generator](https://github.com/dolphin-emu/dolphin/blob/master/Source/Core/VideoCommon/PixelShaderGen.cpp).

use std::fmt;

const KONST_WRITE: u32 = 1 << 23;
const FIXED_KONST: [i32; 8] = [255, 224, 192, 160, 128, 96, 64, 32];

/// The separate TEV and KONST color banks addressed by the same BP registers.
#[derive(Clone, Debug, Default)]
pub struct GxTevRegisters {
    regular: [[i32; 4]; 4],
    konst: [[i32; 4]; 4],
}

impl GxTevRegisters {
    /// Apply the effective BP word after the caller resolves any BP write mask.
    /// Returns whether the address belongs to the TEV color banks.
    pub fn write_bp(&mut self, address: u8, word: u32) -> bool {
        if !(0xe0..=0xe7).contains(&address) {
            return false;
        }
        let bank = if word & KONST_WRITE == 0 {
            &mut self.regular
        } else {
            &mut self.konst
        };
        let register = &mut bank[usize::from((address - 0xe0) / 2)];
        let sign_extend = |value: u32| ((value << 21) as i32) >> 21;
        let (low, high) = (sign_extend(word), sign_extend(word >> 12));
        if address & 1 == 0 {
            [register[0], register[3]] = [low, high];
        } else {
            [register[2], register[1]] = [low, high];
        }
        true
    }

    fn konst_rgb(&self, selector: usize) -> [i32; 3] {
        match selector {
            0..=7 => [FIXED_KONST[selector]; 3],
            12..=15 => {
                let [r, g, b, _] = self.konst[selector - 12];
                [r, g, b]
            }
            16..=31 => [self.konst_component(selector); 3],
            _ => [0; 3],
        }
    }

    fn konst_alpha(&self, selector: usize) -> i32 {
        match selector {
            0..=7 => FIXED_KONST[selector],
            16..=31 => self.konst_component(selector),
            _ => 0,
        }
    }

    fn konst_component(&self, selector: usize) -> i32 {
        self.konst[selector % 4][(selector - 16) / 4]
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GxTevError {
    MultipleStages,
    MoreThanTwoStages,
    TextureSampling,
    IndirectStage,
    CompareCombiner,
    RasterChannel,
}

impl GxTevError {
    pub const fn message(self) -> &'static str {
        match self {
            Self::MultipleStages => "GX software requires one TEV stage",
            Self::MoreThanTwoStages => "GX software supports at most two TEV stages",
            Self::TextureSampling => {
                "GX software TEV requires an enabled texture map and coordinate 0 or 1"
            }
            Self::IndirectStage => "GX software TEV indirect stage",
            Self::CompareCombiner => "GX software TEV compare combiner",
            Self::RasterChannel => "GX software TEV raster channel",
        }
    }
}

impl fmt::Display for GxTevError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for GxTevError {}

#[derive(Clone, Copy, Debug)]
struct Combiner {
    inputs: [u8; 4],
    bias: i32,
    subtract: bool,
    scale: u32,
    clamp: bool,
    destination: usize,
}

impl Combiner {
    fn from_word(word: u32, input_shift: u32, input_bits: u32) -> Result<Self, GxTevError> {
        let bias = match (word >> 16) & 3 {
            0 => 0,
            1 => 128,
            2 => -128,
            _ => return Err(GxTevError::CompareCombiner),
        };
        let input_mask = (1 << input_bits) - 1;
        Ok(Self {
            inputs: std::array::from_fn(|i| {
                let shift = input_shift + (3 - i as u32) * input_bits;
                ((word >> shift) & input_mask) as u8
            }),
            bias,
            subtract: (word >> 18) & 1 != 0,
            clamp: (word >> 19) & 1 != 0,
            scale: (word >> 20) & 3,
            destination: ((word >> 22) & 3) as usize,
        })
    }

    fn mix(self, [a, b, c, d]: [i32; 4]) -> i32 {
        // A, B and C take the low byte. D retains its signed eleven-bit value.
        let [a, b, c] = [a, b, c].map(|value| value & 255);
        let weight = c + (c >> 7);
        let mut weighted_sum = a * (256 - weight) + b * weight;
        let mut accumulator = d + self.bias;
        // Apply scales of two or four before rounding to preserve the low bits.
        if self.scale != 3 {
            accumulator <<= self.scale;
            weighted_sum <<= self.scale;
            weighted_sum += if self.subtract { 127 } else { 128 };
        }
        let term = weighted_sum >> 8;
        accumulator += if self.subtract { -term } else { term };
        if self.scale == 3 {
            accumulator >>= 1;
        }
        if self.clamp {
            accumulator.clamp(0, 255)
        } else {
            accumulator.clamp(-1024, 1023)
        }
    }
}

/// A stage prepared from BP state once per draw.
///
/// The result is the final stage's RGBA8 before pixel tests and blending.
/// Those operations belong to the renderer using this evaluator.
#[derive(Clone, Copy, Debug)]
pub struct GxTevStage {
    color: Combiner,
    alpha: Combiner,
    raster_channel: Option<usize>,
    raster_swap: [usize; 4],
    texture_order: Option<u8>,
    texture_swap: [usize; 4],
    konst_rgb: usize,
    konst_alpha: usize,
}

impl GxTevStage {
    pub fn from_bp(bp: &[u32; 256]) -> Result<Self, GxTevError> {
        if bp[0] & (15 << 10) != 0 {
            return Err(GxTevError::MultipleStages);
        }
        Self::from_bp_at(bp, 0)
    }

    fn from_bp_at(bp: &[u32; 256], stage: usize) -> Result<Self, GxTevError> {
        if bp[0] & (7 << 16) != 0 || bp[0x10 + stage] & 0x1f_ffff != 0 {
            return Err(GxTevError::IndirectStage);
        }
        let alpha_word = bp[0xc1 + stage * 2];
        let color = Combiner::from_word(bp[0xc0 + stage * 2], 0, 4)?;
        let alpha = Combiner::from_word(alpha_word, 4, 3)?;
        let order = bp[0x28] >> (stage * 12);
        let konst = bp[0xf6] >> (stage * 10);
        let reads_texture =
            color.inputs.iter().any(|input| matches!(input, 8 | 9)) || alpha.inputs.contains(&4);
        if reads_texture && (order & (1 << 6) == 0 || (order >> 3) & 7 > 1) {
            return Err(GxTevError::TextureSampling);
        }
        let reads_raster =
            color.inputs.iter().any(|input| matches!(input, 10 | 11)) || alpha.inputs.contains(&5);
        let raster_channel = if reads_raster {
            match (order >> 7) & 7 {
                0 => Some(0),
                1 => Some(1),
                7 => None,
                _ => return Err(GxTevError::RasterChannel),
            }
        } else {
            None
        };
        let swap_table = |index: u32| {
            let address = 0xf6 + 2 * index as usize;
            let swap = bp[address] & 15 | ((bp[address + 1] & 15) << 4);
            std::array::from_fn(|channel| ((swap >> (channel * 2)) & 3) as usize)
        };
        Ok(Self {
            color,
            alpha,
            raster_channel,
            raster_swap: swap_table(alpha_word & 3),
            texture_order: reads_texture.then_some(order as u8),
            texture_swap: swap_table((alpha_word >> 2) & 3),
            konst_rgb: ((konst >> 4) & 31) as usize,
            konst_alpha: ((konst >> 9) & 31) as usize,
        })
    }

    /// Index of the XF color to interpolate, if this stage consumes a color.
    pub fn raster_channel(self) -> Option<usize> {
        self.raster_channel
    }

    /// Whether the stage needs a texture sample.
    pub fn samples_texture(self) -> bool {
        self.texture_order.is_some()
    }

    /// The BP texture map and generated texture coordinate, in that order.
    pub fn texture_source(self) -> Option<(u8, usize)> {
        self.texture_order
            .map(|order| (order & 7, usize::from((order >> 3) & 7)))
    }

    /// Evaluate the final stage using the selected, interpolated raster channel.
    /// A stage with no raster channel ignores the supplied color.
    /// An untextured stage ignores the supplied texel.
    pub fn shade(
        self,
        registers: &GxTevRegisters,
        raster_color: [u8; 4],
        texel: [u8; 4],
    ) -> [u8; 4] {
        self.evaluate(registers, &registers.regular, raster_color, texel)
            .map(|channel| channel as u8)
    }

    fn evaluate(
        self,
        registers: &GxTevRegisters,
        regular: &[[i32; 4]; 4],
        raster_color: [u8; 4],
        texel: [u8; 4],
    ) -> [i32; 4] {
        let raster = if self.raster_channel.is_some() {
            self.raster_swap
                .map(|channel| i32::from(raster_color[channel]))
        } else {
            [0; 4]
        };
        let texture = if self.samples_texture() {
            self.texture_swap.map(|channel| i32::from(texel[channel]))
        } else {
            [0; 4]
        };
        let konst_rgb = registers.konst_rgb(self.konst_rgb);
        let color_input = |input: u8, channel: usize| match input {
            0..=7 => {
                let register = usize::from(input / 2);
                let component = if input & 1 == 0 { channel } else { 3 };
                regular[register][component]
            }
            8 => texture[channel],
            9 => texture[3],
            10 => raster[channel],
            11 => raster[3],
            12 => 255,
            13 => 128,
            14 => konst_rgb[channel],
            15 => 0,
            _ => unreachable!("invalid TEV color input"),
        };
        let alpha_input = |input: u8| match input {
            0..=3 => regular[usize::from(input)][3],
            4 => texture[3],
            5 => raster[3],
            6 => registers.konst_alpha(self.konst_alpha),
            7 => 0,
            _ => unreachable!("invalid TEV alpha input"),
        };
        let rgb = |channel| {
            self.color
                .mix(self.color.inputs.map(|input| color_input(input, channel)))
        };
        [
            rgb(0),
            rgb(1),
            rgb(2),
            self.alpha.mix(self.alpha.inputs.map(alpha_input)),
        ]
    }
}

pub(crate) struct GxTevProgram {
    first: GxTevStage,
    second: Option<GxTevStage>,
}

impl GxTevProgram {
    pub(crate) fn from_bp(bp: &[u32; 256]) -> Result<Self, GxTevError> {
        let count_minus_one = (bp[0] >> 10) & 15;
        if count_minus_one > 1 {
            return Err(GxTevError::MoreThanTwoStages);
        }
        Ok(Self {
            first: GxTevStage::from_bp_at(bp, 0)?,
            second: (count_minus_one == 1)
                .then(|| GxTevStage::from_bp_at(bp, 1))
                .transpose()?,
        })
    }

    pub(crate) fn stages(&self) -> [Option<GxTevStage>; 2] {
        [Some(self.first), self.second]
    }

    pub(crate) fn shade(
        &self,
        registers: &GxTevRegisters,
        raster_color: [u8; 4],
        texels: [[u8; 4]; 2],
    ) -> [u8; 4] {
        let Some(second) = self.second else {
            return self.first.shade(registers, raster_color, texels[0]);
        };
        // Both components read the stage's input bank before either writes.
        // The intermediate bank is signed and local to the current fragment.
        let first = self
            .first
            .evaluate(registers, &registers.regular, raster_color, texels[0]);
        let mut regular = registers.regular;
        regular[self.first.color.destination][..3].copy_from_slice(&first[..3]);
        regular[self.first.alpha.destination][3] = first[3];
        second
            .evaluate(registers, &regular, raster_color, texels[1])
            .map(|channel| channel as u8)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bp_stage(color: [u32; 4], alpha: [u32; 4]) -> [u32; 256] {
        let mut bp = [0; 256];
        let [a, b, c, d] = color;
        bp[0xc0] = (1 << 19) | (a << 12) | (b << 8) | (c << 4) | d;
        let [a, b, c, d] = alpha;
        bp[0xc1] = (1 << 19) | (a << 13) | (b << 10) | (c << 7) | (d << 4);
        bp
    }

    fn pair(low: u32, high: u32) -> u32 {
        (low & 0x7ff) | ((high & 0x7ff) << 12)
    }

    #[test]
    fn evaluates_early_untextured_white_and_register_recipes_without_raster_color() {
        // Input selections seen in the PAL title's first two legacy shader recipes.
        let mut bp = bp_stage([15, 15, 15, 12], [7, 7, 7, 6]);
        bp[0x28] = (1 << 6) | (5 << 7); // Unused texture order and bump channel.
        let white = GxTevStage::from_bp(&bp).unwrap();
        assert_eq!(white.raster_channel(), None);
        assert_eq!(
            white.shade(&GxTevRegisters::default(), [0; 4], [0; 4]),
            [255; 4]
        );

        let from_c0 = GxTevStage::from_bp(&bp_stage([2, 15, 15, 15], [1, 7, 7, 7])).unwrap();
        let mut registers = GxTevRegisters::default();
        assert!(registers.write_bp(0xe2, pair(12, 87)));
        assert!(registers.write_bp(0xe3, pair(56, 34)));
        assert!(registers.write_bp(0xe2, KONST_WRITE | pair(90, 60)));
        assert!(registers.write_bp(0xe3, KONST_WRITE | pair(70, 80)));
        assert!(!registers.write_bp(0xe8, 0));
        assert_eq!(from_c0.raster_channel(), None);
        assert_eq!(from_c0.shade(&registers, [0; 4], [0; 4]), [12, 34, 56, 87]);

        let mut bp = bp_stage([15, 15, 15, 14], [7, 7, 7, 6]);
        bp[0xf6] = (13 << 4) | (29 << 9); // K1 RGB and K1 alpha.
        let from_k1 = GxTevStage::from_bp(&bp).unwrap();
        assert_eq!(from_k1.shade(&registers, [0; 4], [0; 4]), [90, 80, 70, 60]);
    }

    #[test]
    fn selects_and_swizzles_raster_color() {
        let mut bp = bp_stage([15, 15, 15, 10], [7, 7, 7, 5]);
        bp[0x28] = 1 << 7;
        bp[0xf6] = 3 | (2 << 2);
        bp[0xf7] = 1;
        let stage = GxTevStage::from_bp(&bp).unwrap();
        assert_eq!(stage.raster_channel(), Some(1));
        assert_eq!(
            stage.shade(&GxTevRegisters::default(), [10, 20, 30, 40], [0; 4]),
            [40, 30, 20, 10]
        );
        bp[0x28] = 7 << 7;
        let zero = GxTevStage::from_bp(&bp).unwrap();
        assert_eq!(zero.raster_channel(), None);
        assert_eq!(
            zero.shade(&GxTevRegisters::default(), [10, 20, 30, 40], [0; 4]),
            [0; 4]
        );
    }

    #[test]
    fn preserves_signed_d_and_rounds_ordinary_combiners_before_output_conversion() {
        let mut registers = GxTevRegisters::default();
        registers.write_bp(0xe2, pair(0x7ff, 0x7ff));
        registers.write_bp(0xe3, pair(0x400, 0x3ff));
        let as_d = GxTevStage::from_bp(&bp_stage([15, 15, 15, 2], [7, 7, 7, 1])).unwrap();
        assert_eq!(as_d.shade(&registers, [0; 4], [0; 4]), [0, 255, 0, 0]);

        let doubled = Combiner::from_word((1 << 16) | (1 << 20), 0, 4).unwrap();
        assert_eq!(doubled.mix([50, 100, 128, -20]), 366);
        let half_subtract = Combiner::from_word((1 << 18) | (3 << 20), 0, 4).unwrap();
        assert_eq!(half_subtract.mix([50, 100, 128, 50]), -13);
        let ordinary = Combiner::from_word(0, 0, 4).unwrap();
        assert_eq!(ordinary.mix([-1, 100, 0, 0]), 255);
        assert_eq!(ordinary.mix([50, 100, 255, 0]), 100);
    }

    #[test]
    fn reports_texture_and_compare_uses_instead_of_sampling_fallbacks() {
        let textured = bp_stage([15, 8, 10, 15], [7, 4, 5, 7]);
        assert!(matches!(
            GxTevStage::from_bp(&textured),
            Err(GxTevError::TextureSampling)
        ));
        let mut compare = bp_stage([15, 15, 15, 12], [7, 7, 7, 6]);
        compare[0xc0] |= 3 << 16;
        assert!(matches!(
            GxTevStage::from_bp(&compare),
            Err(GxTevError::CompareCombiner)
        ));
    }

    #[test]
    fn carries_full_signed_intermediates_and_independent_destinations_between_stages() {
        let mut registers = GxTevRegisters::default();
        // C2 RGB has two values outside the unsigned output range.
        registers.write_bp(0xe6, pair(0x6d4, 0)); // R = -300
        registers.write_bp(0xe7, pair(60, 600)); // B = 60, G = 600
        registers.write_bp(0xe0, pair(0, 123)); // APREV = 123
        let mut bp = bp_stage([15, 15, 15, 6], [7, 7, 7, 0]);
        bp[0] = 1 << 10;
        bp[0xc0] = (bp[0xc0] & !(1 << 19)) | (1 << 22); // RGB to C0, signed.
        bp[0xc1] |= 2 << 22; // Alpha to C1.
        bp[0xc2] = (1 << 19) | (3 << 22) | 0xfff2; // C0 RGB -> C2.
        bp[0xc3] = (1 << 19) | (1 << 22) | 0xffa0; // C1 alpha -> C0.
        let program = GxTevProgram::from_bp(&bp).unwrap();
        assert_eq!(
            program.shade(&registers, [0; 4], [[0; 4]; 2]),
            [0, 255, 60, 123]
        );
        assert_eq!(registers.regular[1], [0; 4]);
        assert_eq!(registers.regular[2], [0; 4]);

        bp[0x11] = 1;
        assert!(matches!(
            GxTevProgram::from_bp(&bp),
            Err(GxTevError::IndirectStage)
        ));
        bp[0] = 2 << 10;
        assert!(matches!(
            GxTevProgram::from_bp(&bp),
            Err(GxTevError::MoreThanTwoStages)
        ));
    }
}
