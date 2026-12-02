// SPDX-License-Identifier: GPL-3.0-or-later

use crate::pixel_engine::PixelEngine;

const BP_MASK: usize = 0xfe;
const ALL_BP_BITS: u32 = 0x00ff_ffff;

/// First graphics operation the headless decoder could not execute.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GxDecodeError {
    Opcode(u8),
    XfRange { address: u16, words: usize },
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

    pub(crate) fn push_burst(&mut self, burst: [u8; 32], pixel: &mut PixelEngine) {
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
                0x61 => 5,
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
                    let words = (size - 5) / 4;
                    let start = usize::from(address);
                    let Some(registers) = self.xf.get_mut(start..start + words) else {
                        self.error = Some(GxDecodeError::XfRange { address, words });
                        break;
                    };
                    for (register, value) in
                        registers.iter_mut().zip(command[5..size].chunks_exact(4))
                    {
                        *register = word(value);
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
        let mut first = [0; 32];
        first[29..].copy_from_slice(&[0x08, 0x50, 0x12]);
        gx.push_burst(first, &mut pixel);
        assert_eq!(gx.cp[0x50], 0);

        let mut second = [0; 32];
        second[..27].copy_from_slice(&[
            0x34, 0x56, 0x78, 0x10, 0x00, 0x01, 0x10, 0x1a, 0x3f, 0x80, 0x00, 0x00, 0x40, 0x00,
            0x00, 0x00, 0x61, 0xfe, 0x00, 0x00, 0xff, 0x61, 0x47, 0x00, 0x12, 0x34, 0x40,
        ]);
        gx.push_burst(second, &mut pixel);
        assert_eq!(gx.cp[0x50], 0x1234_5678);
        assert_eq!(gx.xf[0x101a..0x101c], [0x3f80_0000, 0x4000_0000]);
        assert_eq!(pixel.read(0x0e, 2), Some(0x34));
        assert_eq!(gx.bp[BP_MASK], ALL_BP_BITS);
        assert_eq!(gx.error, Some(GxDecodeError::Opcode(0x40)));
    }
}
