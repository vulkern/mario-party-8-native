// SPDX-License-Identifier: GPL-3.0-or-later
//! Point-to-point HCI ACL packets for the Wii's Bluetooth 2.0 + EDR profile.
//!
//! USB bulk transfers carry a raw ACL packet without an H4 type byte. The Wii
//! profile uses Packet Boundary 1 for continuation and 2 for a start packet.
//! An unfragmented PDU also uses 2. The L2CAP length determines whether a start
//! contains a whole PDU. PB 0 was added in Bluetooth 2.1 and the explicit
//! complete-PDU flag in later AMP profiles is outside this BR/EDR model.
//!
//! ```
//! use mp8_disc::wii_bluetooth_acl::{AclPacket, Boundary, MAX_FRAME_LEN};
//!
//! let packet = AclPacket {
//!     handle: 0x0100,
//!     boundary: Boundary::Start,
//!     payload: &[8, 0, 1, 0, 2, 1, 4, 0, 0x11, 0, 0x40, 0],
//! };
//! let mut storage = [0; MAX_FRAME_LEN];
//! let written = packet.encode(&mut storage)?;
//! assert_eq!(AclPacket::decode(&storage[..written])?, packet);
//! # Ok::<(), mp8_disc::wii_bluetooth_acl::AclError>(())
//! ```

use std::fmt;

const HEADER_LEN: usize = 4;
const HANDLE_MASK: u16 = 0x0fff;
const MAX_HANDLE: u16 = 0x0eff;
const BOUNDARY_SHIFT: u32 = 12;
const BROADCAST_SHIFT: u32 = 14;

/// The ACL payload size reported to the guest by Read Buffer Size.
pub const MAX_PAYLOAD_LEN: usize = 339;

/// Maximum number of bytes required to encode any supported frame, including its header.
pub const MAX_FRAME_LEN: usize = HEADER_LEN + MAX_PAYLOAD_LEN;

/// Wii packet-boundary flags in the HCI ACL header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum Boundary {
    /// A continuation fragment of the current L2CAP PDU on this handle.
    Continuation = 1,
    /// The first fragment, or a whole unfragmented L2CAP PDU.
    Start = 2,
}

/// Failure to decode or encode a complete Wii ACL frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AclError {
    /// The input ended before the four-byte header.
    TruncatedHeader,
    /// The data length in the header differs from the input payload size.
    LengthMismatch { declared: usize, actual: usize },
    /// The payload exceeds the Wii controller limit.
    PayloadTooLarge { length: usize },
    /// The handle is outside the BR/EDR range `0x0000..=0x0eff`.
    InvalidHandle { handle: u16 },
    /// The raw two-bit packet-boundary value is unsupported by the Wii profile.
    UnsupportedBoundary { bits: u8 },
    /// The broadcast field is nonzero. The codec handles point-to-point packets.
    UnsupportedBroadcast { bits: u8 },
    /// The destination cannot hold the full encoded frame.
    OutputTooSmall { required: usize },
}

impl fmt::Display for AclError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TruncatedHeader => f.write_str("truncated HCI ACL header"),
            Self::LengthMismatch { declared, actual } => {
                write!(
                    f,
                    "HCI ACL header declares {declared} payload bytes, got {actual}"
                )
            }
            Self::PayloadTooLarge { length } => {
                write!(
                    f,
                    "HCI ACL payload of {length} bytes exceeds {MAX_PAYLOAD_LEN} bytes"
                )
            }
            Self::InvalidHandle { handle } => write!(f, "invalid HCI ACL handle {handle:#06x}"),
            Self::UnsupportedBoundary { bits } => {
                write!(f, "unsupported HCI ACL boundary flag {bits:#04b}")
            }
            Self::UnsupportedBroadcast { bits } => {
                write!(f, "unsupported HCI ACL broadcast flag {bits:#04b}")
            }
            Self::OutputTooSmall { required } => {
                write!(f, "HCI ACL output requires {required} bytes")
            }
        }
    }
}

impl std::error::Error for AclError {}

/// One point-to-point HCI ACL packet with a borrowed payload.
///
/// This codec does not reassemble fragments or look up active connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AclPacket<'a> {
    /// The connection handle, without packet-boundary or broadcast bits.
    pub handle: u16,
    /// How this packet fits into an L2CAP PDU.
    pub boundary: Boundary,
    /// Bytes after the four-byte HCI header.
    pub payload: &'a [u8],
}

impl<'a> AclPacket<'a> {
    /// Borrow one exact HCI ACL frame, including its four-byte header.
    ///
    /// Extra bytes at the end, such as a second concatenated packet, cause a
    /// length error. Fragment payloads remain opaque.
    pub fn decode(frame: &'a [u8]) -> Result<Self, AclError> {
        let Some((&[flags_low, flags_high, len_low, len_high], payload)) =
            frame.split_first_chunk::<HEADER_LEN>()
        else {
            return Err(AclError::TruncatedHeader);
        };
        let declared = usize::from(u16::from_le_bytes([len_low, len_high]));
        if payload.len() != declared {
            return Err(AclError::LengthMismatch {
                declared,
                actual: payload.len(),
            });
        }
        let flags = u16::from_le_bytes([flags_low, flags_high]);
        let handle = flags & HANDLE_MASK;
        validate_size_and_handle(declared, handle)?;

        let broadcast = (flags >> BROADCAST_SHIFT) as u8;
        if broadcast != 0 {
            return Err(AclError::UnsupportedBroadcast { bits: broadcast });
        }
        let boundary = match ((flags >> BOUNDARY_SHIFT) & 3) as u8 {
            1 => Boundary::Continuation,
            2 => Boundary::Start,
            bits => return Err(AclError::UnsupportedBoundary { bits }),
        };
        Ok(Self {
            handle,
            boundary,
            payload,
        })
    }

