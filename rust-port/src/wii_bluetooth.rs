// SPDX-License-Identifier: GPL-3.0-or-later
//! Command and event framing for the Wii's virtual Bluetooth controller.
//!
//! The Wii USB control and interrupt transfers carry raw HCI packets.
//! The IOS USB adapter submits commands and retrieves their events independently.
//! This module has no radio, link, or remote-controller state.
//!
//! Packet framing follows Bluetooth Core Specification Volume 4 Part E.
//! The virtual adapter's initialization values use Dolphin's Wii profile.
//! <https://github.com/dolphin-emu/dolphin/tree/master/Source/Core/Core/IOS/USB/Bluetooth>

const RESET: u16 = 0x0c03;
const READ_SCAN_ENABLE: u16 = 0x0c19;
const WRITE_SCAN_ENABLE: u16 = 0x0c1a;
const READ_LOCAL_VERSION: u16 = 0x1001;
const READ_LOCAL_FEATURES: u16 = 0x1003;
const READ_BUFFER_SIZE: u16 = 0x1005;
const READ_BD_ADDR: u16 = 0x1009;

const COMMAND_COMPLETE: u8 = 0x0e;
const SUCCESS: u8 = 0;
const UNKNOWN_COMMAND: u8 = 0x01;
const INVALID_COMMAND_PARAMETERS: u8 = 0x12;
const COMMAND_CREDITS: u8 = 1;
const COMMAND_HEADER_LEN: usize = 3;
pub(crate) const MAX_COMMAND_LEN: usize = COMMAND_HEADER_LEN + u8::MAX as usize;
const COMPLETE_HEADER_LEN: usize = 6;
const MAX_COMPLETE_LEN: usize = COMPLETE_HEADER_LEN + 8;

