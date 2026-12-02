// SPDX-License-Identifier: GPL-3.0-or-later
//! Storage for the GX embedded framebuffer and its copies to guest RAM.

use std::fmt;

use crate::memory::WiiRam;

const WIDTH: usize = 640;
const HEIGHT: usize = 528;
const COPY_TO_DISPLAY: u32 = 1 << 14;
const COPY_CLEAR: u32 = 1 << 11;

/// The effective BP state at a failed EFB copy command.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GxEfbCopyError {
    pub reason: &'static str,
    address: u32,
    control: u32,
    origin: [u16; 2],
    requested_size: [u16; 2],
    stride: u16,
    scale_register: u16,
    filter: [u16; 3],
    source_format: u8,
    multisampled: bool,
}

impl GxEfbCopyError {
    pub(crate) fn from_bp(reason: &'static str, bp: &[u32; 256]) -> Self {
        Self {
            reason,
            address: (bp[0x4b] & 0x00ff_ffff) << 5,
            control: bp[0x52],
            origin: coordinates(bp[0x49]).map(|value| value as u16),
            requested_size: coordinates(bp[0x4a]).map(|last| last as u16 + 1),
            stride: ((bp[0x4d] & 0x3ff) << 5) as u16,
            scale_register: (bp[0x4e] & 0x1ff) as u16,
            filter: filter_weights(bp[0x53], bp[0x54]),
            source_format: (bp[0x43] & 7) as u8,
            multisampled: bp[0] & (1 << 9) != 0,
        }
    }
}

impl fmt::Display for GxEfbCopyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        const SOURCE: [&str; 8] = [
            "RGB8/Z24",
            "RGBA6/Z24",
            "RGB565/Z16",
            "Z24",
            "Y8",
            "U8",
            "V8",
            "YUV420",
        ];
        const TARGET: [&str; 16] = [
            "R4", "R8", "RA4", "RA8", "RGB565", "RGB5A3", "RGBA8", "A8", "R8", "G8", "B8", "RG8",
            "GB8", "reserved", "reserved", "reserved",
        ];
        let control = self.control;
        let flag = |bit| (control >> bit) & 1_u32;
        let [left, top] = self.origin.map(usize::from);
        let [width, height] = self.requested_size.map(usize::from);
        let clipped_width = width.min(WIDTH.saturating_sub(left));
        let clipped_height = height.min(HEIGHT.saturating_sub(top));
        let half_scale = flag(9);
        let source_format = usize::from(self.source_format);
        write!(
            formatter,
            "GX framebuffer copy stopped: {} (source={}({source_format})",
            self.reason, SOURCE[source_format]
        )?;
        let (scale_num, scale_den) = if control & COPY_TO_DISPLAY != 0 {
            write!(formatter, " target=XFB/YUYV")?;
            display_scale(control, usize::from(self.scale_register))
        } else {
            let target = texture_copy_format(control) as usize;
            write!(formatter, " target=texture/{}({target:#x})", TARGET[target])?;
            (1, 1 + half_scale as usize)
        };
        write!(
            formatter,
            " origin={left},{top} size={width}x{height} clipped={clipped_width}x{clipped_height} \
             address={:#010x} stride_bytes={} scale={scale_num}/{scale_den} scale_bp={:#05x} \
             half_scale={half_scale} invert_scale={} gamma={} field={} clear={} clamp_top={} \
             clamp_bottom={} intensity={} auto_conv={} multisample={} filter={:?} control={control:#08x})",
            self.address,
            self.stride,
            self.scale_register,
            flag(10),
            (control >> 7) & 3,
            (control >> 12) & 3,
            flag(11),
            flag(0),
            flag(1),
            flag(15),
            flag(16),
            u8::from(self.multisampled),
            self.filter,
        )
    }
}

impl std::error::Error for GxEfbCopyError {}

/// A packed YUYV display buffer in guest memory.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DisplayBuffer {
    pub address: u32,
    pub width: usize,
    pub height: usize,
    pub stride: usize,
}

/// Mutable GX color and depth planes in EFB pixel order.
pub struct GxRenderTarget<'a> {
    pub width: usize,
    pub height: usize,
    /// RGBA byte view in the active format. For RGBA6, six-bit values are expanded.
    pub color: &'a mut [[u8; 4]],
    pub depth24: &'a mut [u32],
}

