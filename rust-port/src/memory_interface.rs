// SPDX-License-Identifier: GPL-3.0-or-later

const BASE: u32 = 0x0c00_4000;
const IRQ_STATUS: usize = 0x1e / 2;

pub(crate) struct MemoryInterface {
    registers: [u16; 0x5c / 2],
}

impl Default for MemoryInterface {
    fn default() -> Self {
        Self {
            registers: [0; 0x5c / 2],
        }
    }
}

fn register(address: u32) -> Option<usize> {
    let offset = address.checked_sub(BASE)?;
    match offset {
        0..=0x10 | 0x1c..=0x24 | 0x32..=0x5a if offset & 1 == 0 => Some(offset as usize / 2),
        _ => None,
    }
}

impl MemoryInterface {
    pub(crate) fn read(&self, address: u32, bytes: u8) -> Option<u32> {
        let first = register(address)?;
        let value = u32::from(self.registers[first]);
        match bytes {
            2 => Some(value),
            4 if address & 3 == 0 => {
                let second = register(address + 2)?;
                Some((value << 16) | u32::from(self.registers[second]))
            }
            _ => None,
        }
    }

    pub(crate) fn write(&mut self, address: u32, bytes: u8, value: u32) -> Option<()> {
        let first = register(address)?;
        match bytes {
            2 => self.write_half(first, value as u16),
            4 if address & 3 == 0 => {
                let second = register(address + 2)?;
                self.write_half(first, (value >> 16) as u16);
                self.write_half(second, value as u16);
            }
            _ => return None,
        }
        Some(())
    }

    fn write_half(&mut self, index: usize, value: u16) {
        if index == IRQ_STATUS {
            self.registers[index] &= !value;
        } else {
            self.registers[index] = value;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_write_clears_only_acknowledged_bits() {
        let mut mi = MemoryInterface::default();
        mi.registers[IRQ_STATUS] = 0x000f;
        assert_eq!(mi.write(BASE + 0x1c, 4, 0x001f_0005), Some(()));
        assert_eq!(mi.read(BASE + 0x1c, 4), Some(0x001f_000a));
    }
}
