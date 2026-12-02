// SPDX-License-Identifier: GPL-3.0-or-later

use crate::{
    gx_framebuffer::{Framebuffer, GxEfbCopyError},
    gx_tev::GxTevRegisters,
    gx_texture::{GxTlut, GxTlutLoadError},
    gx_vertex::{GxDraw, GxDrawSink, GxTopology, GxVertex, GxVertexError, VertexLayout},
    memory::WiiRam,
    pixel_engine::PixelEngine,
};

const BP_MASK: usize = 0xfe;
const ALL_BP_BITS: u32 = 0x00ff_ffff;

/// First graphics operation the headless decoder could not execute.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GxDecodeError {
    Opcode(u8),
    XfRange { address: u16, words: usize },
    XfSource { address: u32, words: usize },
    DisplayListSource { address: u32, bytes: usize },
    IncompleteDisplayList { address: u32, offset: usize },
    NestedDisplayList,
    EfbCopy(GxEfbCopyError),
    TlutLoad(GxTlutLoadError),
    Vertex { opcode: u8, error: GxVertexError },
    DrawRequiresRenderer { topology: GxTopology, vertices: u16 },
    DrawRejected(&'static str),
}

impl std::fmt::Display for GxDecodeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::Opcode(opcode) => write!(formatter, "unsupported GX opcode {opcode:#04x}"),
            Self::XfRange { address, words } => {
                write!(
                    formatter,
                    "unsupported GX XF load at {address:#06x} ({words} words)"
                )
            }
            Self::XfSource { address, words } => {
                write!(
                    formatter,
                    "unmapped GX XF source at {address:#010x} ({words} words)"
                )
            }
            Self::DisplayListSource { address, bytes } => {
                write!(
                    formatter,
                    "unmapped GX display list at {address:#010x} ({bytes} bytes)"
                )
            }
            Self::IncompleteDisplayList { address, offset } => {
                write!(
                    formatter,
                    "incomplete GX display list command at {address:#010x} + {offset:#x}"
                )
            }
            Self::NestedDisplayList => write!(formatter, "nested GX display list"),
            Self::EfbCopy(error) => error.fmt(formatter),
            Self::TlutLoad(error) => error.fmt(formatter),
            Self::Vertex { opcode, error } => write!(formatter, "GX draw {opcode:#04x}: {error}"),
            Self::DrawRequiresRenderer { topology, vertices } => {
                write!(
                    formatter,
                    "decoded a GX {topology:?} draw with {vertices} vertices and no renderer"
                )
            }
            Self::DrawRejected(reason) => {
                write!(formatter, "GX renderer rejected the draw: {reason}")
            }
        }
    }
}

/// Graphics FIFO activity since initialization of the command decoder.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GxActivity {
    pub draw_packets: u64,
    pub accepted_draws: u64,
    pub submitted_vertices: u64,
    pub display_copies: u64,
}

pub(crate) struct GxCommands {
    cp: [u32; 256],
    bp: [u32; 256],
    tev_registers: GxTevRegisters,
    tlut: GxTlut,
    xf: Box<[u32]>,
    pub(crate) framebuffer: Framebuffer,
    pending: Vec<u8>,
    draw_vertices: Vec<GxVertex>,
    draw_sink: Option<Box<dyn GxDrawSink>>,
    activity: GxActivity,
    pub(crate) error: Option<GxDecodeError>,
}

impl Default for GxCommands {
    fn default() -> Self {
        let mut bp = [0; 256];
        bp[BP_MASK] = ALL_BP_BITS;
        Self {
            cp: [0; 256],
            bp,
            tev_registers: GxTevRegisters::default(),
            tlut: GxTlut::default(),
            xf: vec![0; 0x1058].into_boxed_slice(),
            framebuffer: Framebuffer::default(),
            pending: Vec::new(),
            draw_vertices: Vec::new(),
            draw_sink: None,
            activity: GxActivity::default(),
            error: None,
        }
    }
}

impl GxCommands {
    pub(crate) fn reset_stream(&mut self) {
        self.pending.clear();
        self.error = None;
    }

    pub(crate) fn set_draw_sink(&mut self, sink: Box<dyn GxDrawSink>) {
        self.draw_sink = Some(sink);
    }

    pub(crate) fn activity(&self) -> GxActivity {
        GxActivity {
            display_copies: self.framebuffer.display_copies,
            ..self.activity
        }
    }