/// Decode one display buffer or two fields into a tightly packed RGBA8 image.
/// The second field contributes the odd-numbered rows of the output.
pub(crate) fn read_display_rgba(
    ram: &WiiRam,
    first: DisplayBuffer,
    second: Option<DisplayBuffer>,
    rgba: &mut Vec<u8>,
) -> Option<(usize, usize)> {
    if first.width == 0 || first.height == 0 {
        return None;
    }
    let width = first.width;
    let height = first
        .height
        .checked_mul(1 + usize::from(second.is_some()))?;
    let row_bytes = width.div_ceil(2).checked_mul(4)?;
    let rgba_row_bytes = width.checked_mul(4)?;
    let source = |buffer: DisplayBuffer| {
        if buffer.width != width || buffer.height != first.height || buffer.stride < row_bytes {
            return None;
        }
        let span = (buffer.height - 1)
            .checked_mul(buffer.stride)?
            .checked_add(row_bytes)?;
        ram.read_bytes(buffer.address, span)
    };
    let first_rows = source(first)?;
    let second_rows = match second {
        Some(buffer) => Some((source(buffer)?, buffer.stride)),
        None => None,
    };
    let rgba_size = rgba_row_bytes.checked_mul(height)?;
    rgba.try_reserve(rgba_size.saturating_sub(rgba.len()))
        .ok()?;
    rgba.resize(rgba_size, 0);
    for (row, output) in rgba.chunks_exact_mut(rgba_row_bytes).enumerate() {
        let (bytes, stride, line) = match second_rows {
            Some((bytes, stride)) if row & 1 != 0 => (bytes, stride, row / 2),
            Some(_) => (first_rows, first.stride, row / 2),
            None => (first_rows, first.stride, row),
        };
        let input = &bytes[line * stride..line * stride + row_bytes];
        for (pair, output) in input.chunks_exact(4).zip(output.chunks_mut(8)) {
            let [y0, cb, y1, cr] = [pair[0], pair[1], pair[2], pair[3]];
            output[..4].copy_from_slice(&yuv_to_rgba(y0, cb, cr));
            if output.len() == 8 {
                output[4..].copy_from_slice(&yuv_to_rgba(y1, cb, cr));
            }
        }
    }
    Some((width, height))
}

fn yuv_to_rgba(y: u8, cb: u8, cr: u8) -> [u8; 4] {
    let luma = 298 * (i32::from(y) - 16);
    let cb = i32::from(cb) - 128;
    let cr = i32::from(cr) - 128;
    let channel = |value: i32| ((luma + value + 128) >> 8).clamp(0, 255) as u8;
    [
        channel(409 * cr),
        channel(-100 * cb - 208 * cr),
        channel(516 * cb),
        255,
    ]
}

pub(crate) struct Framebuffer {
    color: Box<[[u8; 4]]>,
    rgba6: bool,
    stored_rgba6: bool,
    color_view_pending: bool,
    depth: Box<[u32]>,
    pub(crate) latest_display: Option<DisplayBuffer>,
    pub(crate) display_copies: u64,
}

impl Default for Framebuffer {
    fn default() -> Self {
        Self {
            color: vec![[0; 4]; WIDTH * HEIGHT].into_boxed_slice(),
            rgba6: false,
            stored_rgba6: false,
            color_view_pending: false,
            depth: vec![0; WIDTH * HEIGHT].into_boxed_slice(),
            latest_display: None,
            display_copies: 0,
        }
    }
}