    /// Write a frame into caller-owned storage and return its size.
    ///
    /// On error the destination is untouched. Only the frame bytes are written.
    pub fn encode(self, output: &mut [u8]) -> Result<usize, AclError> {
        let length = self.payload.len();
        validate_size_and_handle(length, self.handle)?;
        let required = HEADER_LEN + length;
        let frame = output
            .get_mut(..required)
            .ok_or(AclError::OutputTooSmall { required })?;
        let flags = self.handle | ((self.boundary as u16) << BOUNDARY_SHIFT);
        frame[..2].copy_from_slice(&flags.to_le_bytes());
        frame[2..HEADER_LEN].copy_from_slice(&(length as u16).to_le_bytes());
        frame[HEADER_LEN..].copy_from_slice(self.payload);
        Ok(required)
    }
}

fn validate_size_and_handle(length: usize, handle: u16) -> Result<(), AclError> {
    if length > MAX_PAYLOAD_LEN {
        return Err(AclError::PayloadTooLarge { length });
    }
    if handle > MAX_HANDLE {
        return Err(AclError::InvalidHandle { handle });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_wii_start_and_continuation_flags_and_little_endian_fields() {
        let link_open = [
            0x00, 0x21, 12, 0, // HCI ACL, start, connection 0x100
            8, 0, 1, 0, // L2CAP basic header for the signaling channel
            2, 1, 4, 0, 0x11, 0, 0x40, 0, // HID control channel connection request
        ];
        let continuation = [0x00, 0x11, 3, 0, 0xaa, 0xbb, 0xcc];
        for (wire, boundary) in [
            (&link_open[..], Boundary::Start),
            (&continuation, Boundary::Continuation),
        ] {
            let packet = AclPacket::decode(wire).unwrap();
            assert_eq!(packet.handle, 0x100);
            assert_eq!(packet.boundary, boundary);
            assert_eq!(packet.payload, &wire[HEADER_LEN..]);
            let mut output = [0xcc; 20];
            assert_eq!(packet.encode(&mut output), Ok(wire.len()));
            assert_eq!(&output[..wire.len()], wire);
            assert!(output[wire.len()..].iter().all(|byte| *byte == 0xcc));
        }
    }

    #[test]
    fn enforces_advertised_payload_limit_in_both_directions() {
        let payload = [0xd5; MAX_PAYLOAD_LEN];
        let packet = AclPacket {
            handle: MAX_HANDLE,
            boundary: Boundary::Start,
            payload: &payload,
        };
        let mut frame = [0xcc; HEADER_LEN + MAX_PAYLOAD_LEN + 1];
        let written = packet.encode(&mut frame).unwrap();
        assert_eq!(written, HEADER_LEN + MAX_PAYLOAD_LEN);
        assert_eq!(&frame[..HEADER_LEN], &[0xff, 0x2e, 0x53, 0x01]);
        assert_eq!(AclPacket::decode(&frame[..written]), Ok(packet));
        assert_eq!(frame[written], 0xcc);

        let mut large_frame = frame;
        large_frame[2] = 0x54;
        let error = AclError::PayloadTooLarge {
            length: MAX_PAYLOAD_LEN + 1,
        };
        assert_eq!(AclPacket::decode(&large_frame), Err(error));
        let too_large = AclPacket {
            payload: &[0; MAX_PAYLOAD_LEN + 1],
            ..packet
        };
        assert_eq!(too_large.encode(&mut frame), Err(error));
        assert_eq!(frame[written], 0xcc);
    }

    #[test]
    fn rejects_length_mismatches_unsupported_flags_and_reserved_handles() {
        assert_eq!(
            AclPacket::decode(&[0, 0x21, 0]),
            Err(AclError::TruncatedHeader)
        );
        for (declared, actual) in [(1, 0), (0, 1)] {
            let frame = [0, 0x21, declared as u8, 0, 0];
            assert_eq!(
                AclPacket::decode(&frame[..HEADER_LEN + actual]),
                Err(AclError::LengthMismatch { declared, actual })
            );
        }
        for bits in [0, 3] {
            let frame = [0, (bits << 4) | 1, 0, 0];
            assert_eq!(
                AclPacket::decode(&frame),
                Err(AclError::UnsupportedBoundary { bits })
            );
        }
        for bits in 1..=3 {
            let frame = [0, (bits << 6) | 0x21, 0, 0];
            assert_eq!(
                AclPacket::decode(&frame),
                Err(AclError::UnsupportedBroadcast { bits })
            );
        }
        assert_eq!(
            AclPacket::decode(&[0, 0x2f, 0, 0]),
            Err(AclError::InvalidHandle { handle: 0x0f00 })
        );
    }

    #[test]
    fn encoding_errors_leave_the_destination_unchanged() {
        let mut output = [0xcc; 4];
        let packet = AclPacket {
            handle: 0x100,
            boundary: Boundary::Start,
            payload: &[0x41],
        };
        assert_eq!(
            packet.encode(&mut output),
            Err(AclError::OutputTooSmall { required: 5 })
        );
        let invalid_handle = AclPacket {
            handle: 0x1100,
            payload: &[],
            ..packet
        };
        assert_eq!(
            invalid_handle.encode(&mut output),
            Err(AclError::InvalidHandle { handle: 0x1100 })
        );
        assert_eq!(output, [0xcc; 4]);
        let empty = AclPacket {
            payload: &[],
            ..packet
        };
        assert_eq!(empty.encode(&mut output), Ok(HEADER_LEN));
        assert_eq!(AclPacket::decode(&output), Ok(empty));
    }
}
