// SPDX-License-Identifier: GPL-3.0-or-later
//! Basic-mode L2CAP signaling for a virtual Wii Remote’s two HID channels.

use super::WiiL2capConnectionResponse;
use crate::wii_bluetooth_acl::MAX_PAYLOAD_LEN;

pub(super) const SIGNALING_CID: u16 = 1;
pub(super) const CONTROL_CID: u16 = 0x40;
pub(super) const INTERRUPT_CID: u16 = 0x41;
const CONTROL: usize = 0;
const INTERRUPT: usize = 1;
const PSMS: [u16; 2] = [0x11, 0x13];
const LOCAL_CIDS: [u16; 2] = [CONTROL_CID, INTERRUPT_CID];
const CONNECTION_REQUEST: u8 = 2;
const CONNECTION_RESPONSE: u8 = 3;
const CONFIGURATION_REQUEST: u8 = 4;
const CONFIGURATION_RESPONSE: u8 = 5;
const MTU_OPTION: u8 = 1;
const FLUSH_TIMEOUT_OPTION: u8 = 2;
const INFINITE_FLUSH_TIMEOUT: u16 = 0xffff;
const RELIABLE_FLUSH_OPTION: [u8; 4] = [FLUSH_TIMEOUT_OPTION, 2, 0xff, 0xff];
const MIN_DYNAMIC_CID: u16 = 0x0040;
const DEFAULT_MTU: u16 = 672;
const MIN_MTU: u16 = 48;
const RECEIVE_MTU: u16 = (MAX_PAYLOAD_LEN - 4) as u16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct InvalidSignal;

#[derive(Clone, Copy)]
enum SentAction {
    Connection(usize),
    AcceptConnection(usize),
    Configuration(usize),
    PeerReply { channel: usize, mtu: Option<u16> },
    None,
}

pub(super) struct OutgoingSignal {
    bytes: [u8; MAX_PAYLOAD_LEN],
    len: usize,
    action: SentAction,
}

impl OutgoingSignal {
    fn new(
        code: u8,
        id: u8,
        fields: &[u8],
        options: &[u8],
        action: SentAction,
    ) -> Result<Self, InvalidSignal> {
        let body_len = fields.len() + options.len();
        let len = 8 + body_len;
        let mut bytes = [0; MAX_PAYLOAD_LEN];
        let frame = bytes.get_mut(..len).ok_or(InvalidSignal)?;
        frame[..2].copy_from_slice(&((4 + body_len) as u16).to_le_bytes());
        frame[2..4].copy_from_slice(&SIGNALING_CID.to_le_bytes());
        frame[4..6].copy_from_slice(&[code, id]);
        frame[6..8].copy_from_slice(&(body_len as u16).to_le_bytes());
        frame[8..8 + fields.len()].copy_from_slice(fields);
        frame[8 + fields.len()..].copy_from_slice(options);
        Ok(Self { bytes, len, action })
    }

