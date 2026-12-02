// SPDX-License-Identifier: GPL-3.0-or-later
//! Wii Remote HID reports for a virtual remote with no external attachment.

use std::fmt;

const HID_INPUT: u8 = 0xa1;
const MAX_REPORT_LEN: usize = 23;
const CALIBRATION: [u8; 10] = [0x80, 0x80, 0x80, 0, 0x9a, 0x9a, 0x9a, 0, 0x40, 0xe3];
const MAX_EEPROM_ADDRESS: usize = 0x1700;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RemoteReport {
    bytes: [u8; MAX_REPORT_LEN],
    length: usize,
}

impl RemoteReport {
    fn new(id: u8, buttons: u16, length: usize) -> Self {
        let mut bytes = [0; MAX_REPORT_LEN];
        bytes[..2].copy_from_slice(&[HID_INPUT, id]);
        bytes[2..4].copy_from_slice(&(buttons & 0x1f9f).to_be_bytes());
        Self { bytes, length }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.length]
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InfraredDot {
    pub x: u16,
    pub y: u16,
    pub size: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RemoteSample {
    /// Held buttons in the Wii WPAD bit layout.
    pub buttons: u16,
    /// Raw accelerometer units. Zero gravity is 512 and one g is 616.
    pub acceleration: [u16; 3],
    pub infrared: [Option<InfraredDot>; 4],
}

impl Default for RemoteSample {
    fn default() -> Self {
        Self {
            buttons: 0,
            acceleration: [512, 512, 616],
            infrared: [None; 4],
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutputReportError {
    InvalidLength,
    UnsupportedCommand(u8),
    UnsupportedMode(u8),
}

impl fmt::Display for OutputReportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::InvalidLength => formatter.write_str("invalid Wii Remote output report length"),
            Self::UnsupportedCommand(id) => {
                write!(formatter, "unsupported Wii Remote report {id:#04x}")
            }
            Self::UnsupportedMode(mode) => {
                write!(formatter, "unsupported Wii Remote data mode {mode:#04x}")
            }
        }
    }
}

impl std::error::Error for OutputReportError {}

struct MemoryRead {
    space: u8,
    slave: u8,
    address: usize,
    remaining: usize,
}

/// Report protocol state of one connected virtual remote.
pub struct RemoteReports {
    mode: u8,
    continuous: bool,
    rumble: bool,
    leds: u8,
    infrared_enabled: bool,
    camera: [u8; 256],
    read: Option<MemoryRead>,
}

impl Default for RemoteReports {
    fn default() -> Self {
        Self {
            mode: 0x30,
            continuous: false,
            rumble: false,
            leds: 0,
            infrared_enabled: false,
            camera: [0; 256],
            read: None,
        }
    }
}

impl RemoteReports {
    pub fn continuous(&self) -> bool {
        self.continuous
    }

    pub fn rumble(&self) -> bool {
        self.rumble
    }

    pub fn status(&self, buttons: u16) -> RemoteReport {
        let mut response = RemoteReport::new(0x20, buttons, 8);
        response.bytes[4] = self.leds | (u8::from(self.infrared_enabled) << 3);
        response.bytes[7] = 0xc8;
        response
    }

    /// Process an output report starting at its Wii report ID, after HID framing.
    /// For memory reads, this returns the first chunk. Call `next_read_reply` for others.
    pub fn receive_output(
        &mut self,
        report: &[u8],
        buttons: u16,
    ) -> Result<Option<RemoteReport>, OutputReportError> {
        let &[id, flags, ref payload @ ..] = report else {
            return Err(OutputReportError::InvalidLength);
        };
        let reply = match (id, payload) {
            (0x10, []) => None,
            (0x11, []) => {
                self.leds = flags & 0xf0;
                (flags & 2 != 0).then(|| acknowledgement(id, buttons, 0))
            }
            (0x12, [mode]) => {
                if !matches!(mode, 0x30 | 0x31 | 0x33 | 0x36 | 0x37) {
                    return Err(OutputReportError::UnsupportedMode(*mode));
                }
                self.mode = *mode;
                self.continuous = flags & 4 != 0;
                Some(acknowledgement(id, buttons, 0))
            }
            (0x13 | 0x1a, []) => {
                if id == 0x13 {
                    self.infrared_enabled = flags & 4 != 0;
                }
                (flags & 2 != 0).then(|| acknowledgement(id, buttons, 0))
            }
            (0x15, []) => Some(self.status(buttons)),
            (0x16, [slave, hi, lo, length, data @ ..])
                if (1..=16).contains(length) && data.len() >= usize::from(*length) =>
            {
                let space = (flags >> 2) & 3;
                let start = usize::from(u16::from_be_bytes([*hi, *lo]));
                let length = usize::from(*length);
                let end = start + length;
                let accepted = space == 1 && *slave & 0xfe == 0xb0 && end <= self.camera.len();
                if accepted {
                    self.camera[start..end].copy_from_slice(&data[..length]);
                }
                Some(acknowledgement(id, buttons, if accepted { 0 } else { 7 }))
            }
            (0x17, [slave, hi, lo, count_hi, count_lo]) => {
                self.read = Some(MemoryRead {
                    space: (flags >> 2) & 3,
                    slave: *slave & 0xfe,
                    address: usize::from(u16::from_be_bytes([*hi, *lo])),
                    remaining: usize::from(u16::from_be_bytes([*count_hi, *count_lo])),
                });
                self.next_read_reply(buttons)
            }
            (0x10..=0x13 | 0x15..=0x17 | 0x1a, _) => {
                return Err(OutputReportError::InvalidLength);
            }
            _ => return Err(OutputReportError::UnsupportedCommand(id)),
        };
        self.rumble = flags & 1 != 0;
        Ok(reply)
    }

    pub fn next_read_reply(&mut self, buttons: u16) -> Option<RemoteReport> {
        let mut read = self.read.take()?;
        let mut reply = RemoteReport::new(0x21, buttons, MAX_REPORT_LEN);
        reply.bytes[5..7].copy_from_slice(&(read.address as u16).to_be_bytes());
        let count = read.remaining.min(16);
        let end = read.address + count;
        if count == 0 {
            reply.bytes[4] = 0xf8;
            return Some(reply);
        }
        reply.bytes[4] = ((count - 1) as u8) << 4;
        let output = &mut reply.bytes[7..7 + count];
        match (read.space, read.slave) {
            (0, _) if end <= MAX_EEPROM_ADDRESS => {
                for (address, byte) in (read.address..end).zip(output) {
                    *byte = calibration_byte(address);
                }
            }
            (1, 0xb0) if end <= self.camera.len() => {
                output.copy_from_slice(&self.camera[read.address..end]);
            }
            _ => {
                reply.bytes[4] = if read.space == 0 { 0xf8 } else { 0xf7 };
                return Some(reply);
            }
        }
        read.address = end;
        read.remaining -= count;
        if read.remaining != 0 {
            self.read = Some(read);
        }
        Some(reply)
    }

    pub fn sample_report(&self, sample: &RemoteSample) -> RemoteReport {
        let length = match self.mode {
            0x30 => 4,
            0x31 => 7,
            0x33 => 19,
            _ => MAX_REPORT_LEN,
        };
        let mut reply = RemoteReport::new(self.mode, sample.buttons, length);
        if matches!(self.mode, 0x31 | 0x33 | 0x37) {
            let [x, y, z] = sample.acceleration.map(|axis| axis.min(1023));
            reply.bytes[2] |= ((x & 3) << 5) as u8;
            reply.bytes[3] |= (((y & 2) << 4) | ((z & 2) << 5)) as u8;
            reply.bytes[4..7].copy_from_slice(&[x, y, z].map(|axis| (axis >> 2) as u8));
        }
        let (start, count, expected_mode) = match self.mode {
            0x33 => (7, 12, 3),
            0x36 => (4, 10, 1),
            0x37 => (7, 10, 1),
            _ => return reply,
        };
        reply.bytes[start..length].fill(0xff);
        if self.infrared_enabled && self.camera[0x30] == 8 && self.camera[0x33] == expected_mode {
            pack_infrared(
                &mut reply.bytes[start..start + count],
                &sample.infrared,
                expected_mode,
            );
        }
        reply
    }
}

fn acknowledgement(id: u8, buttons: u16, error: u8) -> RemoteReport {
    let mut reply = RemoteReport::new(0x22, buttons, 6);
    reply.bytes[4..6].copy_from_slice(&[id, error]);
    reply
}

fn calibration_byte(address: usize) -> u8 {
    for start in [0x16, 0x20] {
        if let Some(index) = address.checked_sub(start)
            && let Some(&byte) = CALIBRATION.get(index)
        {
            return byte;
        }
    }
    0
}

fn pack_infrared(output: &mut [u8], dots: &[Option<InfraredDot>; 4], mode: u8) {
    let dots = dots.map(|dot| dot.filter(|dot| dot.x < 1024 && dot.y < 768));
    if mode == 3 {
        for (bytes, dot) in output.chunks_exact_mut(3).zip(dots) {
            if let Some(dot) = dot {
                bytes.copy_from_slice(&[
                    dot.x as u8,
                    dot.y as u8,
                    (dot.size & 0xf) | (((dot.x >> 8) as u8) << 4) | (((dot.y >> 8) as u8) << 6),
                ]);
            }
        }
    } else {
        for (bytes, pair) in output.chunks_exact_mut(5).zip(dots.chunks_exact(2)) {
            for (index, dot) in pair.iter().enumerate() {
                if let Some(dot) = dot {
                    let offset = 3 * index;
                    let shift = 4 * (1 - index);
                    bytes[offset] = dot.x as u8;
                    bytes[offset + 1] = dot.y as u8;
                    bytes[2] = (bytes[2] & !(0xf << shift))
                        | ((((dot.x >> 8) | ((dot.y >> 8) << 2)) as u8) << shift);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(remote: &mut RemoteReports, request: &[u8]) -> RemoteReport {
        remote.receive_output(request, 0x1008).unwrap().unwrap()
    }

    #[test]
    fn reports_buttons_accelerometer_status_and_led_acknowledgement() {
        let mut remote = RemoteReports::default();
        let sample = RemoteSample {
            buttons: 0xffff,
            acceleration: [515, 518, 619],
            ..RemoteSample::default()
        };
        assert_eq!(
            remote.sample_report(&sample).as_bytes(),
            &[0xa1, 0x30, 0x1f, 0x9f]
        );
        assert_eq!(
            reply(&mut remote, &[0x11, 0x53]).as_bytes(),
            &[0xa1, 0x22, 0x10, 8, 0x11, 0]
        );
        assert!(remote.rumble());
        assert_eq!(
            reply(&mut remote, &[0x15, 0]).as_bytes(),
            &[0xa1, 0x20, 0x10, 8, 0x50, 0, 0, 0xc8]
        );
        assert!(!remote.rumble());
        assert_eq!(
            reply(&mut remote, &[0x12, 4, 0x31]).as_bytes(),
            &[0xa1, 0x22, 0x10, 8, 0x12, 0]
        );
        assert!(remote.continuous());
        assert_eq!(
            remote.sample_report(&sample).as_bytes(),
            &[0xa1, 0x31, 0x7f, 0xff, 128, 129, 154]
        );
        assert_eq!(
            remote.receive_output(&[0x12, 0, 0x3d], 0),
            Err(OutputReportError::UnsupportedMode(0x3d))
        );
        assert_eq!(
            remote.receive_output(&[0x16, 0x04, 0xb0, 0, 0x30, 2, 8], 0),
            Err(OutputReportError::InvalidLength)
        );
        assert!(remote.continuous());
    }

    #[test]
    fn reads_eeprom_in_bounded_chunks_and_rejects_absent_i2c_devices() {
        let mut remote = RemoteReports::default();
        let first = reply(&mut remote, &[0x17, 0, 0, 0, 0x16, 0, 20]);
        assert_eq!(
            &first.as_bytes()[..7],
            &[0xa1, 0x21, 0x10, 8, 0xf0, 0, 0x16]
        );
        assert_eq!(&first.as_bytes()[7..17], &CALIBRATION);
        assert_eq!(&first.as_bytes()[17..], &CALIBRATION[..6]);
        let second = remote.next_read_reply(0).unwrap();
        assert_eq!(
            &second.as_bytes()[..11],
            &[0xa1, 0x21, 0, 0, 0x30, 0, 0x26, 0x9a, 0, 0x40, 0xe3]
        );
        assert!(remote.next_read_reply(0).is_none());
        let missing = reply(&mut remote, &[0x17, 4, 0xa4, 0, 0xfa, 0, 6]);
        assert_eq!(
            &missing.as_bytes()[..7],
            &[0xa1, 0x21, 0x10, 8, 0xf7, 0, 0xfa]
        );
        assert_eq!(
            reply(&mut remote, &[0x16, 4, 0xa4, 0, 0xf0, 1, 0x55]).as_bytes()[5],
            7
        );
    }

    #[test]
    fn camera_requires_tracking_and_packs_both_infrared_modes() {
        let mut remote = RemoteReports::default();
        let sample = RemoteSample {
            infrared: [
                Some(InfraredDot {
                    x: 0x234,
                    y: 0x176,
                    size: 3,
                }),
                Some(InfraredDot {
                    x: 0x18a,
                    y: 0x2bc,
                    size: 9,
                }),
                Some(InfraredDot {
                    x: 0,
                    y: 768,
                    size: 0,
                }),
                None,
            ],
            ..RemoteSample::default()
        };
        reply(&mut remote, &[0x12, 0, 0x33]);
        assert_eq!(&remote.sample_report(&sample).as_bytes()[7..], &[0xff; 12]);
        reply(&mut remote, &[0x13, 6]);
        reply(&mut remote, &[0x16, 4, 0xb0, 0, 0x30, 1, 8]);
        reply(&mut remote, &[0x16, 4, 0xb0, 0, 0x33, 1, 3]);
        assert_eq!(
            &remote.sample_report(&sample).as_bytes()[7..],
            &[
                0x34, 0x76, 0x63, 0x8a, 0xbc, 0x99, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff
            ],
        );
        reply(&mut remote, &[0x16, 4, 0xb0, 0, 0x33, 1, 1]);
        reply(&mut remote, &[0x12, 0, 0x37]);
        assert_eq!(
            &remote.sample_report(&sample).as_bytes()[7..],
            &[
                0x34, 0x76, 0x69, 0x8a, 0xbc, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
                0xff, 0xff
            ],
        );
    }
}