    pub(crate) fn push_burst(
        &mut self,
        burst: [u8; 32],
        pixel: &mut PixelEngine,
        ram: &mut WiiRam,
    ) {
        if self.error.is_some() {
            return;
        }
        let mut pending = std::mem::take(&mut self.pending);
        pending.extend_from_slice(&burst);
        match self.decode(&pending, pixel, ram, false) {
            Ok(consumed) => {
                pending.drain(..consumed);
            }
            Err(error) => {
                pending.clear();
                self.error = Some(error);
            }
        }
        self.pending = pending;
    }

    fn decode(
        &mut self,
        input: &[u8],
        pixel: &mut PixelEngine,
        ram: &mut WiiRam,
        in_display_list: bool,
    ) -> Result<usize, GxDecodeError> {
        let mut consumed = 0;
        while let command @ [opcode, ..] = &input[consumed..] {
            if (0x80..=0xbf).contains(opcode) {
                let Some(packet_size) = self.decode_draw(command, ram)? else {
                    break;
                };
                consumed += packet_size;
                continue;
            }
            let size = match *opcode {
                0x00 | 0x48 => 1,
                0x08 => 6,
                0x10 if command.len() < 5 => break,
                0x10 => 5 + 4 * (usize::from(command[2] & 15) + 1),
                0x20 | 0x28 | 0x30 | 0x38 | 0x61 => 5,
                0x40 => 9,
                other => return Err(GxDecodeError::Opcode(other)),
            };
            if command.len() < size {
                break;
            }
            match *opcode {
                0x08 => self.cp[usize::from(command[1])] = word(&command[2..6]),
                0x10 => {
                    let address = u16::from_be_bytes([command[3], command[4]]);
                    write_xf(&mut self.xf, address, &command[5..size])?;
                }
                0x20 | 0x28 | 0x30 | 0x38 => {
                    let array = 8 + usize::from(*opcode >> 3);
                    let descriptor = word(&command[1..5]);
                    let index = descriptor >> 16;
                    let address = (descriptor & 0x0fff) as u16;
                    let words = ((descriptor >> 12) & 15) as usize + 1;
                    let base = self.cp[0xa0 + array] & 0x1fff_ffff;
                    let stride = self.cp[0xb0 + array] & 0xff;
                    let source = base + stride * index;
                    let bytes =
                        ram.read_bytes(source, words * 4)
                            .ok_or(GxDecodeError::XfSource {
                                address: source,
                                words,
                            })?;
                    write_xf(&mut self.xf, address, bytes)?;
                }
                0x40 => {
                    if in_display_list {
                        return Err(GxDecodeError::NestedDisplayList);
                    }
                    let address = word(&command[1..5]) & 0x1fff_ffe0;
                    let bytes = (word(&command[5..9]) & !31) as usize;
                    if bytes != 0 {
                        let list = ram
                            .read_bytes(address, bytes)
                            .ok_or(GxDecodeError::DisplayListSource { address, bytes })?
                            .to_vec();
                        let offset = self.decode(&list, pixel, ram, true)?;
                        if offset != bytes {
                            return Err(GxDecodeError::IncompleteDisplayList { address, offset });
                        }
                    }
                }
                0x61 => {
                    let register = usize::from(command[1]);
                    let mask = self.bp[BP_MASK];
                    let value = (self.bp[register] & !mask) | (word(&command[1..5]) & mask);
                    self.bp[register] = value;
                    if register != BP_MASK {
                        self.bp[BP_MASK] = ALL_BP_BITS;
                    }
                    match register {
                        0x43 => self.framebuffer.set_color_format(value & 7),
                        0x45 if value & 0xff == 2 => pixel.finish(),
                        0x47 | 0x48 => pixel.set_token(value as u16, register == 0x48),
                        0x52 => self.framebuffer.copy(&self.bp, ram).map_err(|reason| {
                            GxDecodeError::EfbCopy(GxEfbCopyError::from_bp(reason, &self.bp))
                        })?,
                        0x65 => self
                            .tlut
                            .load(self.bp[0x64], value, ram)
                            .map_err(GxDecodeError::TlutLoad)?,
                        0xe0..=0xe7 => {
                            self.tev_registers.write_bp(command[1], value);
                        }
                        _ => {}
                    }
                }
                _ => {} // NOP or invalidate the unused vertex cache.
            }
            consumed += size;
        }
        Ok(consumed)
    }