impl Framebuffer {
    pub(crate) fn render_target(&mut self) -> GxRenderTarget<'_> {
        self.materialize_color_view();
        GxRenderTarget {
            width: WIDTH,
            height: HEIGHT,
            color: &mut self.color,
            depth24: &mut self.depth,
        }
    }

    pub(crate) fn set_color_format(&mut self, format: u32) {
        let rgba6 = format == 1;
        if self.rgba6 != rgba6 {
            self.rgba6 = rgba6;
            self.color_view_pending = true;
        }
    }

    fn materialize_color_view(&mut self) {
        if !self.color_view_pending {
            return;
        }
        // GX reinterprets the same 24 bits when switching between the
        // three-byte RGB view and the four-channel RGBA6 view.
        match (self.stored_rgba6, self.rgba6) {
            (false, true) => {
                for pixel in &mut self.color {
                    let [r, g, b, _] = *pixel;
                    let bits = u32::from_be_bytes([0, r, g, b]);
                    *pixel = [18, 12, 6, 0].map(|shift| expand_six(((bits >> shift) & 63) as u8));
                }
            }
            (true, false) => {
                for pixel in &mut self.color {
                    let [r, g, b, a] = pixel.map(|channel| u32::from(channel >> 2));
                    let bits = (r << 18) | (g << 12) | (b << 6) | a;
                    let [_, r, g, b] = bits.to_be_bytes();
                    *pixel = [r, g, b, 255];
                }
            }
            (false, false) => {
                // A round trip restores the RGB bits and makes the expanded alpha opaque.
                for pixel in &mut self.color {
                    pixel[3] = 255;
                }
            }
            (true, true) => {
                // Custom sinks can write arbitrary expanded bytes. A round trip canonicalizes them.
                for pixel in &mut self.color {
                    *pixel = pixel.map(quantize_rgba6);
                }
            }
        }
        self.stored_rgba6 = self.rgba6;
        self.color_view_pending = false;
    }

    pub(crate) fn copy(&mut self, bp: &[u32; 256], ram: &mut WiiRam) -> Result<(), &'static str> {
        let control = bp[0x52];
        let [left, top] = coordinates(bp[0x49]);
        let [width_last, height_last] = coordinates(bp[0x4a]);
        if left >= WIDTH || top >= HEIGHT {
            return Ok(());
        }
        let width = (width_last + 1).min(WIDTH - left);
        let height = (height_last + 1).min(HEIGHT - top);
        let stride = ((bp[0x4d] & 0x3ff) as usize) << 5;
        let format = bp[0x43] & 7;

        if stride != 0 && control & COPY_TO_DISPLAY == 0 {
            self.copy_color_texture(bp, [left, top], [width, height], stride, ram)?;
        } else if stride != 0 {
            if control & (3 << 12) != 0 {
                return Err("frame-to-field copy");
            }
            if format >= 3 {
                return Err("depth-only or unsupported pixel format");
            }
            let scale = (bp[0x4e] & 0x1ff) as usize;
            let (scale_num, scale_den) = display_scale(control, scale);
            if scale_num == 0 || scale_den == 0 {
                return Err("invalid vertical scale");
            }
            let display_height = (height - 1) * scale_num / scale_den + 1;
            if display_height > 1024 {
                return Err("display height exceeds the video interface range");
            }
            let row_bytes = width.div_ceil(2) * 4;
            if row_bytes > stride {
                return Err("display stride is shorter than a row");
            }
            let address = (bp[0x4b] & 0x00ff_ffff) << 5;
            let bytes = (display_height - 1) * stride + row_bytes;
            let target = ram
                .dma_bytes(address, bytes)
                .ok_or("unmapped display buffer")?;
            self.materialize_color_view();
            let filter = filter_weights(bp[0x53], bp[0x54]);
            let gamma = [1.0, 1.7, 2.2, 2.2][((control >> 7) & 3) as usize];
            let gamma_lut: [u8; 256] = std::array::from_fn(|index| {
                ((index as f32 / 255.0).powf(1.0 / gamma) * 255.0).round() as u8
            });
            for line in 0..display_height {
                let y = top + (line * scale_den / scale_num).min(height - 1);
                let above = y
                    .saturating_sub(1)
                    .max(if control & 1 != 0 { top } else { 0 });
                let below = (y + 1).min(if control & 2 != 0 {
                    top + height - 1
                } else {
                    HEIGHT - 1
                });
                let row = &mut target[line * stride..line * stride + row_bytes];
                for (pair, output) in row.chunks_exact_mut(4).enumerate() {
                    let x = left + pair * 2;
                    let other = (x + 1).min(left + width - 1);
                    let sample = |column: usize| {
                        self.filtered_rgb(column, [above, y, below], filter)
                            .map(|sample| gamma_lut[usize::from(sample)])
                    };
                    let [y0, u0, v0] = yuv(sample(x));
                    let [y1, u1, v1] = yuv(sample(other));
                    output.copy_from_slice(&[
                        y0,
                        (u16::from(u0) + u16::from(u1)).div_ceil(2) as u8,
                        y1,
                        (u16::from(v0) + u16::from(v1)).div_ceil(2) as u8,
                    ]);
                }
            }
            self.latest_display = Some(DisplayBuffer {
                address,
                width,
                height: display_height,
                stride,
            });
            self.display_copies = self.display_copies.wrapping_add(1);
        }

        if control & COPY_CLEAR != 0 {
            let color_write = bp[0x41] & 8 != 0;
            let alpha_write = format == 1 && bp[0x41] & 16 != 0;
            if color_write || alpha_write {
                self.materialize_color_view();
            }
            let [alpha, red] = (bp[0x4f] as u16).to_be_bytes();
            let [green, blue] = (bp[0x50] as u16).to_be_bytes();
            let mut clear = [red, green, blue, alpha];
            if format == 1 {
                clear = clear.map(quantize_rgba6);
            } else if format == 2 {
                clear = [
                    (red & 0xf8) | (red >> 5),
                    (green & 0xfc) | (green >> 6),
                    (blue & 0xf8) | (blue >> 5),
                    255,
                ];
            }
            let depth = bp[0x51]
                & if format == 2 {
                    0x00ff_ff00
                } else {
                    0x00ff_ffff
                };
            for row in top..top + height {
                let range = row * WIDTH + left..row * WIDTH + left + width;
                if bp[0x40] & 0x10 != 0 {
                    self.depth[range.clone()].fill(depth);
                }
                for pixel in &mut self.color[range] {
                    if color_write {
                        pixel[..3].copy_from_slice(&clear[..3]);
                    }
                    if alpha_write {
                        pixel[3] = clear[3];
                    }
                }
            }
        }
        Ok(())
    }

    fn copy_color_texture(
        &mut self,
        bp: &[u32; 256],
        [left, top]: [usize; 2],
        [width, height]: [usize; 2],
        stride: usize,
        ram: &mut WiiRam,
    ) -> Result<(), &'static str> {
        let control = bp[0x52];
        let rgba8 = match texture_copy_format(control) {
            4 => false,
            6 => true,
            _ => return Err("unsupported EFB texture copy format"),
        };
        if bp[0x43] & 7 > 1 || bp[0] & (1 << 9) != 0 {
            return Err("EFB texture copy requires an RGB8 or RGBA6 non-multisampled source");
        }
        if control & (7 << 7 | 3 << 12) != 0 {
            return Err("EFB texture copy gamma, half-scale or frame-to-field mode");
        }
        if control & (3 << 15) == 3 << 15 {
            return Err("unsupported EFB texture copy intensity conversion");
        }

        // Both formats use 4x4 tiles. RGB565 stores a single plane of
        // big-endian words; RGBA8 stores the AR plane followed by GB.
        // BP gives the stride between tile rows, including padding or overlap.
        let tile_bytes = if rgba8 { 64 } else { 32 };
        let tiles_wide = width.div_ceil(4);
        let tiles_high = height.div_ceil(4);
        let row_bytes = tiles_wide * tile_bytes;
        let address = (bp[0x4b] & 0x00ff_ffff) << 5;
        let span = (tiles_high - 1) * stride + row_bytes;
        let target = ram
            .dma_bytes(address, span)
            .ok_or("unmapped EFB texture copy destination")?;
        self.materialize_color_view();
        let has_alpha = bp[0x43] & 7 == 1;
        let weights = filter_weights(bp[0x53], bp[0x54]);
        let first_row = if control & 1 != 0 { top } else { 0 };
        let last_row = if control & 2 != 0 {
            top + height - 1
        } else {
            HEIGHT - 1
        };
        for tile_y in 0..tiles_high {
            let rows: [[usize; 3]; 4] = std::array::from_fn(|line| {
                let y = top + tile_y * 4 + line;
                [y.saturating_sub(1), y, y + 1].map(|y| y.clamp(first_row, last_row))
            });
            let start = tile_y * stride;
            for (tile_x, tile) in target[start..start + row_bytes]
                .chunks_exact_mut(tile_bytes)
                .enumerate()
            {
                if rgba8 {
                    // The GX copy filter affects RGB only. RGBA6 contributes
                    // alpha from the center row; RGB8 contributes opaque alpha.
                    let (ar, gb) = tile.split_at_mut(32);
                    for (row, rows) in rows.into_iter().enumerate() {
                        for column in 0..4 {
                            let x = (left + tile_x * 4 + column).min(WIDTH - 1);
                            let [red, green, blue] = self.filtered_rgb(x, rows, weights);
                            let alpha = if has_alpha {
                                self.color[rows[1] * WIDTH + x][3]
                            } else {
                                255
                            };
                            let offset = 2 * (row * 4 + column);
                            ar[offset..offset + 2].copy_from_slice(&[alpha, red]);
                            gb[offset..offset + 2].copy_from_slice(&[green, blue]);
                        }
                    }
                    continue;
                }
                for (rows, line) in rows.into_iter().zip(tile.chunks_exact_mut(8)) {
                    for (column, word) in line.chunks_exact_mut(2).enumerate() {
                        let x = (left + tile_x * 4 + column).min(WIDTH - 1);
                        let [r, g, b] = self.filtered_rgb(x, rows, weights).map(u16::from);
                        let packed = ((r >> 3) << 11) | ((g >> 2) << 5) | (b >> 3);
                        word.copy_from_slice(&packed.to_be_bytes());
                    }
                }
            }
        }
        Ok(())
    }

    fn filtered_rgb(&self, column: usize, rows: [usize; 3], weights: [u16; 3]) -> [u8; 3] {
        let pixels = rows.map(|row| self.color[row * WIDTH + column]);
        std::array::from_fn(|channel| {
            let sum: u32 = pixels
                .iter()
                .zip(weights)
                .map(|(pixel, weight)| u32::from(pixel[channel]) * u32::from(weight))
                .sum();
            ((sum >> 6) & 0x1ff).min(255) as u8
        })
    }
}

