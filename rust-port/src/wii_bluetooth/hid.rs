// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded HID report and timing state for an established virtual remote.

use crate::wii_remote_reports::{OutputReportError, RemoteReport, RemoteReports, RemoteSample};

const REPORT_TICKS: u64 = 607_500; // 100 Hz on the Wii's 60.75 MHz time base.
const MAX_HID_LEN: usize = 23;
const HID_HEADER_LEN: usize = 4;
const HID_SET_OUTPUT: u8 = 0x52;
const HID_DATA_OUTPUT: u8 = 0xa2;

#[derive(Clone, Copy)]
pub(super) struct HidFrame {
    bytes: [u8; HID_HEADER_LEN + MAX_HID_LEN],
    length: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_samples_are_rate_limited_coalesced_and_change_driven() {
        let mut remote = HidRemote::default();
        let mut sample = RemoteSample {
            buttons: 0x0800,
            ..Default::default()
        };
        assert!(remote.poll(0, Some(sample), true).is_none());
        assert!(remote.stream.is_none());
        remote
            .receive(&[0xa2, 0x12, 0, 0x30], None, 0x51, Some(sample))
            .unwrap();
        remote.poll(REPORT_TICKS - 1, Some(sample), true);
        assert!(remote.stream.is_none());
        remote.poll(REPORT_TICKS, Some(sample), true);
        assert_eq!(remote.stream.unwrap().as_bytes(), &[0xa1, 0x30, 8, 0]);
        sample.buttons = 0x0400;
        remote.poll(REPORT_TICKS * 2, Some(sample), true);
        assert_eq!(
            remote.stream.take().unwrap().as_bytes(),
            &[0xa1, 0x30, 4, 0]
        );
        remote.poll(REPORT_TICKS * 3, Some(sample), true);
        assert!(remote.stream.is_none());

        remote
            .receive(&[0xa2, 0x12, 0, 0x31], None, 0x51, Some(sample))
            .unwrap();
        remote.poll(REPORT_TICKS * 4, Some(sample), true);
        assert_eq!(remote.stream.take().unwrap().as_bytes()[1], 0x31);
        remote.poll(REPORT_TICKS * 5, Some(sample), true);
        assert_eq!(remote.stream.take().unwrap().as_bytes()[1], 0x31);
    }

    #[test]
    fn memory_reply_waits_for_storage_and_keeps_its_sequence() {
        let mut remote = HidRemote::default();
        let [None, Some(first)] = remote
            .receive(&[0xa2, 0x17, 0, 0, 0, 8, 0, 17], None, 0x51, None)
            .unwrap()
        else {
            panic!("memory read should return its first data report");
        };
        assert_eq!(&first.payload()[4..11], &[0xa1, 0x21, 0, 0, 0xf0, 0, 8]);
        assert!(remote.poll(0, None, false).is_none());
        assert!(remote.poll(REPORT_TICKS - 1, None, true).is_none());
        let next = remote.poll(REPORT_TICKS, None, true).unwrap();
        assert_eq!(&next.as_bytes()[..7], &[0xa1, 0x21, 0, 0, 0, 0, 24]);
        assert!(remote.poll(REPORT_TICKS * 2, None, true).is_none());
    }
}

impl HidFrame {
    fn new(cid: u16, data: &[u8]) -> Self {
        let length = HID_HEADER_LEN + data.len();
        let mut bytes = [0; HID_HEADER_LEN + MAX_HID_LEN];
        bytes[..2].copy_from_slice(&(data.len() as u16).to_le_bytes());
        bytes[2..HID_HEADER_LEN].copy_from_slice(&cid.to_le_bytes());
        bytes[HID_HEADER_LEN..length].copy_from_slice(data);
        Self { bytes, length }
    }

    pub(super) fn input(cid: u16, report: RemoteReport) -> Self {
        Self::new(cid, report.as_bytes())
    }

    pub(super) fn payload(&self) -> &[u8] {
        &self.bytes[..self.length]
    }
}

#[derive(Default)]
pub(super) struct HidRemote {
    reports: RemoteReports,
    report_mode_set: bool,
    next_report: u64,
    last_report: Option<RemoteReport>,
    pub(super) stream: Option<RemoteReport>,
    pub(super) initial_status: bool,
}

impl HidRemote {
    pub(super) fn next_report_at(&self) -> u64 {
        self.next_report
    }

    pub(super) fn status(&self, sample: Option<RemoteSample>) -> RemoteReport {
        self.reports.status(buttons(sample))
    }

    pub(super) fn receive(
        &mut self,
        bytes: &[u8],
        control_peer: Option<u16>,
        interrupt_peer: u16,
        sample: Option<RemoteSample>,
    ) -> Result<[Option<HidFrame>; 2], ()> {
        let (transaction, report) = bytes.split_first().ok_or(())?;
        let report = match (*transaction, control_peer) {
            (HID_DATA_OUTPUT, None) => report,
            (HID_SET_OUTPUT, Some(_)) => report,
            _ => return Err(()),
        };
        let response = self.reports.receive_output(report, buttons(sample));
        let changed_mode = report.first() == Some(&0x12) && response.is_ok();
        let (handshake, report) = match (control_peer, response) {
            (Some(peer), result) => {
                let status = match result {
                    Ok(_) => 0,
                    Err(OutputReportError::UnsupportedCommand(_)) => 2,
                    Err(
                        OutputReportError::InvalidLength | OutputReportError::UnsupportedMode(_),
                    ) => 4,
                };
                (Some(HidFrame::new(peer, &[status])), result.ok().flatten())
            }
            (None, Ok(report)) => (None, report),
            (None, Err(_)) => return Err(()),
        };
        if changed_mode {
            self.report_mode_set = true;
            // A mode change invalidates the unsent sample encoded in the old mode.
            self.stream = None;
            self.last_report = None;
        }
        Ok([
            handshake,
            report.map(|reply| HidFrame::input(interrupt_peer, reply)),
        ])
    }

    pub(super) fn poll(
        &mut self,
        now: u64,
        sample: Option<RemoteSample>,
        memory_room: bool,
    ) -> Option<RemoteReport> {
        if now < self.next_report {
            return None;
        }
        self.next_report = now.saturating_add(REPORT_TICKS);
        if self.report_mode_set && let Some(sample) = sample {
            let report = self.reports.sample_report(&sample);
            // Sensor modes stream steadily even with the guest's continuous
            // flag clear. Wii pointer smoothing advances on incoming reports.
            let streams_sensors = report.as_bytes()[1] != 0x30;
            if self.reports.continuous() || streams_sensors || self.last_report != Some(report) {
                self.last_report = Some(report);
                self.stream = Some(report);
            }
        }
        memory_room
            .then(|| self.reports.next_read_reply(buttons(sample)))
            .flatten()
    }
}

fn buttons(sample: Option<RemoteSample>) -> u16 {
    sample.map_or(0, |sample| sample.buttons)
}