    fn decode_draw(
        &mut self,
        command: &[u8],
        ram: &WiiRam,
    ) -> Result<Option<usize>, GxDecodeError> {
        let [opcode, high, low, ..] = *command else {
            return Ok(None);
        };
        let count = u16::from_be_bytes([high, low]);
        if count == 0 {
            return Ok(Some(3));
        }
        let vertex_error = |error| GxDecodeError::Vertex { opcode, error };
        let layout =
            VertexLayout::from_cp(&self.cp, usize::from(opcode & 7)).map_err(vertex_error)?;
        let size = 3 + layout.packed_len * usize::from(count);
        let Some(vertices) = command.get(3..size) else {
            return Ok(None);
        };
        self.activity.draw_packets += 1;
        layout
            .decode(vertices, count, &self.cp, ram, &mut self.draw_vertices)
            .map_err(vertex_error)?;
        let topology = GxTopology::from_opcode(opcode);
        let sink = self
            .draw_sink
            .as_mut()
            .ok_or(GxDecodeError::DrawRequiresRenderer {
                topology,
                vertices: count,
            })?;
        sink.draw(GxDraw {
            topology,
            vertices: &self.draw_vertices,
            bp: &self.bp,
            tev_registers: &self.tev_registers,
            xf: &self.xf,
            guest_ram: Some(ram),
            tlut: Some(&self.tlut),
            target: self.framebuffer.render_target(),
        })
        .map_err(GxDecodeError::DrawRejected)?;
        self.activity.accepted_draws += 1;
        self.activity.submitted_vertices += u64::from(count);
        Ok(Some(size))
    }
}

fn write_xf(xf: &mut [u32], address: u16, input: &[u8]) -> Result<(), GxDecodeError> {
    let words = input.len() / 4;
    let start = usize::from(address);
    let registers = xf
        .get_mut(start..start + words)
        .ok_or(GxDecodeError::XfRange { address, words })?;
    for (register, value) in registers.iter_mut().zip(input.chunks_exact(4)) {
        *register = word(value);
    }
    Ok(())
}

