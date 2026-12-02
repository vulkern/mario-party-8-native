// SPDX-License-Identifier: GPL-3.0-or-later
//! The outbound HID control connection and its first configuration request.

const SIGNALING_CID: u16 = 1;
const HID_CONTROL_PSM: u16 = 0x11;
const LOCAL_CONTROL_CID: u16 = 0x40;
const CONNECTION_REQUEST: u8 = 2;
const CONNECTION_RESPONSE: u8 = 3;
const CONFIGURATION_REQUEST: u8 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct InvalidSignal;

#[derive(Clone, Copy, Default)]
enum State {
    #[default]
    Idle,
    ConnectionQueued(u8),
    AwaitingConnectionResponse(u8),
    ConfigurationQueued {
        id: u8,
        peer_cid: u16,
    },
    AwaitingConfiguration,
}

#[derive(Clone, Copy, Default)]
pub(super) struct ControlChannel {
    state: State,
    next_id: u8,
}

impl ControlChannel {
    fn allocate_id(&mut self) -> u8 {
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.next_id
    }

    pub(super) fn start(&mut self) -> bool {
        if !matches!(self.state, State::Idle) {
            return false;
        }
        self.state = State::ConnectionQueued(self.allocate_id());
        true
    }

    pub(super) fn outgoing(&self) -> Option<[u8; 12]> {
        let (code, id, first, second) = match self.state {
            State::ConnectionQueued(id) => {
                (CONNECTION_REQUEST, id, HID_CONTROL_PSM, LOCAL_CONTROL_CID)
            }
            State::ConfigurationQueued { id, peer_cid } => (CONFIGURATION_REQUEST, id, peer_cid, 0),
            _ => return None,
        };
        let [cid_low, cid_high] = SIGNALING_CID.to_le_bytes();
        let [first_low, first_high] = first.to_le_bytes();
        let [second_low, second_high] = second.to_le_bytes();
        Some([
            8,
            0,
            cid_low,
            cid_high,
            code,
            id,
            4,
            0,
            first_low,
            first_high,
            second_low,
            second_high,
        ])
    }

    pub(super) fn mark_sent(&mut self) {
        self.state = match self.state {
            State::ConnectionQueued(id) => State::AwaitingConnectionResponse(id),
            State::ConfigurationQueued { .. } => State::AwaitingConfiguration,
            state => state,
        };
    }

    /// Consume the response to the outstanding Connection Request, indicating
    /// whether it makes a Configuration Request ready to transmit.
    pub(super) fn receive(&mut self, payload: &[u8]) -> Result<bool, InvalidSignal> {
        let State::AwaitingConnectionResponse(expected_id) = self.state else {
            return Err(InvalidSignal);
        };
        let &[
            12,
            0,
            1,
            0,
            CONNECTION_RESPONSE,
            id,
            8,
            0,
            dcid_low,
            dcid_high,
            scid_low,
            scid_high,
            result_low,
            result_high,
            status_low,
            status_high,
        ] = payload
        else {
            return Err(InvalidSignal);
        };
        if id != expected_id {
            return Err(InvalidSignal);
        }
        let source = u16::from_le_bytes([scid_low, scid_high]);
        let destination = u16::from_le_bytes([dcid_low, dcid_high]);
        let result = u16::from_le_bytes([result_low, result_high]);
        let status = u16::from_le_bytes([status_low, status_high]);
        match (result, status) {
            (0, _) if source == LOCAL_CONTROL_CID && destination >= 0x0040 => {
                self.state = State::ConfigurationQueued {
                    id: self.allocate_id(),
                    peer_cid: destination,
                };
                Ok(true)
            }
            (1, 0..=2) => Ok(false),
            (2..=4, _) => {
                self.state = State::Idle;
                Ok(false)
            }
            _ => Err(InvalidSignal),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refused_connection_can_retry_and_stale_replies_do_not_advance_it() {
        let mut channel = ControlChannel::default();
        assert!(channel.start());
        assert!(!channel.start());
        assert_eq!(channel.outgoing().unwrap()[5], 1);
        channel.mark_sent();
        let mut response = [12, 0, 1, 0, 3, 1, 8, 0, 0, 0, 0x40, 0, 2, 0, 0, 0];
        assert_eq!(channel.receive(&response), Ok(false));
        assert!(channel.outgoing().is_none());
        assert!(channel.start());
        assert_eq!(channel.outgoing().unwrap()[5], 2);
        channel.mark_sent();
        response[8] = 0x50;
        response[12] = 0;
        assert_eq!(channel.receive(&response), Err(InvalidSignal));
        response[5] = 2;
        assert_eq!(channel.receive(&response), Ok(true));
        assert_eq!(
            channel.outgoing().unwrap(),
            [8, 0, 1, 0, 4, 3, 4, 0, 0x50, 0, 0, 0]
        );
        channel.mark_sent();
        assert!(!channel.start());
        assert!(channel.outgoing().is_none());
    }
}