fn expand_six(value: u8) -> u8 {
    (value << 2) | (value >> 4)
}

pub(crate) fn quantize_rgba6(value: u8) -> u8 {
    expand_six(value >> 2)
}

fn coordinates(value: u32) -> [usize; 2] {
    [(value & 0x3ff) as usize, ((value >> 10) & 0x3ff) as usize]
}

fn texture_copy_format(control: u32) -> u32 {
    // Copy-format bit 3 is the high bit of the format code.
    ((control >> 4) & 7) | (control & 8)
}

fn display_scale(control: u32, scale: usize) -> (usize, usize) {
    if control & (1 << 10) != 0 {
        (256, scale)
    } else {
        (scale, 256)
    }
}

fn filter_weights(low: u32, high: u32) -> [u16; 3] {
    let values = [
        low,
        low >> 6,
        low >> 12,
        low >> 18,
        high,
        high >> 6,
        high >> 12,
    ]
    .map(|value| (value & 63) as u16);
    [
        values[0] + values[1],
        values[2] + values[3] + values[4],
        values[5] + values[6],
    ]
}

fn yuv([red, green, blue]: [u8; 3]) -> [u8; 3] {
    let [r, g, b] = [red, green, blue].map(i32::from);
    [
        ((66 * r + 129 * g + 25 * b + 128) / 256 + 16) as u8,
        ((-38 * r - 74 * g + 112 * b + 128).div_euclid(256) + 128) as u8,
        ((112 * r - 94 * g - 18 * b + 128).div_euclid(256) + 128) as u8,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gx_texture::GxTexture;

    #[test]
    fn coalesces_format_switches_without_changing_the_public_expanded_pixels() {
        let mut framebuffer = Framebuffer::default();
        let authored_rgb = [18, 52, 86, 7];
        let authored_rgba6 = [17, 143, 70, 90];
        let target = framebuffer.render_target();
        target.color[0] = authored_rgb;
        target.depth24[0] = 0x123456;
        framebuffer.set_color_format(0);
        assert_eq!(framebuffer.render_target().color[0], authored_rgb);

        for format in [1, 0, 1, 0] {
            framebuffer.set_color_format(format);
        }
        let target = framebuffer.render_target();
        assert_eq!(target.color[0], [18, 52, 86, 255]);
        assert_eq!(target.color[1], [0, 0, 0, 255]);
        assert_eq!(target.depth24[0], 0x123456);

        for format in [1, 0, 1] {
            framebuffer.set_color_format(format);
        }
        let target = framebuffer.render_target();
        assert_eq!(target.color[0], [16, 142, 69, 89]);
        target.color[0] = authored_rgba6;
        framebuffer.set_color_format(1);
        assert_eq!(framebuffer.render_target().color[0], authored_rgba6);

        framebuffer.set_color_format(0);
        framebuffer.set_color_format(1);
        assert_eq!(framebuffer.render_target().color[0], [16, 142, 69, 89]);
        framebuffer.render_target().color[0] = authored_rgba6;
        for format in [0, 1, 0] {
            framebuffer.set_color_format(format);
        }
        assert_eq!(framebuffer.render_target().color[0], [18, 52, 86, 255]);
    }

    #[test]
    fn observes_pending_format_before_efb_reads_and_independent_clear_masks() {
        let mut ram = WiiRam::default();
        for (copy_control, stride, expected_word) in [
            (0, 0, None),
            (4 << 4, 1, Some(0x1468_1468)),
            (COPY_TO_DISPLAY, 1, Some(0x6273_624e)),
        ] {
            for (mask, expected_pixel) in [(8, [16, 52, 85, 89]), (16, [16, 142, 69, 243])] {
                let mut framebuffer = Framebuffer::default();
                let target = framebuffer.render_target();
                target.color[..2].fill([18, 52, 86, 7]);
                target.depth24[..2].fill(0x654321);
                for format in [1, 0, 1] {
                    framebuffer.set_color_format(format);
                }

                let address = 0x2000;
                assert!(ram.write(address, 4, 0));
                let mut bp = [0; 256];
                bp[0x40] = 16;
                bp[0x41] = mask;
                bp[0x43] = 1;
                bp[0x4a] = 1;
                bp[0x4b] = address >> 5;
                bp[0x4d] = stride;
                bp[0x4e] = 256;
                bp[0x4f] = 0xf012;
                bp[0x50] = 0x3456;
                bp[0x51] = 0x123456;
                bp[0x52] = copy_control | COPY_CLEAR;
                bp[0x53] = (32 << 12) | (32 << 18);
                framebuffer.copy(&bp, &mut ram).unwrap();

                assert_eq!(ram.read(address, 4), Some(expected_word.unwrap_or(0)));
                let target = framebuffer.render_target();
                assert_eq!(target.color[..2], [expected_pixel; 2]);
                assert_eq!(target.depth24[..2], [0x123456; 2]);
            }
        }
    }

    #[test]
    #[ignore = "device-free benchmark; run with cargo test --release bench_efb_format_switches -- --ignored --nocapture"]
    fn bench_efb_format_switches() {
        use std::{hint::black_box, time::Instant};

        let mut framebuffer = Framebuffer::default();
        const SWITCHES: usize = 128;
        for observe_every_switch in [true, false] {
            framebuffer.render_target().color.fill([18, 52, 86, 7]);
            let start = Instant::now();
            for switch in 0..SWITCHES {
                framebuffer.set_color_format(black_box(1 - (switch & 1) as u32));
                if observe_every_switch {
                    black_box(framebuffer.render_target().color);
                }
            }
            let pixels = black_box(framebuffer.render_target().color);
            let elapsed = start.elapsed();
            assert!(pixels.iter().all(|pixel| *pixel == [18, 52, 86, 255]));
            println!(
                "{SWITCHES} RGB8/RGBA6 switches, materialize every switch={observe_every_switch}: {elapsed:?}"
            );
        }
    }

    #[test]
    fn describes_xfb_scale_even_with_a_zero_divisor() {
        let mut bp = [0; 256];
        bp[0x52] = COPY_TO_DISPLAY | (1 << 10);
        let diagnostic = GxEfbCopyError::from_bp("invalid vertical scale", &bp).to_string();
        assert!(diagnostic.contains("source=RGB8/Z24(0) target=XFB/YUYV"));
        assert!(diagnostic.contains("scale=256/0 scale_bp=0x000"));

        bp[0x4e] = 384;
        let diagnostic = GxEfbCopyError::from_bp("unmapped display buffer", &bp).to_string();
        assert!(diagnostic.contains("scale=256/384 scale_bp=0x180"));
    }

    #[test]
    fn decodes_packed_rows_with_padding_and_an_odd_pixel_count() {
        let mut ram = WiiRam::default();
        let display = DisplayBuffer {
            address: 0x9000_1000,
            width: 3,
            height: 2,
            stride: 12,
        };
        ram.dma_bytes(display.address, 20)
            .unwrap()
            .copy_from_slice(&[
                16, 128, 235, 128, 82, 90, 0, 240, 1, 2, 3, 4, 235, 128, 16, 128, 16, 128, 235, 128,
            ]);
        let mut rgba = Vec::with_capacity(32);
        let original = rgba.as_ptr();
        assert_eq!(
            read_display_rgba(&ram, display, None, &mut rgba),
            Some((3, 2))
        );
        assert_eq!(rgba.as_ptr(), original);
        assert_eq!(
            rgba,
            [
                0, 0, 0, 255, 255, 255, 255, 255, 255, 1, 0, 255, 255, 255, 255, 255, 0, 0, 0, 255,
                0, 0, 0, 255,
            ]
        );
        let previous_frame = rgba.clone();
        let invalid = DisplayBuffer {
            address: 0x13ff_fff0,
            ..display
        };
        assert_eq!(
            read_display_rgba(&ram, display, Some(invalid), &mut rgba),
            None
        );
        assert_eq!(rgba, previous_frame);
    }

    #[test]
    fn copies_scaled_display_rows_before_clearing_without_touching_stride_padding() {
        let mut ram = WiiRam::default();
        let mut framebuffer = Framebuffer::default();
        let mut bp = [0; 256];
        bp[0x40] = 0x10;
        bp[0x41] = 8;
        bp[0x4a] = 1 | (1 << 10);
        bp[0x4b] = 0x100;
        bp[0x4d] = 1;
        bp[0x4e] = 0x80; // Inverse scale gives two output lines per source line.
        bp[0x4f] = 0xff;
        bp[0x51] = 0x123456;
        bp[0x52] = COPY_TO_DISPLAY | COPY_CLEAR | (1 << 10);
        bp[0x53] = (32 << 12) | (32 << 18);
        ram.dma_bytes(0x2000, 96).unwrap().fill(0xaa);

        framebuffer.copy(&bp, &mut ram).unwrap();
        let expected = DisplayBuffer {
            address: 0x2000,
            width: 2,
            height: 3,
            stride: 32,
        };
        assert_eq!(framebuffer.latest_display, Some(expected));
        assert_eq!(framebuffer.display_copies, 1);
        assert_eq!(
            ram.read_bytes(0x2000, 4),
            Some([16, 128, 16, 128].as_slice())
        );
        assert_eq!(framebuffer.depth[WIDTH + 1], 0x123456);
        assert_eq!(framebuffer.depth[WIDTH + 2], 0);

        bp[0x52] &= !COPY_CLEAR;
        framebuffer.copy(&bp, &mut ram).unwrap();
        for row in [0x2000, 0x2020, 0x2040] {
            assert_eq!(ram.read_bytes(row, 4), Some([82, 90, 82, 240].as_slice()));
            assert_eq!(ram.read(row + 4, 4), Some(0xaaaa_aaaa));
        }
    }

    #[test]
    fn copies_rgb565_to_padded_tiles_before_clearing_the_efb() {
        let mut ram = WiiRam::default();
        let mut framebuffer = Framebuffer::default();
        let address = 0x1000_2000;
        ram.dma_bytes(address, 192).unwrap().fill(0xaa);
        framebuffer.color.fill([0, 0, 255, 255]);
        for (x, y, pixel) in [
            (2, 3, [255, 0, 0, 255]),
            (5, 3, [0, 255, 0, 255]),
            (6, 3, [255, 255, 255, 255]),
            (7, 3, [255, 255, 0, 255]),
            (2, 4, [255, 0, 255, 255]),
            (2, 7, [0, 255, 255, 255]),
            (2, 8, [128, 0, 0, 255]),
        ] {
            framebuffer.color[y * WIDTH + x] = pixel;
        }

        let mut bp = [0; 256];
        bp[0x40] = 0x10;
        bp[0x41] = 8;
        bp[0x49] = 2 | (3 << 10);
        bp[0x4a] = 4 | (4 << 10);
        bp[0x4b] = address >> 5;
        bp[0x4d] = 3;
        bp[0x51] = 0x34_5678;
        bp[0x52] = COPY_CLEAR | (4 << 4);
        bp[0x53] = (32 << 12) | (32 << 18);
        framebuffer.copy(&bp, &mut ram).unwrap();

        for (offset, expected) in [
            (0, 0xf800),
            (6, 0x07e0),
            (8, 0xf81f),
            (32, 0xffff),
            (34, 0xffe0),
            (96, 0x07ff),
            (104, 0x8000),
        ] {
            assert_eq!(
                ram.read(address + offset, 2),
                Some(expected),
                "offset {offset}"
            );
        }
        assert_eq!(ram.read_bytes(address + 64, 32), Some(&[0xaa; 32][..]));
        assert_eq!(ram.read_bytes(address + 160, 32), Some(&[0xaa; 32][..]));
        assert_eq!(framebuffer.color[3 * WIDTH + 2][..3], [0; 3]);
        assert_eq!(framebuffer.depth[3 * WIDTH + 2], 0x34_5678);
        assert_eq!(framebuffer.color[3 * WIDTH + 7], [255, 255, 0, 255]);
        assert_eq!(framebuffer.latest_display, None);
        assert_eq!(framebuffer.display_copies, 0);

        // A 32-byte stride overlaps this 64-byte encoded row. The next tile row wins.
        bp[0x4d] = 1;
        bp[0x52] &= !COPY_CLEAR;
        framebuffer.color[3 * WIDTH + 6] = [255, 255, 255, 255];
        framebuffer.color[7 * WIDTH + 2] = [0, 255, 255, 255];
        framebuffer.copy(&bp, &mut ram).unwrap();
        assert_eq!(ram.read(address + 32, 2), Some(0x07ff));
    }

    #[test]
    fn applies_the_efb_texture_copy_filter_and_preserves_ram_on_rejection() {
        let mut ram = WiiRam::default();
        let mut framebuffer = Framebuffer::default();
        for (y, pixel) in [
            (2, [255, 0, 0, 255]),
            (3, [0, 255, 0, 255]),
            (4, [0, 0, 255, 255]),
        ] {
            framebuffer.color[y * WIDTH + 2] = pixel;
        }

        let address = 0x2000;
        let mut bp = [0; 256];
        bp[0x49] = 2 | (3 << 10);
        bp[0x4b] = address >> 5;
        bp[0x4d] = 1;
        bp[0x52] = 4 << 4;
        bp[0x53] = 12 | (4 << 6) | (8 << 12) | (12 << 18);
        bp[0x54] = 12 | (7 << 6) | (9 << 12);
        framebuffer.copy(&bp, &mut ram).unwrap();
        assert_eq!(ram.read(address, 2), Some(0x3be7));
        bp[0x52] |= 3;
        framebuffer.copy(&bp, &mut ram).unwrap();
        assert_eq!(ram.read(address, 2), Some(0x07e0));

        bp[0x52] |= 1 << 9;
        assert_eq!(
            framebuffer.copy(&bp, &mut ram),
            Err("EFB texture copy gamma, half-scale or frame-to-field mode")
        );
        assert_eq!(ram.read(address, 2), Some(0x07e0));

        let bank_edge = 0x017f_ffe0;
        ram.dma_bytes(bank_edge, 32).unwrap().fill(0x44);
        bp[0x49] = 0;
        bp[0x4a] = 4;
        bp[0x4b] = bank_edge >> 5;
        bp[0x52] &= !(1 << 9);
        assert_eq!(
            framebuffer.copy(&bp, &mut ram),
            Err("unmapped EFB texture copy destination")
        );
        assert_eq!(ram.read_bytes(bank_edge, 32), Some(&[0x44; 32][..]));
    }

    #[test]
    fn copies_rgba6_to_rgba8_planes_with_unfiltered_alpha_and_bp_stride() {
        let mut ram = WiiRam::default();
        let address = 0x2000;
        ram.dma_bytes(address, 320).unwrap().fill(0xaa);
        let mut framebuffer = Framebuffer::default();
        framebuffer.set_color_format(1);
        let target = framebuffer.render_target();
        target.color.fill([0, 0, 65, 130]);
        for (x, y, pixel) in [
            (2, 2, [255, 0, 0, 4]),
            (2, 3, [0, 255, 0, 73]),
            (2, 4, [0, 0, 255, 203]),
            (6, 3, [0, 0, 65, 77]),
            (7, 3, [0, 0, 65, 81]),
            (2, 7, [81, 0, 0, 117]),
            (2, 8, [0, 0, 255, 255]),
        ] {
            target.color[y * WIDTH + x] = pixel;
        }

        let mut bp = [0; 256];
        bp[0x43] = 1;
        bp[0x49] = 2 | (3 << 10);
        bp[0x4a] = 4 | (4 << 10);
        bp[0x4b] = address >> 5;
        bp[0x4d] = 5;
        bp[0x52] = (6 << 4) | 2; // Clamp the rows at the bottom of the source.
        bp[0x53] = 16 | (32 << 18);
        bp[0x54] = 16 << 6;
        framebuffer.copy(&bp, &mut ram).unwrap();

        let copied = ram.read_bytes(address, 320).unwrap();
        assert_eq!(&copied[..2], &[73, 63]);
        assert_eq!(&copied[32..34], &[127, 63]);
        assert_eq!(&copied[64..68], &[77, 0, 81, 0]);
        assert_eq!(&copied[128..160], &[0xaa; 32]);
        assert_eq!(&copied[160..162], &[117, 60]);
        assert_eq!(&copied[192..194], &[0, 16]);
        assert_eq!(&copied[184..186], &[117, 81]);
        assert_eq!(&copied[216..218], &[0, 0]);
        assert_eq!(&copied[288..], &[0xaa; 32]);

        // The title allocates a tightly packed image, so load that stride
        // through the same sampler used by GX drawing.
        bp[0x4d] = 4;
        framebuffer.copy(&bp, &mut ram).unwrap();
        bp[0x88] = bp[0x4a] | (6 << 20);
        bp[0x94] = bp[0x4b];
        let image = GxTexture::from_bp(&bp, 0, &ram).unwrap();
        assert_eq!(image.sample_nearest(0, 0), [63, 127, 63, 73]);
        assert_eq!(image.sample_nearest(4 << 7, 0), [0, 0, 65, 77]);
        assert_eq!(image.sample_nearest(0, 4 << 7), [60, 0, 16, 117]);
        assert_eq!(framebuffer.display_copies, 0);
    }

    #[test]
    fn copies_opaque_rgb8_at_the_efb_edge_and_rejects_partial_rgba8_tiles() {
        let mut ram = WiiRam::default();
        let mut framebuffer = Framebuffer::default();
        framebuffer.color[WIDTH * HEIGHT - 1] = [17, 83, 199, 0];
        let address = 0x2000;
        let mut bp = [0; 256];
        bp[0x49] = (WIDTH as u32 - 1) | ((HEIGHT as u32 - 1) << 10);
        bp[0x4a] = 4 | (4 << 10);
        bp[0x4b] = address >> 5;
        bp[0x4d] = 2;
        bp[0x52] = 6 << 4;
        bp[0x53] = (32 << 12) | (32 << 18);
        framebuffer.copy(&bp, &mut ram).unwrap();
        let copied = ram.read_bytes(address, 64).unwrap();
        assert!(copied[..32].chunks_exact(2).all(|word| word == [255, 17]));
        assert!(copied[32..].chunks_exact(2).all(|word| word == [83, 199]));

        let bank_edge = 0x017f_ffe0;
        ram.dma_bytes(bank_edge, 32).unwrap().fill(0x44);
        bp[0x4b] = bank_edge >> 5;
        assert_eq!(
            framebuffer.copy(&bp, &mut ram),
            Err("unmapped EFB texture copy destination")
        );
        assert_eq!(ram.read_bytes(bank_edge, 32), Some(&[0x44; 32][..]));
    }
}