fn word(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes.try_into().expect("GX word is four bytes"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{gx_software::GxSoftwareRenderer, gx_tev::GxTevStage};
    use std::sync::{Arc, Mutex};

    #[test]
    fn reports_the_effective_masked_texture_copy_state_on_failure() {
        let mut gx = GxCommands::default();
        let mut pixel = PixelEngine::default();
        let mut ram = WiiRam::default();
        let mut fifo = Vec::new();
        for (register, value) in [
            (0_u32, 1 << 9),
            (0x43, 1),
            (0x49, 610 | (510 << 10)),
            (0x4a, 99 | (30 << 10)),
            (0x4b, 0x1000_2000 >> 5),
            (0x4d, 3),
            (0x4e, 0x180),
            (0x53, 16 | (32 << 18)),
            (0x54, 16 << 6),
            (0xfe, 0x0000_0fff),
            // The BP mask suppresses the XFB bit of this command.
            (0x52, (1 << 14) | (1 << 11) | (1 << 9) | 0x48 | 3),
        ] {
            fifo.push(0x61);
            fifo.extend_from_slice(&((register << 24) | value).to_be_bytes());
        }
        fifo.resize(fifo.len().div_ceil(32) * 32, 0);
        for burst in fifo.chunks_exact(32) {
            gx.push_burst(burst.try_into().unwrap(), &mut pixel, &mut ram);
        }

        let Some(GxDecodeError::EfbCopy(error)) = gx.error else {
            panic!("expected EFB copy diagnostic, got {:?}", gx.error);
        };
        assert_eq!(error.reason, "unsupported EFB texture copy format");
        let diagnostic = error.to_string();
        for expected in [
            "source=RGBA6/Z24(1) target=texture/GB8(0xc)",
            "origin=610,510 size=100x31 clipped=30x18",
            "address=0x10002000 stride_bytes=96 scale=1/2 scale_bp=0x180",
            "half_scale=1 invert_scale=0 gamma=0 field=0 clear=1 clamp_top=1 clamp_bottom=1",
            "multisample=1 filter=[16, 32, 16] control=0x000a4b",
        ] {
            assert!(diagnostic.contains(expected), "{diagnostic}");
        }
        assert_eq!(gx.activity().display_copies, 0);
    }

    #[test]
    fn renders_a_fifo_tex0_modulate_triangle_with_xf_texgen_and_alpha() {
        let mut texture = [0; 64];
        texture[..6].copy_from_slice(&[128, 128, 255, 255, 127, 240]);
        texture[32..38].copy_from_slice(&[64, 255, 128, 64, 10, 250]);
        assert_eq!(
            render_fifo_tex0_modulate_triangle(6, &texture, None),
            [[97, 32, 64, 255], [192, 65, 16, 255], [0; 4]]
        );
    }

    #[test]
    fn renders_ci4_and_short_ci8_palettes_loaded_through_masked_bp_writes() {
        let mut ci8 = [255; 32]; // Tile padding must not require entry 255.
        for row in ci8.chunks_exact_mut(8) {
            row[..4].copy_from_slice(&[87, 0, 10, 0]);
        }
        let mut rgb565 = [0; 192]; // Six lines cover the 88 entries needed by PAL demoboot.
        for (index, color) in [(87, [0xf8, 0x00]), (0, [0x07, 0xe0]), (10, [0x00, 0x1f])] {
            rgb565[2 * index..2 * index + 2].copy_from_slice(&color);
        }
        assert_eq!(
            render_fifo_tex0_modulate_triangle(9, &ci8, Some((1, &rgb565))),
            [[192, 0, 0, 255], [0, 128, 0, 255], [0, 0, 64, 255]]
        );

        let mut ci4 = [0; 32];
        for row in ci4.chunks_exact_mut(4) {
            row[..2].copy_from_slice(&[0x12, 0x30]);
        }
        let mut ia8 = [0; 32];
        ia8[2..8].copy_from_slice(&[128, 255, 255, 0, 127, 255]);
        assert_eq!(
            render_fifo_tex0_modulate_triangle(8, &ci4, Some((0, &ia8))),
            [[192, 128, 64, 255], [0, 0, 0, 255], [0; 4]]
        );
    }

    fn render_fifo_tex0_modulate_triangle(
        format: u32,
        texture: &[u8],
        palette: Option<(u32, &[u8])>,
    ) -> [[u8; 4]; 3] {
        let mut gx = GxCommands::default();
        gx.set_draw_sink(Box::new(GxSoftwareRenderer::default()));
        let mut pixel = PixelEngine::default();
        let mut ram = WiiRam::default();
        let address = 0x2000;
        ram.dma_bytes(address, texture.len())
            .unwrap()
            .copy_from_slice(texture);
        let bank = 0x21c;
        if let Some((_, palette)) = palette {
            let source = 0x1000_3000;
            ram.dma_bytes(source, palette.len())
                .unwrap()
                .copy_from_slice(palette);
            let source_field = source >> 5;
            let lines = u32::try_from(palette.len() / 32).unwrap();
            let mut burst = [0; 32];
            for (command, (register, value)) in burst.chunks_exact_mut(5).zip([
                (0x64_u32, source_field & !0xff),
                (0xfe, 0xff),
                (0x64, 0x0022_0000 | (source_field & 0xff)),
                (0x65, bank), // Zero lines is a no-op.
                (0xfe, 0x001f_fc00),
                (0x65, (lines << 10) | 0x155), // Only the line count changes.
            ]) {
                command[0] = 0x61;
                command[1..].copy_from_slice(&((register << 24) | value).to_be_bytes());
            }
            gx.push_burst(burst, &mut pixel, &mut ram);
            assert_eq!(gx.error, None);
            ram.dma_bytes(source, palette.len()).unwrap().fill(0);
        }
        let mut fifo = Vec::new();
        for (register, value) in [
            (0x30, 3_u32 << 6), // TEX0 position matrix row 3, position matrix row 0.
            (0x50, 1 << 9),
            (0x60, 1),
            (0x70, 1 | (4 << 1) | (1 << 21) | (4 << 22)),
        ] {
            fifo.extend_from_slice(&[0x08, register]);
            fifo.extend_from_slice(&value.to_be_bytes());
        }
        let mut xf = |address: u16, words: &[u32]| {
            fifo.push(0x10);
            fifo.extend_from_slice(&((words.len() - 1) as u16).to_be_bytes());
            fifo.extend_from_slice(&address.to_be_bytes());
            for word in words {
                fifo.extend_from_slice(&word.to_be_bytes());
            }
        };
        for (address, values) in [
            (
                0_u16,
                &[
                    1.0_f32, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0,
                ][..],
            ),
            (12, &[0.5, 0.0, 0.0, 0.125, 0.0, 0.5, 0.0, 0.25][..]),
            (
                0x500,
                &[2.0, 0.0, 0.0, 0.0, 0.0, 2.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0][..],
            ),
            (0x101a, &[4.0, -4.0, 8.0, 4.0, 4.0, 8.0][..]),
            (
                0x1020,
                &[1.0, 0.0, 1.0, 0.0, 1.0, 0.0, f32::from_bits(1)][..],
            ),
        ] {
            xf(
                address,
                &values
                    .iter()
                    .map(|value| value.to_bits())
                    .collect::<Vec<_>>(),
            );
        }
        xf(0x1009, &[1]);
        xf(0x100c, &[0xc080_40ff]); // Material RGB and alpha, without vertex lighting.
        xf(0x1012, &[1]); // Enable the TEX0 post-transform.
        xf(0x1018, &[3 << 6]); // XF copy of the CP matrix indices.
        xf(0x103f, &[1, 5 << 7]); // One regular TEX0 ST/AB11 generator.
        for (register, value) in [
            (0_u32, 1 | (1 << 4)),
            (0x21, (7 << 12) | 7),
            (0x28, 1 << 6),
            (0x30, 3),
            (0x31, 3),
            (0x41, 8),
            (0x44, 3),
            (0x88, (format << 20) | (3 << 10) | 3),
            (0x94, address >> 5),
            (0x98, palette.map_or(0, |(format, _)| bank | (format << 10))),
            // PAL recipe: RGB=(0,TEXC,RASC,0), alpha=(0,TEXA,RASA,0).
            (0xc0, (1 << 19) | 0xf8af),
            (0xc1, (1 << 19) | 0xf2f0),
            (0xf3, 128 | (128 << 8) | (6 << 16) | (6 << 19)),
            (0xf6, 4),
            (0xf7, 14),
        ] {
            fifo.push(0x61);
            fifo.extend_from_slice(&((register << 24) | value).to_be_bytes());
        }
        fifo.extend_from_slice(&[0x90, 0, 3]);
        for vertex in [
            [-0.5_f32, 0.5, -0.5, -0.25, -0.5],
            [0.5, 0.5, -0.5, 0.75, -0.5],
            [-0.5, -0.5, -0.5, -0.25, 0.5],
        ] {
            for value in vertex {
                fifo.extend_from_slice(&value.to_bits().to_be_bytes());
            }
        }
        fifo.resize(fifo.len().div_ceil(32) * 32, 0);
        for burst in fifo.chunks_exact(32) {
            gx.push_burst(burst.try_into().unwrap(), &mut pixel, &mut ram);
            assert_eq!(gx.error, None);
        }
        assert_eq!(
            gx.activity(),
            GxActivity {
                draw_packets: 1,
                accepted_draws: 1,
                submitted_vertices: 3,
                display_copies: 0,
            }
        );
        let target = gx.framebuffer.render_target();
        std::array::from_fn(|i| target.color[2 * target.width + 2 + i])
    }

    #[test]
    fn renders_a_tev_register_through_the_fifo_with_masked_and_banked_writes() {
        let mut gx = GxCommands::default();
        gx.set_draw_sink(Box::new(GxSoftwareRenderer::default()));
        let mut pixel = PixelEngine::default();
        let mut ram = WiiRam::default();
        let mut fifo = Vec::new();

        for (register, value) in [(0x50, 1_u32 << 9), (0x70, 1 | (4 << 1))] {
            fifo.extend_from_slice(&[0x08, register]);
            fifo.extend_from_slice(&value.to_be_bytes());
        }
        for (address, values) in [
            (
                0_u16,
                [
                    1.0_f32, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0,
                ]
                .as_slice(),
            ),
            (0x101a, [4.0, -4.0, 8.0, 4.0, 4.0, 8.0].as_slice()),
            (
                0x1020,
                [1.0, 0.0, 1.0, 0.0, 1.0, 0.0, f32::from_bits(1)].as_slice(),
            ),
        ] {
            fifo.push(0x10);
            fifo.extend_from_slice(&((values.len() - 1) as u16).to_be_bytes());
            fifo.extend_from_slice(&address.to_be_bytes());
            for value in values {
                fifo.extend_from_slice(&value.to_bits().to_be_bytes());
            }
        }
        for (register, value) in [
            (0x21_u32, (7 << 12) | 7),
            (0x41, 8),
            (0x44, 3),
            // Early PAL recipe selection: A=C0/A0, B=C=D=0.
            (0xc0, (1 << 19) | 0x2fff),
            (0xc1, (1 << 19) | 0x3ff0),
            (0xe2, (87 << 12) | 11),
            (0xfe, 0x7ff),
            (0xe2, (1 << 23) | (99 << 12) | 12), // Only red changes.
            (0xe3, (34 << 12) | 56),
            (0xe2, (1 << 23) | (60 << 12) | 90), // Same address, KONST bank.
            (0xe3, (1 << 23) | (80 << 12) | 70),
            (0xf3, 0x3f0000),
        ] {
            fifo.push(0x61);
            fifo.extend_from_slice(&((register << 24) | value).to_be_bytes());
        }
        fifo.extend_from_slice(&[0x90, 0, 3]);
        for position in [[-0.5_f32, 0.5, -0.5], [0.5, 0.5, -0.5], [-0.5, -0.5, -0.5]] {
            for value in position {
                fifo.extend_from_slice(&value.to_bits().to_be_bytes());
            }
        }
        fifo.resize(fifo.len().div_ceil(32) * 32, 0);
        for burst in fifo.chunks_exact(32) {
            gx.push_burst(burst.try_into().unwrap(), &mut pixel, &mut ram);
            assert_eq!(gx.error, None);
        }
        let tev = GxTevStage::from_bp(&gx.bp).unwrap();
        assert_eq!(
            tev.shade(&gx.tev_registers, [0; 4], [0; 4]),
            [12, 34, 56, 87]
        );
        let target = gx.framebuffer.render_target();
        assert_eq!(target.color[2 * target.width + 2], [12, 34, 56, 255]);
        assert_eq!(target.color[4 * target.width + 4], [0; 4]);
    }

    #[test]
    fn sends_a_positioned_triangle_and_its_gpu_state_to_the_draw_sink() {
        #[derive(Default)]
        struct Received {
            topology: Option<GxTopology>,
            vertices: Vec<GxVertex>,
            mode: u32,
            transform: u32,
        }
        struct Recorder(Arc<Mutex<Received>>);
        impl GxDrawSink for Recorder {
            fn draw(&mut self, draw: GxDraw<'_>) -> Result<(), &'static str> {
                assert!(draw.target.width > 0 && draw.target.height > 0);
                draw.target.color[0] = [0x20, 0x40, 0x60, 0x80];
                draw.target.depth24[0] = 0x123456;
                *self.0.lock().unwrap() = Received {
                    topology: Some(draw.topology),
                    vertices: draw.vertices.to_vec(),
                    mode: draw.bp[0],
                    transform: draw.xf[0x1000],
                };
                Ok(())
            }
        }

        let mut gx = GxCommands::default();
        let mut pixel = PixelEngine::default();
        let mut ram = WiiRam::default();
        let received = Arc::new(Mutex::new(Received::default()));
        gx.set_draw_sink(Box::new(Recorder(Arc::clone(&received))));
        assert!(ram.write(0x1000_0204, 4, 0x2040_6080));

        let mut fifo = Vec::new();
        let vat =
            1 | (3 << 1) | (2 << 4) | (5 << 14) | (1 << 21) | (1 << 22) | (1 << 25) | (1 << 30);
        for (register, value) in [
            (0x30, 2_u32 << 6),
            (0x50, 1 | (1 << 9) | (2 << 13)),
            (0x60, 1),
            (0x71, vat),
            (0xa2, 0x9000_0200),
            (0xb2, 4),
        ] {
            fifo.extend_from_slice(&[0x08, register]);
            fifo.extend_from_slice(&value.to_be_bytes());
        }
        fifo.extend_from_slice(&[0x61, 0x00, 0x00, 0x00, 0x7f]);
        fifo.extend_from_slice(&[0x10, 0, 0, 0x10, 0, 0xaa, 0xbb, 0xcc, 0xdd]);
        fifo.extend_from_slice(&[0x91, 0, 3]); // Triangles using VAT slot one.
        for (matrix, position) in [(3, [4_i16, 8, -12]), (6, [0, -4, -8]), (9, [-4, 0, 4])] {
            fifo.push(matrix);
            for component in position {
                fifo.extend_from_slice(&component.to_be_bytes());
            }
            fifo.extend_from_slice(&[1, 0xfe, 8]);
        }
        let bursts = fifo.len().div_ceil(32);
        fifo.resize(bursts * 32, 0);
        for (index, bytes) in fifo.chunks_exact(32).enumerate() {
            gx.push_burst(bytes.try_into().unwrap(), &mut pixel, &mut ram);
            assert_eq!(gx.error, None);
            if index + 1 != bursts {
                assert!(received.lock().unwrap().vertices.is_empty());
            }
        }

        let result = received.lock().unwrap();
        assert_eq!(result.topology, Some(GxTopology::Triangles));
        assert_eq!(result.mode, 0x7f);
        assert_eq!(result.transform, 0xaabb_ccdd);
        for (vertex, (matrix, position)) in result.vertices.iter().zip([
            (3, [1.0, 2.0, -3.0]),
            (6, [0.0, -1.0, -2.0]),
            (9, [-1.0, 0.0, 1.0]),
        ]) {
            assert_eq!(vertex.position, Some(position));
            assert_eq!(vertex.position_matrix, matrix);
            assert_eq!(vertex.texture_matrix, 2);
            assert_eq!(vertex.texture_coordinate, Some([-1.0, 4.0]));
            assert_eq!(vertex.texture_matrix_1, 0);
            assert_eq!(vertex.texture_coordinate_1, None);
            assert_eq!(vertex.colors, [Some([0x20, 0x40, 0x60, 0x80]), None]);
        }
        assert_eq!(result.vertices.len(), 3);
        let target = gx.framebuffer.render_target();
        assert_eq!(target.color[0], [0x20, 0x40, 0x60, 0x80]);
        assert_eq!(target.depth24[0], 0x123456);
    }

    #[test]
    fn stops_on_supported_draws_without_a_sink_and_reports_unsupported_attributes() {
        let mut gx = GxCommands::default();
        let mut pixel = PixelEngine::default();
        let mut ram = WiiRam::default();
        let mut burst = [0; 32];
        // Direct XY u8 coordinates followed by a pixel-engine token write.
        gx.cp[0x50] = 1 << 9;
        burst[..14].copy_from_slice(&[0x90, 0, 3, 1, 2, 3, 4, 5, 6, 0x61, 0x47, 0, 0x12, 0x34]);
        gx.push_burst(burst, &mut pixel, &mut ram);
        assert_eq!(
            gx.error,
            Some(GxDecodeError::DrawRequiresRenderer {
                topology: GxTopology::Triangles,
                vertices: 3,
            })
        );
        assert_eq!(pixel.read(0x0e, 2), Some(0));

        gx.reset_stream();
        gx.cp[0x60] = 1 << 4;
        gx.push_burst(burst, &mut pixel, &mut ram);
        assert_eq!(
            gx.error,
            Some(GxDecodeError::Vertex {
                opcode: 0x90,
                error: GxVertexError::UnsupportedAttribute("texture coordinate or matrix set 2–7"),
            })
        );
        assert_eq!(pixel.read(0x0e, 2), Some(0));
    }

    #[test]
    fn dispatches_a_fifo_display_copy_into_guest_ram() {
        let mut gx = GxCommands::default();
        let mut pixel = PixelEngine::default();
        let mut ram = WiiRam::default();
        let mut burst = [0; 32];
        let registers = [
            (0x4a_u32, 1),
            (0x4b, 0x100),
            (0x4d, 1),
            (0x4e, 256),
            (0x53, (32 << 12) | (32 << 18)),
            (0x52, 1 << 14),
        ];
        for (command, (register, value)) in burst.chunks_exact_mut(5).zip(registers) {
            command[0] = 0x61;
            command[1..].copy_from_slice(&(register << 24 | value).to_be_bytes());
        }
        gx.push_burst(burst, &mut pixel, &mut ram);
        assert_eq!(gx.error, None);
        let buffer = gx.framebuffer.latest_display.unwrap();
        assert_eq!(
            (buffer.address, buffer.width, buffer.height, buffer.stride),
            (0x2000, 2, 1, 32)
        );
        assert_eq!(ram.read(0x2000, 4), Some(0x1080_1080));
    }

    #[test]
    fn reinterprets_the_same_efb_bits_on_bp_format_changes_and_xfb_copy() {
        let mut gx = GxCommands::default();
        let mut pixel = PixelEngine::default();
        let mut ram = WiiRam::default();
        let seeded = [18, 52, 86, 255];
        gx.framebuffer.render_target().color[..2].fill(seeded);

        let mut format = [0; 32];
        format[..5].copy_from_slice(&[0x61, 0x43, 0, 0, 1]);
        gx.push_burst(format, &mut pixel, &mut ram);
        assert_eq!(gx.framebuffer.render_target().color[0], [16, 142, 69, 89]);

        let mut copy = [0; 32];
        let registers = [
            (0x4a_u32, 1),
            (0x4b, 0x100),
            (0x4d, 1),
            (0x4e, 256),
            (0x53, (32 << 12) | (32 << 18)),
            (0x52, 1 << 14),
        ];
        for (command, (register, value)) in copy.chunks_exact_mut(5).zip(registers) {
            command[0] = 0x61;
            command[1..].copy_from_slice(&((register << 24) | value).to_be_bytes());
        }
        gx.push_burst(copy, &mut pixel, &mut ram);
        assert_eq!(gx.error, None);
        assert_eq!(ram.read(0x2000, 4), Some(0x6273_624e));

        format[4] = 0;
        gx.push_burst(format, &mut pixel, &mut ram);
        assert_eq!(gx.error, None);
        assert_eq!(gx.framebuffer.render_target().color[0], seeded);
    }

    #[test]
    fn decodes_split_register_packets_and_applies_bp_mask_once() {
        let mut gx = GxCommands::default();
        let mut pixel = PixelEngine::default();
        let mut ram = WiiRam::default();
        let mut first = [0; 32];
        first[29..].copy_from_slice(&[0x08, 0x50, 0x12]);
        gx.push_burst(first, &mut pixel, &mut ram);
        assert_eq!(gx.cp[0x50], 0);

        let mut second = [0; 32];
        second[..27].copy_from_slice(&[
            0x34, 0x56, 0x78, 0x10, 0x00, 0x01, 0x10, 0x1a, 0x3f, 0x80, 0x00, 0x00, 0x40, 0x00,
            0x00, 0x00, 0x61, 0xfe, 0x00, 0x00, 0xff, 0x61, 0x47, 0x00, 0x12, 0x34, 0xc0,
        ]);
        gx.push_burst(second, &mut pixel, &mut ram);
        assert_eq!(gx.cp[0x50], 0x1234_5678);
        assert_eq!(gx.xf[0x101a..0x101c], [0x3f80_0000, 0x4000_0000]);
        assert_eq!(pixel.read(0x0e, 2), Some(0x34));
        assert_eq!(gx.bp[BP_MASK], ALL_BP_BITS);
        assert_eq!(gx.error, Some(GxDecodeError::Opcode(0xc0)));
    }

    #[test]
    fn executes_a_split_display_list_call_before_following_fifo_commands() {
        let mut gx = GxCommands::default();
        let mut pixel = PixelEngine::default();
        let mut ram = WiiRam::default();
        assert!(pixel.write(0x0a, 2, 1));
        assert!(ram.write(0x1000_0100, 4, 0x6148_0012));
        assert!(ram.write(0x1000_0104, 1, 0x34));

        let mut first = [0; 32];
        first[27..].copy_from_slice(&[0x40, 0x90, 0x00, 0x01, 0x0f]);
        gx.push_burst(first, &mut pixel, &mut ram);
        assert_eq!(pixel.read(0x0e, 2), Some(0));

        let mut second = [0; 32];
        second[..9].copy_from_slice(&[0, 0, 0, 0x3f, 0x61, 0x47, 0x00, 0x56, 0x78]);
        gx.push_burst(second, &mut pixel, &mut ram);
        assert_eq!(pixel.read(0x0e, 2), Some(0x5678));
        assert_eq!(pixel.interrupt_sources(), 1 << 9);
        assert_eq!(gx.error, None);
    }

    #[test]
    fn does_not_finish_an_incomplete_display_list_command_from_the_fifo() {
        let mut gx = GxCommands::default();
        let mut pixel = PixelEngine::default();
        let mut ram = WiiRam::default();
        assert!(ram.write(0x11f, 1, 0x08));
        let mut burst = [0; 32];
        burst[..14].copy_from_slice(&[0x40, 0, 0, 1, 0, 0, 0, 0, 32, 0x61, 0x47, 0, 0x12, 0x34]);
        gx.push_burst(burst, &mut pixel, &mut ram);
        assert_eq!(
            gx.error,
            Some(GxDecodeError::IncompleteDisplayList {
                address: 0x100,
                offset: 31
            })
        );
        assert_eq!(pixel.read(0x0e, 2), Some(0));
    }

    #[test]
    fn indexed_xf_reads_the_selected_array_and_rejects_an_unmapped_span() {
        let mut gx = GxCommands::default();
        let mut pixel = PixelEngine::default();
        let mut ram = WiiRam::default();
        assert!(ram.write(0x9000_1020, 4, 0x3f80_0000));
        assert!(ram.write(0x9000_1024, 4, 0x4000_0000));
        let mut burst = [0; 32];
        burst[..17].copy_from_slice(&[
            0x08, 0xaf, 0x90, 0x00, 0x10, 0x00, 0x08, 0xbf, 0x00, 0xff, 0x01, 0x10, 0x38, 0x00,
            0x02, 0x16, 0x00,
        ]);
        gx.push_burst(burst, &mut pixel, &mut ram);
        assert_eq!(gx.xf[0x600..0x602], [0x3f80_0000, 0x4000_0000]);

        assert!(ram.write(0x017f_fffc, 4, 0x4040_0000));
        let mut invalid = [0; 32];
        invalid[..11].copy_from_slice(&[
            0x08, 0xaf, 0x01, 0x7f, 0xff, 0xfc, 0x38, 0x00, 0x00, 0x16, 0x00,
        ]);
        gx.push_burst(invalid, &mut pixel, &mut ram);
        assert_eq!(
            gx.error,
            Some(GxDecodeError::XfSource {
                address: 0x017f_fffc,
                words: 2
            })
        );
        assert_eq!(gx.xf[0x600..0x602], [0x3f80_0000, 0x4000_0000]);
    }
}
