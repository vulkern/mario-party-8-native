// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::VecDeque;

use crate::disc_interface::DiscInterface;

const BASE: u32 = 0x0d00_0000;
const MIRROR: u32 = 0x0080_0000;
const MESSAGE: u32 = BASE;
const CONTROL: u32 = BASE + 4;
const REPLY_ADDRESS: u32 = BASE + 8;
const IRQ_FLAGS: u32 = BASE + 0x30;
const IRQ_MASK: u32 = BASE + 0x34;
const GPIO_OUT: u32 = BASE + 0xc0;
const GPIO_DIRECTION: u32 = BASE + 0xc4;
const GPIO_IN: u32 = BASE + 0xc8;
const GPIO_DISC_IN: u32 = 1 << 7;
const GPIO_EJECT: u32 = 1 << 9;
const GPIO_DEFAULT_OUTPUTS: u32 = (1 << 5) | (1 << 8) | GPIO_EJECT | (1 << 14) | (1 << 15);
const GPIO_OWNED: u32 = GPIO_DEFAULT_OUTPUTS | GPIO_DISC_IN;
const STARTUP_REGISTERS: [u32; 3] = [BASE + 0x180, BASE + 0x1cc, BASE + 0x1d0];

const IRQ_IPC: u32 = 0x4000_0000;
const SEND: u32 = 1;
const ACK: u32 = 1 << 1;
const REPLY: u32 = 1 << 2;
const ENABLE_REPLY: u32 = 1 << 4;
const ENABLE_ACK: u32 = 1 << 5;

pub(crate) struct Ipc {
    message: u32,
    pending_request: Option<u32>,
    reply_address: u32,
    replies: VecDeque<u32>,
    control: u32,
    irq_flags: u32,
    irq_mask: u32,
    gpio_out: u32,
    gpio_direction: u32,
}

impl Default for Ipc {
    fn default() -> Self {
        Self {
            message: 0,
            pending_request: None,
            reply_address: 0,
            replies: VecDeque::new(),
            control: 0,
            irq_flags: 0,
            irq_mask: IRQ_IPC,
            gpio_out: 0,
            gpio_direction: GPIO_DEFAULT_OUTPUTS,
        }
    }
}

impl Ipc {
    pub(crate) fn read(&self, physical: u32, disc_present: bool) -> Option<u32> {
        match physical & !MIRROR {
            MESSAGE => Some(self.message),
            CONTROL => Some(self.control | u32::from(self.pending_request.is_some())),
            REPLY_ADDRESS => Some(self.reply_address),
            IRQ_FLAGS => Some(self.irq_flags),
            IRQ_MASK => Some(self.irq_mask),
            GPIO_OUT => Some(self.gpio_out),
            GPIO_DIRECTION => Some(self.gpio_direction),
            GPIO_IN => Some(if disc_present { GPIO_DISC_IN } else { 0 }),
            register if STARTUP_REGISTERS.contains(&register) => Some(0),
            _ => None,
        }
    }

    pub(crate) fn write(&mut self, physical: u32, value: u32, disc: &mut DiscInterface) -> bool {
        match physical & !MIRROR {
            MESSAGE => self.message = value,
            CONTROL => {
                if value & SEND != 0 && self.pending_request.is_some() {
                    return false;
                }
                self.control =
                    (self.control & (ACK | REPLY) & !value) | (value & (ENABLE_ACK | ENABLE_REPLY));
                if value & SEND != 0 {
                    self.pending_request = Some(self.message);
                }
                if value & ACK != 0 && value & ENABLE_ACK != 0
                    || value & REPLY != 0 && value & ENABLE_REPLY != 0
                {
                    self.irq_flags |= IRQ_IPC;
                }
            }
            IRQ_FLAGS => self.irq_flags &= !value,
            IRQ_MASK => self.irq_mask = value,
            GPIO_OUT => {
                let old = self.gpio_out;
                self.gpio_out = value & GPIO_OWNED;
                if self.gpio_out & !old & GPIO_EJECT != 0 {
                    disc.eject();
                }
                return true;
            }
            GPIO_DIRECTION => {
                self.gpio_direction = value & GPIO_OWNED;
                return true;
            }
            GPIO_IN => return true,
            register if STARTUP_REGISTERS.contains(&register) => return true,
            _ => return false,
        }
        self.present_reply();
        self.latch_irq();
        true
    }

    fn latch_irq(&mut self) {
        if self.control & (ACK | ENABLE_ACK) == ACK | ENABLE_ACK
            || self.control & (REPLY | ENABLE_REPLY) == REPLY | ENABLE_REPLY
        {
            self.irq_flags |= IRQ_IPC;
        }
    }

    pub(crate) fn interrupt_pending(&self) -> bool {
        self.irq_flags & self.irq_mask & IRQ_IPC != 0
    }

    pub(crate) fn take_request(&mut self) -> Option<u32> {
        if !self.ready() {
            return None;
        }
        let request = self.pending_request.take()?;
        self.control |= ACK;
        self.latch_irq();
        Some(request)
    }

    pub(crate) fn queue_reply(&mut self, address: u32) {
        self.replies.push_back(address);
        self.present_reply();
        self.latch_irq();
    }

    fn present_reply(&mut self) {
        if self.ready()
            && self.pending_request.is_none()
            && let Some(address) = self.replies.pop_front()
        {
            self.reply_address = address;
            self.control |= REPLY;
        }
    }

    fn ready(&self) -> bool {
        self.control & (ACK | REPLY) == 0 && self.irq_flags & IRQ_IPC == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broadway_gpio_uses_owned_pins_and_shared_register_mirrors() {
        let mut ipc = Ipc::default();
        let mut disc = DiscInterface::default();
        assert_eq!(ipc.read(GPIO_DIRECTION, false), Some(GPIO_DEFAULT_OUTPUTS));
        assert!(ipc.write(GPIO_DIRECTION | MIRROR, u32::MAX, &mut disc));
        assert_eq!(ipc.read(GPIO_DIRECTION, false), Some(GPIO_OWNED));
        assert!(ipc.write(GPIO_OUT, (1 << 15) | 1, &mut disc));
        assert_eq!(ipc.read(GPIO_OUT | MIRROR, false), Some(1 << 15));
        assert!(ipc.write(GPIO_IN, u32::MAX, &mut disc));
        assert_eq!(ipc.read(GPIO_IN | MIRROR, false), Some(0));
        assert_eq!(ipc.read(GPIO_IN, true), Some(GPIO_DISC_IN));
    }
}