const BD_ADDR: [u8; 6] = [0x11, 0x02, 0x19, 0x79, 0x00, 0xff];
const LOCAL_VERSION: [u8; 8] = [
    0x03, // HCI version
    0xa7, 0x40, // HCI revision
    0x03, // LMP version
    0x0f, 0x00, // Manufacturer
    0x0e, 0x43, // LMP subversion
];
const LOCAL_FEATURES: [u8; 8] = [0xff, 0xff, 0x8d, 0xfe, 0x9b, 0xf9, 0x00, 0x80];
const BUFFER_SIZE: [u8; 7] = [
    0x53, 0x01, // ACL packet length (339)
    64,   // SCO packet length
    10, 0, // ACL packet count expected by the Wii host stack
    0, 0, // SCO packet count
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommandError {
    MissingHeader,
    LengthMismatch { declared: usize, actual: usize },
    EventPending,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EventBufferTooSmall {
    pub(crate) required: usize,
}

struct CompleteEvent {
    bytes: [u8; MAX_COMPLETE_LEN],
    len: usize,
}

impl CompleteEvent {
    fn new(opcode: u16, status: u8, data: &[u8]) -> Self {
        let len = COMPLETE_HEADER_LEN + data.len();
        let mut bytes = [0; MAX_COMPLETE_LEN];
        bytes[0] = COMMAND_COMPLETE;
        bytes[1] = (len - 2) as u8;
        bytes[2] = COMMAND_CREDITS;
        bytes[3..5].copy_from_slice(&opcode.to_le_bytes());
        bytes[5] = status;
        bytes[COMPLETE_HEADER_LEN..len].copy_from_slice(data);
        Self { bytes, len }
    }
}

#[derive(Default)]
pub(crate) struct WiiBluetooth {
    pending: Option<CompleteEvent>,
    scan_enable: u8,
}

impl WiiBluetooth {
    /// Submit one complete HCI command without a USB setup header or H4 packet type.
    ///
    /// A malformed packet or an outstanding event leaves controller state intact.
    /// A valid packet earns one event, including when its command returns an HCI error.
    pub(crate) fn submit_command(&mut self, packet: &[u8]) -> Result<(), CommandError> {
        let Some((&[low, high, length], parameters)) =
            packet.split_first_chunk::<COMMAND_HEADER_LEN>()
        else {
            return Err(CommandError::MissingHeader);
        };
        let declared = usize::from(length);
        if parameters.len() != declared {
            return Err(CommandError::LengthMismatch {
                declared,
                actual: parameters.len(),
            });
        }
        if self.pending.is_some() {
            return Err(CommandError::EventPending);
        }

        let opcode = u16::from_le_bytes([low, high]);
        let scan_enable = [self.scan_enable];
        let (status, data): (u8, &[u8]) = match (opcode, parameters) {
            (RESET, []) => {
                self.scan_enable = 0;
                (SUCCESS, &[])
            }
            (READ_SCAN_ENABLE, []) => (SUCCESS, &scan_enable),
            (WRITE_SCAN_ENABLE, [mode @ 0..=3]) => {
                self.scan_enable = *mode;
                (SUCCESS, &[])
            }
            (READ_LOCAL_VERSION, []) => (SUCCESS, &LOCAL_VERSION),
            (READ_LOCAL_FEATURES, []) => (SUCCESS, &LOCAL_FEATURES),
            (READ_BUFFER_SIZE, []) => (SUCCESS, &BUFFER_SIZE),
            (READ_BD_ADDR, []) => (SUCCESS, &BD_ADDR),
            (
                RESET | READ_SCAN_ENABLE | WRITE_SCAN_ENABLE | READ_LOCAL_VERSION
                | READ_LOCAL_FEATURES | READ_BUFFER_SIZE | READ_BD_ADDR,
                _,
            ) => (INVALID_COMMAND_PARAMETERS, &[]),
            _ => (UNKNOWN_COMMAND, &[]),
        };
        self.pending = Some(CompleteEvent::new(opcode, status, data));
        Ok(())
    }

    /// Copy and consume the oldest event, or return None while the endpoint is idle.
    ///
    /// A short destination retains the event and writes no bytes.
    pub(crate) fn read_event(
        &mut self,
        output: &mut [u8],
    ) -> Result<Option<usize>, EventBufferTooSmall> {
        let Some(event) = &self.pending else {
            return Ok(None);
        };
        let Some(destination) = output.get_mut(..event.len) else {
            return Err(EventBufferTooSmall {
                required: event.len,
            });
        };
        destination.copy_from_slice(&event.bytes[..event.len]);
        let len = event.len;
        self.pending = None;
        Ok(Some(len))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expect_event(adapter: &mut WiiBluetooth, bytes: &[u8]) {
        let mut output = [0xcc; MAX_COMPLETE_LEN + 1];
        assert_eq!(adapter.read_event(&mut output), Ok(Some(bytes.len())));
        assert_eq!(&output[..bytes.len()], bytes);
        assert!(output[bytes.len()..].iter().all(|byte| *byte == 0xcc));
        assert_eq!(adapter.read_event(&mut output), Ok(None));
    }

    #[test]
    fn wii_profile_returns_exact_packets_in_usb_wire_order() {
        let mut adapter = WiiBluetooth::default();
        let commands: &[([u8; 3], &[u8])] = &[
            ([0x03, 0x0c, 0], &[0x0e, 4, 1, 0x03, 0x0c, 0]),
            (
                [0x09, 0x10, 0],
                &[
                    0x0e, 10, 1, 0x09, 0x10, 0, 0x11, 0x02, 0x19, 0x79, 0x00, 0xff,
                ],
            ),
            (
                [0x01, 0x10, 0],
                &[
                    0x0e, 12, 1, 0x01, 0x10, 0, 0x03, 0xa7, 0x40, 0x03, 0x0f, 0x00, 0x0e, 0x43,
                ],
            ),
            (
                [0x05, 0x10, 0],
                &[0x0e, 11, 1, 0x05, 0x10, 0, 0x53, 0x01, 64, 10, 0, 0, 0],
            ),
            (
                [0x03, 0x10, 0],
                &[
                    0x0e, 12, 1, 0x03, 0x10, 0, 0xff, 0xff, 0x8d, 0xfe, 0x9b, 0xf9, 0x00, 0x80,
                ],
            ),
        ];
        for (command, event) in commands {
            assert_eq!(adapter.submit_command(command), Ok(()));
            expect_event(&mut adapter, event);
        }
    }

    #[test]
    fn rejects_truncation_trailing_bytes_and_overlong_packets_without_an_event() {
        let mut adapter = WiiBluetooth::default();
        let mut output = [0xcc; MAX_COMPLETE_LEN];
        for packet in [&[][..], &[3], &[3, 12]] {
            assert_eq!(
                adapter.submit_command(packet),
                Err(CommandError::MissingHeader)
            );
        }
        assert_eq!(
            adapter.submit_command(&[3, 12, 1]),
            Err(CommandError::LengthMismatch {
                declared: 1,
                actual: 0
            })
        );
        assert_eq!(
            adapter.submit_command(&[3, 12, 0, 0]),
            Err(CommandError::LengthMismatch {
                declared: 0,
                actual: 1
            })
        );
        let mut packet = [0; MAX_COMMAND_LEN + 1];
        packet[2] = 255;
        assert_eq!(
            adapter.submit_command(&packet),
            Err(CommandError::LengthMismatch {
                declared: 255,
                actual: 256
            })
        );
        assert_eq!(adapter.read_event(&mut output), Ok(None));
        assert_eq!(output, [0xcc; MAX_COMPLETE_LEN]);
    }

    #[test]
    fn valid_frames_return_protocol_errors_for_unsupported_or_invalid_commands() {
        let mut adapter = WiiBluetooth::default();
        // The largest possible command body can still be framed for an unknown opcode.
        let mut packet = [0; MAX_COMMAND_LEN];
        packet[..3].copy_from_slice(&[0xf0, 0xfc, 255]);
        assert_eq!(adapter.submit_command(&packet), Ok(()));
        expect_event(&mut adapter, &[0x0e, 4, 1, 0xf0, 0xfc, 0x01]);

        assert_eq!(adapter.submit_command(&[3, 12, 1, 1]), Ok(()));
        expect_event(&mut adapter, &[0x0e, 4, 1, 3, 12, 0x12]);
    }

    #[test]
    fn short_interrupt_read_and_busy_submit_leave_the_queued_event_intact() {
        let mut adapter = WiiBluetooth::default();
        assert_eq!(adapter.submit_command(&[3, 12, 0]), Ok(()));
        let mut small = [0xcc; 5];
        assert_eq!(
            adapter.read_event(&mut small),
            Err(EventBufferTooSmall { required: 6 })
        );
        assert_eq!(small, [0xcc; 5]);
        assert_eq!(
            adapter.submit_command(&[9, 16, 0]),
            Err(CommandError::EventPending)
        );
        assert_eq!(
            adapter.submit_command(&[3]),
            Err(CommandError::MissingHeader)
        );
        expect_event(&mut adapter, &[0x0e, 4, 1, 3, 12, 0]);
        assert_eq!(adapter.submit_command(&[3, 12, 0]), Ok(()));
        expect_event(&mut adapter, &[0x0e, 4, 1, 3, 12, 0]);
    }

    #[test]
    fn scan_enable_tracks_valid_writes_and_clears_on_reset() {
        let mut adapter = WiiBluetooth::default();
        let read = [0x19, 0x0c, 0];
        assert_eq!(adapter.submit_command(&read), Ok(()));
        expect_event(&mut adapter, &[0x0e, 5, 1, 0x19, 0x0c, 0, 0]);

        // Page Scan is the setting used by the Wii controller startup fixture.
        for mode in [0, 1, 3, 2] {
            assert_eq!(adapter.submit_command(&[0x1a, 0x0c, 1, mode]), Ok(()));
            expect_event(&mut adapter, &[0x0e, 4, 1, 0x1a, 0x0c, 0]);
            assert_eq!(adapter.submit_command(&read), Ok(()));
            expect_event(&mut adapter, &[0x0e, 5, 1, 0x19, 0x0c, 0, mode]);
        }

        for bad_write in [
            &[0x1a, 0x0c, 0][..],
            &[0x1a, 0x0c, 1, 4],
            &[0x1a, 0x0c, 2, 0, 0],
        ] {
            assert_eq!(adapter.submit_command(bad_write), Ok(()));
            expect_event(&mut adapter, &[0x0e, 4, 1, 0x1a, 0x0c, 0x12]);
        }
        assert_eq!(adapter.submit_command(&[0x03, 0x0c, 1, 0]), Ok(()));
        expect_event(&mut adapter, &[0x0e, 4, 1, 0x03, 0x0c, 0x12]);
        assert_eq!(adapter.submit_command(&read), Ok(()));
        expect_event(&mut adapter, &[0x0e, 5, 1, 0x19, 0x0c, 0, 2]);

        assert_eq!(adapter.submit_command(&[0x03, 0x0c, 0]), Ok(()));
        expect_event(&mut adapter, &[0x0e, 4, 1, 0x03, 0x0c, 0]);
        assert_eq!(adapter.submit_command(&read), Ok(()));
        expect_event(&mut adapter, &[0x0e, 5, 1, 0x19, 0x0c, 0, 0]);
    }
}