    pub(super) fn payload(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LocalConfig {
    Queued(u8),
    Sent(u8),
    Accepted,
    Rejected,
}

#[derive(Clone, Copy)]
struct Config {
    peer_cid: u16,
    local: LocalConfig,
    peer_reply_pending: bool,
    peer_mtu: Option<u16>,
}

impl Config {
    fn is_open(self) -> bool {
        self.local == LocalConfig::Accepted && self.peer_mtu.is_some()
    }
}

#[derive(Clone, Copy, Default)]
enum Channel {
    #[default]
    Idle,
    Connecting {
        id: u8,
        sent: bool,
    },
    Accepting {
        peer_cid: u16,
    },
    Configuring(Config),
}

impl Channel {
    fn is_open(self) -> bool {
        matches!(self, Self::Configuring(config) if config.is_open())
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct HidChannels {
    channels: [Channel; 2],
    next_id: u8,
    guest_starts_channels: bool,
}

impl HidChannels {
    pub(super) fn peer_cid(&self, local_cid: u16) -> Option<u16> {
        let index = channel_for(local_cid).ok()?;
        match self.channels[index] {
            Channel::Configuring(config) if config.is_open() => Some(config.peer_cid),
            _ => None,
        }
    }

    fn allocate_id(&mut self) -> u8 {
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.next_id
    }

    pub(super) fn start(&mut self) -> Option<OutgoingSignal> {
        let channel = if self.channels[CONTROL].is_open() {
            if self.guest_starts_channels {
                return None;
            }
            INTERRUPT
        } else {
            CONTROL
        };
        if !matches!(self.channels[channel], Channel::Idle) {
            return None;
        }
        let id = self.allocate_id();
        self.channels[channel] = Channel::Connecting { id, sent: false };
        let [psm_low, psm_high] = PSMS[channel].to_le_bytes();
        let [cid_low, cid_high] = LOCAL_CIDS[channel].to_le_bytes();
        Some(
            OutgoingSignal::new(
                CONNECTION_REQUEST,
                id,
                &[psm_low, psm_high, cid_low, cid_high],
                &[],
                SentAction::Connection(channel),
            )
            .expect("fixed connection request fits"),
        )
    }

    /// Apply wire side effects after the packet has reached the guest.
    pub(super) fn mark_sent(&mut self, signal: OutgoingSignal) -> Option<OutgoingSignal> {
        match signal.action {
            SentAction::Connection(channel) => {
                if let Channel::Connecting { sent, .. } = &mut self.channels[channel] {
                    *sent = true;
                }
            }
            SentAction::AcceptConnection(channel) => {
                if let Channel::Accepting { peer_cid } = self.channels[channel] {
                    return Some(self.begin_configuration(channel, peer_cid));
                }
            }
            SentAction::Configuration(channel) => {
                if let Channel::Configuring(config) = &mut self.channels[channel]
                    && let LocalConfig::Queued(id) = config.local
                {
                    config.local = LocalConfig::Sent(id);
                }
            }
            SentAction::PeerReply { channel, mtu } => {
                if let Channel::Configuring(config) = &mut self.channels[channel] {
                    config.peer_reply_pending = false;
                    config.peer_mtu = mtu;
                }
                if channel == CONTROL && self.channels[CONTROL].is_open() {
                    return self.start();
                }
            }
            SentAction::None => {}
        }
        None
    }

    /// Process one complete signaling command. Its caller owns HID and ACL flow control.
    pub(super) fn receive(
        &mut self,
        payload: &[u8],
    ) -> Result<Option<OutgoingSignal>, InvalidSignal> {
        let ([pdu_low, pdu_high, 1, 0, code, id, sig_low, sig_high], body) =
            payload.split_first_chunk::<8>().ok_or(InvalidSignal)?
        else {
            return Err(InvalidSignal);
        };
        if *id == 0
            || usize::from(u16::from_le_bytes([*pdu_low, *pdu_high])) != 4 + body.len()
            || usize::from(u16::from_le_bytes([*sig_low, *sig_high])) != body.len()
        {
            return Err(InvalidSignal);
        }
        match *code {
            CONNECTION_REQUEST => self.connection_request(*id, body).map(Some),
            CONNECTION_RESPONSE => self.connection_response(*id, body),
            CONFIGURATION_REQUEST => self.configuration_request(*id, body),
            CONFIGURATION_RESPONSE => self.configuration_response(*id, body),
            _ => Err(InvalidSignal),
        }
    }

    fn connection_request(&mut self, id: u8, body: &[u8]) -> Result<OutgoingSignal, InvalidSignal> {
        let &[psm_low, psm_high, source_low, source_high] = body else {
            return Err(InvalidSignal);
        };
        let psm = u16::from_le_bytes([psm_low, psm_high]);
        let source = u16::from_le_bytes([source_low, source_high]);
        if psm & 0x0101 != 1 || source < MIN_DYNAMIC_CID {
            return Err(InvalidSignal);
        }
        let channel = PSMS.iter().position(|&known| known == psm);
        let (destination, result, action) = match channel {
            Some(channel)
                if !matches!(self.channels[channel], Channel::Idle)
                    || self.has_peer_cid(source)
                    || (channel == INTERRUPT && !self.channels[CONTROL].is_open()) =>
            {
                (0, 4, SentAction::None)
            }
            Some(channel) => {
                self.channels[channel] = Channel::Accepting { peer_cid: source };
                if channel == CONTROL {
                    self.guest_starts_channels = true;
                }
                (
                    LOCAL_CIDS[channel],
                    0,
                    SentAction::AcceptConnection(channel),
                )
            }
            None => (0, 2, SentAction::None),
        };
        let [destination_low, destination_high] = destination.to_le_bytes();
        OutgoingSignal::new(
            CONNECTION_RESPONSE,
            id,
            &[
                destination_low,
                destination_high,
                source_low,
                source_high,
                result,
                0,
                0,
                0,
            ],
            &[],
            action,
        )
    }

    fn has_peer_cid(&self, cid: u16) -> bool {
        self.channels.iter().any(|channel| match channel {
            Channel::Accepting { peer_cid } => *peer_cid == cid,
            Channel::Configuring(config) => config.peer_cid == cid,
            _ => false,
        })
    }

    fn begin_configuration(&mut self, channel: usize, peer_cid: u16) -> OutgoingSignal {
        let id = self.allocate_id();
        self.channels[channel] = Channel::Configuring(Config {
            peer_cid,
            local: LocalConfig::Queued(id),
            peer_reply_pending: false,
            peer_mtu: None,
        });
        let [low, high] = peer_cid.to_le_bytes();
        OutgoingSignal::new(
            CONFIGURATION_REQUEST,
            id,
            &[low, high, 0, 0],
            &mtu_option(RECEIVE_MTU),
            SentAction::Configuration(channel),
        )
        .expect("fixed configuration request fits")
    }

    fn connection_response(
        &mut self,
        id: u8,
        body: &[u8],
    ) -> Result<Option<OutgoingSignal>, InvalidSignal> {
        let response = parse_connection_response(body).ok_or(InvalidSignal)?;
        let channel = self.channels.iter().position(|phase| {
            matches!(phase, Channel::Connecting { id: expected, sent: true } if *expected == id)
        }).ok_or(InvalidSignal)?;
        let peer_cid = response.destination_cid;
        let local_cid = response.source_cid;
        match (response.result, response.status) {
            (0, _) if local_cid == LOCAL_CIDS[channel] && peer_cid >= MIN_DYNAMIC_CID => {
                if self.has_peer_cid(peer_cid) {
                    return Err(InvalidSignal);
                }
                Ok(Some(self.begin_configuration(channel, peer_cid)))
            }
            (1, 0..=2) => Ok(None),
            (2..=4, _) => {
                self.channels[channel] = Channel::Idle;
                Ok(None)
            }
            _ => Err(InvalidSignal),
        }
    }

    fn configuration_request(
        &mut self,
        id: u8,
        body: &[u8],
    ) -> Result<Option<OutgoingSignal>, InvalidSignal> {
        let ([low, high, 0, 0], options) = body.split_first_chunk::<4>().ok_or(InvalidSignal)?
        else {
            return Err(InvalidSignal);
        };
        let channel = channel_for(u16::from_le_bytes([*low, *high]))?;
        let Channel::Configuring(config) = &mut self.channels[channel] else {
            return Err(InvalidSignal);
        };
        if config.peer_reply_pending
            || config.peer_mtu.is_some()
            || config.local == LocalConfig::Rejected
        {
            return Err(InvalidSignal);
        }
        let options = Options::parse(options)?;
        let mtu = options.mtu.unwrap_or(DEFAULT_MTU);
        let mut alternatives = [0; 8];
        let mut length = 0;
        if mtu < MIN_MTU {
            alternatives[..4].copy_from_slice(&mtu_option(MIN_MTU));
            length += 4;
        }
        if !options.has_reliable_flush() {
            // The virtual link has no automatic flush timer.
            alternatives[length..length + 4].copy_from_slice(&RELIABLE_FLUSH_OPTION);
            length += 4;
        }
        let unknown = options.unknown();
        let (result, response_options, accepted_mtu): (u8, &[u8], Option<u16>) =
            if !unknown.is_empty() {
                (3, unknown, None)
            } else if length != 0 {
                (1, &alternatives[..length], None)
            } else {
                (0, &[], Some(mtu))
            };
        let [peer_low, peer_high] = config.peer_cid.to_le_bytes();
        let response = OutgoingSignal::new(
            CONFIGURATION_RESPONSE,
            id,
            &[peer_low, peer_high, 0, 0, result, 0],
            response_options,
            SentAction::PeerReply {
                channel,
                mtu: accepted_mtu,
            },
        )?;
        config.peer_reply_pending = true;
        Ok(Some(response))
    }

    fn configuration_response(
        &mut self,
        id: u8,
        body: &[u8],
    ) -> Result<Option<OutgoingSignal>, InvalidSignal> {
        let ([low, high, 0, 0, rl, rh], options) =
            body.split_first_chunk::<6>().ok_or(InvalidSignal)?
        else {
            return Err(InvalidSignal);
        };
        let channel = channel_for(u16::from_le_bytes([*low, *high]))?;
        let Channel::Configuring(config) = &mut self.channels[channel] else {
            return Err(InvalidSignal);
        };
        if config.local != LocalConfig::Sent(id) {
            return Err(InvalidSignal);
        }
        let result = u16::from_le_bytes([*rl, *rh]);
        let options = Options::parse(options)?;
        match result {
            0 if options.unknown().is_empty()
                && options.has_reliable_flush()
                && options
                    .mtu
                    .is_none_or(|mtu| (MIN_MTU..=RECEIVE_MTU).contains(&mtu)) =>
            {
                config.local = LocalConfig::Accepted;
            }
            1..=3 => config.local = LocalConfig::Rejected,
            _ => return Err(InvalidSignal),
        }
        Ok(if channel == CONTROL && config.is_open() {
            self.start()
        } else {
            None
        })
    }
}

pub(super) fn connection_response_metadata(payload: &[u8]) -> Option<WiiL2capConnectionResponse> {
    let [12, 0, 1, 0, CONNECTION_RESPONSE, 1..=255, 8, 0, body @ ..] = payload else {
        return None;
    };
    parse_connection_response(body)
}

fn parse_connection_response(body: &[u8]) -> Option<WiiL2capConnectionResponse> {
    let [dl, dh, sl, sh, rl, rh, tl, th] = *body else {
        return None;
    };
    Some(WiiL2capConnectionResponse {
        destination_cid: u16::from_le_bytes([dl, dh]),
        source_cid: u16::from_le_bytes([sl, sh]),
        result: u16::from_le_bytes([rl, rh]),
        status: u16::from_le_bytes([tl, th]),
    })
}

fn channel_for(cid: u16) -> Result<usize, InvalidSignal> {
    LOCAL_CIDS
        .iter()
        .position(|&local| local == cid)
        .ok_or(InvalidSignal)
}

fn mtu_option(mtu: u16) -> [u8; 4] {
    let [low, high] = mtu.to_le_bytes();
    [MTU_OPTION, 2, low, high]
}

struct Options {
    mtu: Option<u16>,
    flush_timeout: Option<u16>,
    unknown_bytes: [u8; MAX_PAYLOAD_LEN],
    unknown_len: usize,
}

impl Options {
    fn parse(mut bytes: &[u8]) -> Result<Self, InvalidSignal> {
        let mut options = Self {
            mtu: None,
            flush_timeout: None,
            unknown_bytes: [0; MAX_PAYLOAD_LEN],
            unknown_len: 0,
        };
        while !bytes.is_empty() {
            let ([kind, size], rest) = bytes.split_first_chunk::<2>().ok_or(InvalidSignal)?;
            let size = usize::from(*size);
            let (data, rest) = rest.split_at_checked(size).ok_or(InvalidSignal)?;
            match (*kind & 0x7f, data) {
                (MTU_OPTION, &[low, high]) if options.mtu.is_none() => {
                    options.mtu = Some(u16::from_le_bytes([low, high]));
                }
                (MTU_OPTION, _) => return Err(InvalidSignal),
                (FLUSH_TIMEOUT_OPTION, &[low, high]) if options.flush_timeout.is_none() => {
                    options.flush_timeout = Some(u16::from_le_bytes([low, high]));
                }
                (FLUSH_TIMEOUT_OPTION, _) => return Err(InvalidSignal),
                _ if *kind & 0x80 == 0 => {
                    let end = options.unknown_len + size + 2;
                    options
                        .unknown_bytes
                        .get_mut(options.unknown_len..end)
                        .ok_or(InvalidSignal)?
                        .copy_from_slice(&bytes[..size + 2]);
                    options.unknown_len = end;
                }
                _ => {}
            }
            bytes = rest;
        }
        Ok(options)
    }

    fn unknown(&self) -> &[u8] {
        &self.unknown_bytes[..self.unknown_len]
    }

    fn has_reliable_flush(&self) -> bool {
        self.flush_timeout.unwrap_or(INFINITE_FLUSH_TIMEOUT) == INFINITE_FLUSH_TIMEOUT
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refused_connection_can_retry_and_stale_replies_do_not_advance_it() {
        let mut hid = HidChannels::default();
        let first = hid.start().unwrap();
        assert!(hid.start().is_none());
        assert_eq!(first.payload()[5], 1);
        assert!(hid.mark_sent(first).is_none());
        let mut response = [12, 0, 1, 0, 3, 1, 8, 0, 0, 0, 0x40, 0, 2, 0, 0, 0];
        assert!(hid.receive(&response).unwrap().is_none());
        let retry = hid.start().unwrap();
        assert_eq!(retry.payload()[5], 2);
        assert!(hid.mark_sent(retry).is_none());
        response[8] = 0x50;
        response[12] = 0;
        assert!(matches!(hid.receive(&response), Err(InvalidSignal)));
        response[5] = 2;
        let configuration = hid.receive(&response).unwrap().unwrap();
        assert_eq!(
            configuration.payload(),
            &[12, 0, 1, 0, 4, 3, 8, 0, 0x50, 0, 0, 0, 1, 2, 0x4f, 1]
        );
        assert!(hid.mark_sent(configuration).is_none());
        assert!(hid.start().is_none());
    }

    #[test]
    fn interrupt_is_open_only_after_both_configuration_directions() {
        let mut hid = HidChannels::default();
        let connect = hid.start().unwrap();
        assert!(hid.mark_sent(connect).is_none());
        let configure = hid
            .receive(&[12, 0, 1, 0, 3, 1, 8, 0, 0x50, 0, 0x40, 0, 0, 0, 0, 0])
            .unwrap()
            .unwrap();
        let local_reply = [10, 0, 1, 0, 5, 2, 6, 0, 0x40, 0, 0, 0, 0, 0];
        assert!(matches!(hid.receive(&local_reply), Err(InvalidSignal)));
        assert!(hid.mark_sent(configure).is_none());
        assert!(hid.receive(&local_reply).unwrap().is_none());
        let reply = hid
            .receive(&[8, 0, 1, 0, 4, 0x31, 4, 0, 0x40, 0, 0, 0])
            .unwrap()
            .unwrap();
        assert!(!hid.channels[CONTROL].is_open());
        let connect = hid.mark_sent(reply).unwrap();
        assert!(hid.channels[CONTROL].is_open());
        assert_eq!(
            connect.payload(),
            &[8, 0, 1, 0, 2, 3, 4, 0, 0x13, 0, 0x41, 0]
        );
        assert!(hid.mark_sent(connect).is_none());
        let configure = hid
            .receive(&[12, 0, 1, 0, 3, 3, 8, 0, 0x51, 0, 0x41, 0, 0, 0, 0, 0])
            .unwrap()
            .unwrap();
        assert!(hid.mark_sent(configure).is_none());
        let reply = hid
            .receive(&[8, 0, 1, 0, 4, 0x32, 4, 0, 0x41, 0, 0, 0])
            .unwrap()
            .unwrap();
        assert!(hid.mark_sent(reply).is_none());
        assert!(!hid.channels[INTERRUPT].is_open());
        let local_reply = [10, 0, 1, 0, 5, 4, 6, 0, 0x41, 0, 0, 0, 0, 0];
        assert!(hid.receive(&local_reply).unwrap().is_none());
        assert!(hid.channels[INTERRUPT].is_open());
    }

    #[test]
    fn pal_hid_configuration_accepts_infinite_flush_and_rejects_finite_values() {
        let mut hid = HidChannels::default();
        let local_request = hid.begin_configuration(CONTROL, 0x50);
        assert!(hid.mark_sent(local_request).is_none());
        let local_reply = [10, 0, 1, 0, 5, 1, 6, 0, 0x40, 0, 0, 0, 0, 0];
        assert!(hid.receive(&local_reply).unwrap().is_none());

        // PAL advertises MTU 640 and Flush Timeout 0xffff in the same packet.
        let pal = [
            16, 0, 1, 0, 4, 0x31, 12, 0, 0x40, 0, 0, 0, 1, 2, 0x80, 2, 2, 2, 0xff, 0xff,
        ];
        for timeout in [0u16, 1, 0xfffe] {
            let mut finite = pal;
            finite[18..].copy_from_slice(&timeout.to_le_bytes());
            let reject = hid.receive(&finite).unwrap().unwrap();
            assert_eq!(
                reject.payload(),
                &[
                    14, 0, 1, 0, 5, 0x31, 10, 0, 0x50, 0, 0, 0, 1, 0, 2, 2, 0xff, 0xff
                ]
            );
            assert!(hid.mark_sent(reject).is_none());
            assert!(!hid.channels[CONTROL].is_open());
        }
        let mut malformed = pal;
        malformed[17] = 3;
        assert!(matches!(hid.receive(&malformed), Err(InvalidSignal)));
        let mut duplicate = pal;
        duplicate[12] = 2;
        assert!(matches!(hid.receive(&duplicate), Err(InvalidSignal)));

        let response = hid.receive(&pal).unwrap().unwrap();
        assert_eq!(
            response.payload(),
            &[10, 0, 1, 0, 5, 0x31, 6, 0, 0x50, 0, 0, 0, 0, 0]
        );
        let interrupt_request = hid.mark_sent(response).unwrap();
        assert!(hid.channels[CONTROL].is_open());
        assert_eq!(
            interrupt_request.payload(),
            &[8, 0, 1, 0, 2, 2, 4, 0, 0x13, 0, 0x41, 0]
        );
    }
}
