// SPDX-License-Identifier: GPL-3.0-or-later

use crate::{memory::WiiRam, pixel_engine::PixelEngine};

const BP_MASK: usize = 0xfe;
const ALL_BP_BITS: u32 = 0x00ff_ffff;

/// First graphics operation the headless decoder could not execute.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GxDecodeError {
    Opcode(u8),
    XfRange { address: u16, words: usize },
    XfSource { address: u32, words: usize },
    EfbCopy,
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
            Self::EfbCopy => write!(formatter, "GX framebuffer copy requires a renderer"),
        }
    }
}

pub(crate) struct GxCommands {
    cp: [u32; 256],
    bp: [u32; 256],
    xf: Box<[u32]>,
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

    pub(crate) fn push_burst(&mut self, burst: [u8; 32], pixel: &mut PixelEngine, ram: &WiiRam) {
        if self.error.is_some() {
            return;
        }
        self.pending.extend_from_slice(&burst);
        let mut consumed = 0;
        while let command @ [opcode, ..] = &self.pending[consumed..] {
            let size = match *opcode {
                0x00 | 0x48 => 1,
                0x08 => 6,
                0x10 if command.len() < 5 => break,
                0x10 => 5 + 4 * (usize::from(command[2] & 15) + 1),
                0x20 | 0x28 | 0x30 | 0x38 | 0x61 => 5,
                other => {
                    self.error = Some(GxDecodeError::Opcode(other));
                    break;
                }
            };
            if command.len() < size {
                break;
            }
            match *opcode {
                0x08 => self.cp[usize::from(command[1])] = word(&command[2..6]),
                0x10 => {
                    let address = u16::from_be_bytes([command[3], command[4]]);
                    if let Err(error) = write_xf(&mut self.xf, address, &command[5..size]) {
                        self.error = Some(error);
                        break;
                    }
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
                    let result = ram
                        .read_bytes(source, words * 4)
                        .ok_or(GxDecodeError::XfSource {
                            address: source,
                            words,
                        })
                        .and_then(|bytes| write_xf(&mut self.xf, address, bytes));
                    if let Err(error) = result {
                        self.error = Some(error);
                        break;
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
                        0x52 => {
                            self.error = Some(GxDecodeError::EfbCopy);
                            break;
                        }
                        _ => {}
                    }
                }
                _ => {} // NOP or invalidate the unused vertex cache.
            }
            consumed += size;
        }
        self.pending.drain(..consumed);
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
    fn decodes_split_register_packets_and_applies_bp_mask_once() {
        let mut gx = GxCommands::default();
        let mut pixel = PixelEngine::default();
        let ram = WiiRam::default();
        let mut first = [0; 32];
        first[29..].copy_from_slice(&[0x08, 0x50, 0x12]);
        gx.push_burst(first, &mut pixel, &ram);
        assert_eq!(gx.cp[0x50], 0);

        let mut second = [0; 32];
        second[..27].copy_from_slice(&[
            0x34, 0x56, 0x78, 0x10, 0x00, 0x01, 0x10, 0x1a, 0x3f, 0x80, 0x00, 0x00, 0x40, 0x00,
            0x00, 0x00, 0x61, 0xfe, 0x00, 0x00, 0xff, 0x61, 0x47, 0x00, 0x12, 0x34, 0x40,
        ]);
        gx.push_burst(second, &mut pixel, &ram);
        assert_eq!(gx.cp[0x50], 0x1234_5678);
        assert_eq!(gx.xf[0x101a..0x101c], [0x3f80_0000, 0x4000_0000]);
        assert_eq!(pixel.read(0x0e, 2), Some(0x34));
        assert_eq!(gx.bp[BP_MASK], ALL_BP_BITS);
        assert_eq!(gx.error, Some(GxDecodeError::Opcode(0x40)));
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
        gx.push_burst(burst, &mut pixel, &ram);
        assert_eq!(gx.xf[0x600..0x602], [0x3f80_0000, 0x4000_0000]);

        assert!(ram.write(0x017f_fffc, 4, 0x4040_0000));
        let mut invalid = [0; 32];
        invalid[..11].copy_from_slice(&[
            0x08, 0xaf, 0x01, 0x7f, 0xff, 0xfc, 0x38, 0x00, 0x00, 0x16, 0x00,
        ]);
        gx.push_burst(invalid, &mut pixel, &ram);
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
