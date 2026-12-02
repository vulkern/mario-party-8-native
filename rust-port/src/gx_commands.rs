// SPDX-License-Identifier: GPL-3.0-or-later

use crate::{gx_framebuffer::Framebuffer, memory::WiiRam, pixel_engine::PixelEngine};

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
    EfbCopy(&'static str),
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
            Self::EfbCopy(reason) => write!(formatter, "GX framebuffer copy stopped: {reason}"),
        }
    }
}

pub(crate) struct GxCommands {
    cp: [u32; 256],
    bp: [u32; 256],
    xf: Box<[u32]>,
    pub(crate) framebuffer: Framebuffer,
    pending: Vec<u8>,
    pub(crate) error: Option<GxDecodeError>,
}

impl Default for GxCommands {
    fn default() -> Self {
        let mut bp = [0; 256];
        bp[BP_MASK] = ALL_BP_BITS;
        Self {
            cp: [0; 256],
            bp,
            xf: vec![0; 0x1058].into_boxed_slice(),
            framebuffer: Framebuffer::default(),
            pending: Vec::new(),
            error: None,
        }
    }
}

impl GxCommands {
    pub(crate) fn reset_stream(&mut self) {
        self.pending.clear();
        self.error = None;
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
                        0x45 if value & 0xff == 2 => pixel.finish(),
                        0x47 | 0x48 => pixel.set_token(value as u16, register == 0x48),
                        0x52 => self
                            .framebuffer
                            .copy(&self.bp, ram)
                            .map_err(GxDecodeError::EfbCopy)?,
                        _ => {}
                    }
                }
                _ => {} // NOP or invalidate the unused vertex cache.
            }
            consumed += size;
        }
        Ok(consumed)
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
            0x00, 0x00, 0x61, 0xfe, 0x00, 0x00, 0xff, 0x61, 0x47, 0x00, 0x12, 0x34, 0x90,
        ]);
        gx.push_burst(second, &mut pixel, &mut ram);
        assert_eq!(gx.cp[0x50], 0x1234_5678);
        assert_eq!(gx.xf[0x101a..0x101c], [0x3f80_0000, 0x4000_0000]);
        assert_eq!(pixel.read(0x0e, 2), Some(0x34));
        assert_eq!(gx.bp[BP_MASK], ALL_BP_BITS);
        assert_eq!(gx.error, Some(GxDecodeError::Opcode(0x90)));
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
