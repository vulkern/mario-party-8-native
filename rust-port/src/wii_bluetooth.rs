// SPDX-License-Identifier: GPL-3.0-or-later
//! Command and event framing for the Wii's virtual Bluetooth controller.
//!
//! The Wii USB control and interrupt transfers carry raw HCI packets.
//! The IOS USB adapter submits commands and retrieves their events independently.
//! Virtual connections use explicitly configured remote identities.
//!
//! Packet framing follows Bluetooth Core Specification Volume 4 Part E.
//! The virtual adapter's initialization values use Dolphin's Wii profile.
//! <https://github.com/dolphin-emu/dolphin/tree/master/Source/Core/Core/IOS/USB/Bluetooth>

use std::collections::VecDeque;

use crate::wii_bluetooth_acl::{AclError, AclPacket, Boundary};
use crate::wii_remote_identity::{BT_DINF_LEN, REMOTE_SLOTS, WiiRemoteIdentities};
use crate::wii_remote_reports::RemoteSample;

mod hid;
mod l2cap;

use hid::{HidFrame, HidRemote};
use l2cap::{CONTROL_CID, HidChannels, INTERRUPT_CID, OutgoingSignal, SIGNALING_CID};

const RESET: u16 = 0x0c03;
const DISCONNECT: u16 = 0x0406;
const ACCEPT_CONNECTION: u16 = 0x0409;
const READ_LINK_POLICY: u16 = 0x080c;
const WRITE_LINK_POLICY: u16 = 0x080d;
const READ_SCAN_ENABLE: u16 = 0x0c19;
const WRITE_SCAN_ENABLE: u16 = 0x0c1a;
const READ_LOCAL_VERSION: u16 = 0x1001;
const READ_LOCAL_FEATURES: u16 = 0x1003;
const READ_BUFFER_SIZE: u16 = 0x1005;
const READ_BD_ADDR: u16 = 0x1009;

const COMMAND_COMPLETE: u8 = 0x0e;
const COMMAND_STATUS: u8 = 0x0f;
const CONNECTION_COMPLETE: u8 = 0x03;
const CONNECTION_REQUEST: u8 = 0x04;
const DISCONNECTION_COMPLETE: u8 = 0x05;
const NUMBER_OF_COMPLETED_PACKETS: u8 = 0x13;
const SUCCESS: u8 = 0;
const UNKNOWN_COMMAND: u8 = 0x01;
const UNKNOWN_CONNECTION: u8 = 0x02;
const MEMORY_CAPACITY_EXCEEDED: u8 = 0x07;
const INVALID_COMMAND_PARAMETERS: u8 = 0x12;
const REMOTE_USER_TERMINATED: u8 = 0x13;
const LOCAL_HOST_TERMINATED: u8 = 0x16;
const COMMAND_CREDITS: u8 = 1;
const COMMAND_HEADER_LEN: usize = 3;
pub(crate) const MAX_COMMAND_LEN: usize = COMMAND_HEADER_LEN + u8::MAX as usize;
const COMPLETE_HEADER_LEN: usize = 6;
const MAX_COMPLETE_LEN: usize = COMPLETE_HEADER_LEN + 8;
const MAX_EVENTS: usize = 16;
const PAGE_SCAN: u8 = 2;
const ACL_LINK: u8 = 1;
const FIRST_REMOTE_HANDLE: u16 = 0x100;
const LINK_POLICY_MASK: u16 = 0x000f;
const MAX_HID_REPLIES: usize = 16;
const MAX_ACL_SIGNALS: usize = 16;
const HCI_TRACE_CAPACITY: usize = 16;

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

/// A bounded snapshot of the virtual Bluetooth adapter's guest traffic.
///
/// Totals are cumulative for this machine and survive guest Reset and USB close.
/// The current link counts reflect live virtual links. Only HCI opcode numbers
/// are kept in the recent trace.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WiiBluetoothDiagnostics {
    /// Valid Accept Connection commands that established a virtual link.
    pub accepted_links: u64,
    /// Successful Connection Complete events delivered to the guest.
    pub opened_links: u64,
    /// Times a remote reached open HID control and interrupt channels.
    pub hid_ready_transitions: u64,
    /// HID input, status, acknowledgement, and memory reports delivered over ACL.
    pub hid_input_reports_delivered: u64,
    /// Delivered HID reports generated from host button or sensor samples.
    pub hid_sample_reports_delivered: u64,
    /// Wii output reports accepted by the HID report codec.
    pub hid_output_reports_processed: u64,
    /// Fully framed HCI commands taken by the adapter, including unsupported ones.
    pub hci_commands_received: u64,
    /// Virtual links currently established in the adapter.
    pub connected_links: u8,
    /// Links that currently have usable HID channels.
    pub hid_ready_links: u8,
    recent: [u16; HCI_TRACE_CAPACITY],
    recent_len: usize,
}

impl WiiBluetoothDiagnostics {
    /// The most recent 16 accepted transport opcodes, oldest first.
    pub fn recent_hci_opcodes(&self) -> &[u16] {
        &self.recent[..self.recent_len]
    }

    fn record_command(&mut self, opcode: u16) {
        self.hci_commands_received = self.hci_commands_received.saturating_add(1);
        if let Some(slot) = self.recent.get_mut(self.recent_len) {
            *slot = opcode;
            self.recent_len += 1;
        } else {
            self.recent.copy_within(1.., 0);
            self.recent[HCI_TRACE_CAPACITY - 1] = opcode;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommandError {
    MissingHeader,
    LengthMismatch { declared: usize, actual: usize },
    EventPending,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AclSubmitError {
    InvalidPacket,
    EventQueueFull,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EventBufferTooSmall {
    pub(crate) required: usize,
}

#[derive(Clone, Copy)]
enum EventKind {
    CommandResponse,
    RemoteOffer(usize),
    ConnectionOpened,
    Other,
}

struct HciEvent {
    bytes: [u8; MAX_COMPLETE_LEN],
    len: usize,
    kind: EventKind,
}

impl HciEvent {
    fn complete(opcode: u16, status: u8, data: &[u8]) -> Self {
        let len = COMPLETE_HEADER_LEN + data.len();
        let mut bytes = [0; MAX_COMPLETE_LEN];
        bytes[0] = COMMAND_COMPLETE;
        bytes[1] = (len - 2) as u8;
        bytes[2] = COMMAND_CREDITS;
        bytes[3..5].copy_from_slice(&opcode.to_le_bytes());
        bytes[5] = status;
        bytes[COMPLETE_HEADER_LEN..len].copy_from_slice(data);
        Self {
            bytes,
            len,
            kind: EventKind::CommandResponse,
        }
    }

    fn from_payload(code: u8, payload: &[u8], kind: EventKind) -> Self {
        let mut bytes = [0; MAX_COMPLETE_LEN];
        let len = 2 + payload.len();
        bytes[0] = code;
        bytes[1] = payload.len() as u8;
        bytes[2..len].copy_from_slice(payload);
        Self { bytes, len, kind }
    }

    fn command_status(opcode: u16, status: u8) -> Self {
        let [low, high] = opcode.to_le_bytes();
        Self::from_payload(
            COMMAND_STATUS,
            &[status, COMMAND_CREDITS, low, high],
            EventKind::CommandResponse,
        )
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum RemoteLink {
    #[default]
    Idle,
    OfferQueued,
    AwaitingAccept,
    Connected,
    GuestDisconnected,
}

#[derive(Clone, Copy, Default)]
struct LinkData {
    policy: u16,
    hid_channels: HidChannels,
}

#[derive(Default)]
pub(crate) struct WiiBluetooth {
    events: VecDeque<HciEvent>,
    command_pending: bool,
    scan_enable: u8,
    remotes: WiiRemoteIdentities,
    links: [RemoteLink; REMOTE_SLOTS],
    link_data: [LinkData; REMOTE_SLOTS],
    acl_outgoing: VecDeque<(usize, OutgoingSignal)>,
    remote_samples: [Option<RemoteSample>; REMOTE_SLOTS],
    hid: [HidRemote; REMOTE_SLOTS],
    active_hid: u8,
    hid_replies: VecDeque<(usize, HidFrame)>,
    next_stream_slot: usize,
    next_hid_poll: u64,
    diagnostics: WiiBluetoothDiagnostics,
}

impl WiiBluetooth {
    pub(crate) fn diagnostics(&self) -> WiiBluetoothDiagnostics {
        WiiBluetoothDiagnostics {
            connected_links: self
                .links
                .iter()
                .filter(|&&link| link == RemoteLink::Connected)
                .count() as u8,
            hid_ready_links: self.active_hid.count_ones() as u8,
            ..self.diagnostics
        }
    }

    pub(crate) fn bt_dinf(&self) -> [u8; BT_DINF_LEN] {
        self.remotes.bt_dinf()
    }

    pub(crate) fn set_remote_sample(&mut self, slot: usize, sample: RemoteSample) -> bool {
        if self.remotes.identity(slot).is_none() {
            return false;
        }
        self.remote_samples[slot] = Some(sample);
        true
    }

    pub(crate) fn has_active_remotes(&self) -> bool {
        self.active_hid != 0
    }

    pub(crate) fn poll_remotes(&mut self, now: u64) -> bool {
        if !self.has_active_remotes() || now < self.next_hid_poll {
            return false;
        }
        let mut next_poll = u64::MAX;
        let mut data_ready = false;
        for slot in 0..REMOTE_SLOTS {
            if self.active_hid & (1 << slot) == 0 {
                continue;
            }
            let room = self.hid_replies.len() < MAX_HID_REPLIES;
            if let Some(report) = self.hid[slot].poll(now, self.remote_samples[slot], room) {
                let peer = self
                    .interrupt_peer(slot)
                    .expect("active HID has an interrupt peer");
                self.hid_replies
                    .push_back((slot, HidFrame::input(peer, report)));
                data_ready = true;
            }
            next_poll = next_poll.min(self.hid[slot].next_report_at());
            data_ready |= self.hid[slot].stream.is_some();
        }
        self.next_hid_poll = next_poll;
        data_ready
    }

    pub(crate) fn set_remote_enabled(&mut self, slot: usize, enabled: bool) -> bool {
        let Some(link) = self.links.get_mut(slot) else {
            return false;
        };
        if !enabled && *link == RemoteLink::Connected && self.events.len() == MAX_EVENTS {
            return false;
        }
        if self.remotes.set_enabled(slot, enabled).is_err() {
            return false;
        }
        if !enabled {
            self.events.retain(
                |event| !matches!(event.kind, EventKind::RemoteOffer(owner) if owner == slot),
            );
            if std::mem::take(link) == RemoteLink::Connected {
                self.queue_disconnection(slot, REMOTE_USER_TERMINATED);
            }
            self.clear_link_transport(slot);
            self.remote_samples[slot] = None;
        }
        self.offer_remote();
        true
    }

    /// Close the guest transport and keep the host's explicitly configured remotes.
    pub(crate) fn close_transport(&mut self) {
        self.events.clear();
        self.links.fill(RemoteLink::Idle);
        self.link_data.fill(LinkData::default());
        self.acl_outgoing.clear();
        self.active_hid = 0;
        self.hid = Default::default();
        self.hid_replies.clear();
        self.next_stream_slot = 0;
        self.next_hid_poll = 0;
        self.command_pending = false;
        self.scan_enable = 0;
    }

    /// Submit one complete HCI command without a USB setup header or H4 packet type.
    ///
    /// A malformed packet or an outstanding event leaves controller state intact.
    /// A valid packet earns a response, including when its command returns an HCI error.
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
        if self.command_pending || self.events.len() > MAX_EVENTS - 2 {
            return Err(CommandError::EventPending);
        }

        let opcode = u16::from_le_bytes([low, high]);
        self.diagnostics.record_command(opcode);
        match opcode {
            DISCONNECT => self.disconnect(parameters),
            ACCEPT_CONNECTION => self.accept_connection(parameters),
            READ_LINK_POLICY | WRITE_LINK_POLICY => {
                let event = self.link_policy(opcode, parameters);
                self.events.push_back(event);
            }
            _ => self.submit_controller_command(opcode, parameters),
        }
        self.command_pending = true;
        Ok(())
    }

    fn submit_controller_command(&mut self, opcode: u16, parameters: &[u8]) {
        let scan_enable = [self.scan_enable];
        let (status, data): (u8, &[u8]) = match (opcode, parameters) {
            (RESET, []) => {
                self.close_transport();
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
        self.events
            .push_back(HciEvent::complete(opcode, status, data));
        self.offer_remote();
    }

    fn lookup_link(&self, handle: u16) -> Option<usize> {
        let slot = usize::from(handle.checked_sub(FIRST_REMOTE_HANDLE)?);
        (self.links.get(slot) == Some(&RemoteLink::Connected)).then_some(slot)
    }

    fn clear_link_transport(&mut self, slot: usize) {
        self.link_data[slot] = LinkData::default();
        self.acl_outgoing.retain(|(owner, _)| *owner != slot);
        self.active_hid &= !(1 << slot);
        self.hid[slot] = HidRemote::default();
        self.hid_replies.retain(|(owner, _)| *owner != slot);
    }

    fn queue_disconnection(&mut self, slot: usize, reason: u8) {
        let [low, high] = remote_handle(slot).to_le_bytes();
        self.events.push_back(HciEvent::from_payload(
            DISCONNECTION_COMPLETE,
            &[SUCCESS, low, high, reason],
            EventKind::Other,
        ));
    }

    fn disconnect(&mut self, parameters: &[u8]) {
        let &[low, high, 0x05 | 0x13..=0x15 | 0x1a | 0x29 | 0x3b] = parameters else {
            self.events.push_back(HciEvent::command_status(
                DISCONNECT,
                INVALID_COMMAND_PARAMETERS,
            ));
            return;
        };
        let Some(slot) = self.lookup_link(u16::from_le_bytes([low, high])) else {
            self.events
                .push_back(HciEvent::command_status(DISCONNECT, UNKNOWN_CONNECTION));
            return;
        };

        // Keep the remote registered but wait for an explicit reconnect or reset.
        self.links[slot] = RemoteLink::GuestDisconnected;
        self.clear_link_transport(slot);
        self.events
            .push_back(HciEvent::command_status(DISCONNECT, SUCCESS));
        self.queue_disconnection(slot, LOCAL_HOST_TERMINATED);
    }

    fn link_policy(&mut self, opcode: u16, parameters: &[u8]) -> HciEvent {
        let Some((handle_bytes, settings)) = parameters.split_first_chunk::<2>() else {
            return HciEvent::complete(opcode, INVALID_COMMAND_PARAMETERS, &[]);
        };
        let policy = match (opcode, settings) {
            (READ_LINK_POLICY, []) => None,
            (WRITE_LINK_POLICY, &[low, high]) => {
                let policy = u16::from_le_bytes([low, high]);
                if policy & !LINK_POLICY_MASK != 0 {
                    return HciEvent::complete(opcode, INVALID_COMMAND_PARAMETERS, handle_bytes);
                }
                Some(policy)
            }
            _ => return HciEvent::complete(opcode, INVALID_COMMAND_PARAMETERS, handle_bytes),
        };
        let handle = u16::from_le_bytes(*handle_bytes);
        let Some(slot) = self.lookup_link(handle) else {
            return HciEvent::complete(opcode, UNKNOWN_CONNECTION, handle_bytes);
        };
        let link = &mut self.link_data[slot];
        if let Some(policy) = policy {
            if self.acl_outgoing.len() == MAX_ACL_SIGNALS {
                return HciEvent::complete(opcode, MEMORY_CAPACITY_EXCEEDED, handle_bytes);
            }
            link.policy = policy;
            if let Some(signal) = link.hid_channels.start() {
                self.acl_outgoing.push_back((slot, signal));
            }
            HciEvent::complete(opcode, SUCCESS, handle_bytes)
        } else {
            let [low, high] = link.policy.to_le_bytes();
            HciEvent::complete(
                opcode,
                SUCCESS,
                &[handle_bytes[0], handle_bytes[1], low, high],
            )
        }
    }

    /// Deliver one queued ACL packet. A short destination retains it.
    pub(crate) fn read_acl(&mut self, output: &mut [u8]) -> Result<Option<usize>, AclError> {
        if let Some((slot, signal)) = self.acl_outgoing.front() {
            let slot = *slot;
            let size = encode_acl(slot, signal.payload(), output)?;
            let (_, sent) = self
                .acl_outgoing
                .pop_front()
                .expect("the front signal was encoded");
            if let Some(signal) = self.link_data[slot].hid_channels.mark_sent(sent) {
                self.acl_outgoing.push_back((slot, signal));
            }
            self.refresh_hid(slot);
            return Ok(Some(size));
        }
        self.read_hid(output)
    }

    fn read_hid(&mut self, output: &mut [u8]) -> Result<Option<usize>, AclError> {
        if let Some(slot) = self.hid.iter().position(|slot| slot.initial_status) {
            let peer = self
                .interrupt_peer(slot)
                .expect("initial status requires an open HID channel");
            let report = self.hid[slot].status(self.remote_samples[slot]);
            let size = encode_acl(slot, HidFrame::input(peer, report).payload(), output)?;
            self.hid[slot].initial_status = false;
            self.record_hid_input();
            return Ok(Some(size));
        }
        if let Some((slot, reply)) = self.hid_replies.front() {
            let size = encode_acl(*slot, reply.payload(), output)?;
            let is_report = hid_transaction(reply) == Some(0xa1);
            self.hid_replies.pop_front();
            if is_report {
                self.record_hid_input();
            }
            return Ok(Some(size));
        }
        for offset in 0..REMOTE_SLOTS {
            let slot = (self.next_stream_slot + offset) % REMOTE_SLOTS;
            if let Some(report) = self.hid[slot].stream {
                let peer = self
                    .interrupt_peer(slot)
                    .expect("a pending sample requires an open HID channel");
                let size = encode_acl(slot, HidFrame::input(peer, report).payload(), output)?;
                self.hid[slot].stream = None;
                self.next_stream_slot = (slot + 1) % REMOTE_SLOTS;
                self.record_hid_input();
                let count = &mut self.diagnostics.hid_sample_reports_delivered;
                *count = count.saturating_add(1);
                return Ok(Some(size));
            }
        }
        Ok(None)
    }

    fn record_hid_input(&mut self) {
        let count = &mut self.diagnostics.hid_input_reports_delivered;
        *count = count.saturating_add(1);
    }

    /// Consume supported guest signaling on a live ACL link.
    pub(crate) fn submit_acl(&mut self, frame: &[u8]) -> Result<(), AclSubmitError> {
        let packet = AclPacket::decode(frame).map_err(|_| AclSubmitError::InvalidPacket)?;
        let slot = self
            .lookup_link(packet.handle)
            .ok_or(AclSubmitError::InvalidPacket)?;
        if packet.boundary != Boundary::Start {
            return Err(AclSubmitError::InvalidPacket);
        }
        if self.events.len() >= MAX_EVENTS {
            return Err(AclSubmitError::EventQueueFull);
        }
        let Some((&[low, high, cid_low, cid_high], body)) = packet.payload.split_first_chunk::<4>()
        else {
            return Err(AclSubmitError::InvalidPacket);
        };
        if usize::from(u16::from_le_bytes([low, high])) != body.len() {
            return Err(AclSubmitError::InvalidPacket);
        }
        match u16::from_le_bytes([cid_low, cid_high]) {
            SIGNALING_CID => {
                // Each accepted command can enqueue one signaling packet.
                if self.acl_outgoing.len() == MAX_ACL_SIGNALS {
                    return Err(AclSubmitError::EventQueueFull);
                }
                if let Some(signal) = self.link_data[slot]
                    .hid_channels
                    .receive(packet.payload)
                    .map_err(|_| AclSubmitError::InvalidPacket)?
                {
                    self.acl_outgoing.push_back((slot, signal));
                }
                self.refresh_hid(slot);
            }
            cid @ (CONTROL_CID | INTERRUPT_CID) => self.submit_hid(slot, cid, body)?,
            _ => return Err(AclSubmitError::InvalidPacket),
        }
        let [low, high] = packet.handle.to_le_bytes();
        self.events.push_back(HciEvent::from_payload(
            NUMBER_OF_COMPLETED_PACKETS,
            &[1, low, high, 1, 0],
            EventKind::Other,
        ));
        Ok(())
    }

    fn interrupt_peer(&self, slot: usize) -> Option<u16> {
        self.link_data[slot].hid_channels.peer_cid(INTERRUPT_CID)
    }

    fn refresh_hid(&mut self, slot: usize) {
        let bit = 1 << slot;
        if self.active_hid & bit == 0 && self.interrupt_peer(slot).is_some() {
            self.active_hid |= bit;
            self.hid[slot].initial_status = true;
            self.next_hid_poll = 0;
            let count = &mut self.diagnostics.hid_ready_transitions;
            *count = count.saturating_add(1);
        }
    }

    fn submit_hid(&mut self, slot: usize, cid: u16, data: &[u8]) -> Result<(), AclSubmitError> {
        let interrupt = self
            .interrupt_peer(slot)
            .ok_or(AclSubmitError::InvalidPacket)?;
        let control = if cid == CONTROL_CID {
            Some(
                self.link_data[slot]
                    .hid_channels
                    .peer_cid(CONTROL_CID)
                    .ok_or(AclSubmitError::InvalidPacket)?,
            )
        } else {
            None
        };
        let maximum_replies = if control.is_some() { 2 } else { 1 };
        if self.hid_replies.len() + maximum_replies > MAX_HID_REPLIES {
            return Err(AclSubmitError::EventQueueFull);
        }
        let frames = self.hid[slot]
            .receive(data, control, interrupt, self.remote_samples[slot])
            .map_err(|()| AclSubmitError::InvalidPacket)?;
        if control.is_none() || frames[0].as_ref().and_then(hid_transaction) == Some(0) {
            let count = &mut self.diagnostics.hid_output_reports_processed;
            *count = count.saturating_add(1);
        }
        self.hid_replies
            .extend(frames.into_iter().flatten().map(|frame| (slot, frame)));
        Ok(())
    }

    fn offer_remote(&mut self) {
        if self.scan_enable & PAGE_SCAN == 0
            || self.events.len() == MAX_EVENTS
            || self
                .links
                .iter()
                .any(|link| matches!(link, RemoteLink::OfferQueued | RemoteLink::AwaitingAccept))
        {
            return;
        }
        for (slot, link) in self.links.iter_mut().enumerate() {
            if *link != RemoteLink::Idle {
                continue;
            }
            let Some(remote) = self.remotes.identity(slot) else {
                continue;
            };
            let mut request = [0; 10];
            request[..6].copy_from_slice(&remote.address);
            request[6..9].copy_from_slice(&remote.class_of_device);
            request[9] = ACL_LINK;
            self.events.push_back(HciEvent::from_payload(
                CONNECTION_REQUEST,
                &request,
                EventKind::RemoteOffer(slot),
            ));
            *link = RemoteLink::OfferQueued;
            return;
        }
    }

    fn accept_connection(&mut self, parameters: &[u8]) {
        let Some((address, &[0 | 1])) = parameters.split_first_chunk::<6>() else {
            self.events.push_back(HciEvent::command_status(
                ACCEPT_CONNECTION,
                INVALID_COMMAND_PARAMETERS,
            ));
            return;
        };
        let slot = self.links.iter().enumerate().position(|(slot, link)| {
            *link == RemoteLink::AwaitingAccept
                && self
                    .remotes
                    .identity(slot)
                    .is_some_and(|remote| remote.address == *address)
        });
        let Some(slot) = slot else {
            self.events.push_back(HciEvent::command_status(
                ACCEPT_CONNECTION,
                UNKNOWN_CONNECTION,
            ));
            return;
        };

        self.links[slot] = RemoteLink::Connected;
        self.diagnostics.accepted_links = self.diagnostics.accepted_links.saturating_add(1);
        self.events
            .push_back(HciEvent::command_status(ACCEPT_CONNECTION, SUCCESS));
        let mut result = [0; 11];
        result[1..3].copy_from_slice(&remote_handle(slot).to_le_bytes());
        result[3..9].copy_from_slice(address);
        result[9] = ACL_LINK;
        self.events.push_back(HciEvent::from_payload(
            CONNECTION_COMPLETE,
            &result,
            EventKind::ConnectionOpened,
        ));
    }

    /// Copy and consume the oldest event, or return None while the endpoint is idle.
    ///
    /// A short destination retains the event and writes no bytes.
    pub(crate) fn read_event(
        &mut self,
        output: &mut [u8],
    ) -> Result<Option<usize>, EventBufferTooSmall> {
        let Some(event) = self.events.front() else {
            return Ok(None);
        };
        let Some(destination) = output.get_mut(..event.len) else {
            return Err(EventBufferTooSmall {
                required: event.len,
            });
        };
        destination.copy_from_slice(&event.bytes[..event.len]);
        let len = event.len;
        match event.kind {
            EventKind::CommandResponse => self.command_pending = false,
            EventKind::RemoteOffer(slot) => self.links[slot] = RemoteLink::AwaitingAccept,
            EventKind::ConnectionOpened => {
                self.diagnostics.opened_links = self.diagnostics.opened_links.saturating_add(1);
            }
            EventKind::Other => {}
        }
        self.events.pop_front();
        self.offer_remote();
        Ok(Some(len))
    }
}

fn remote_handle(slot: usize) -> u16 {
    FIRST_REMOTE_HANDLE + slot as u16
}

fn hid_transaction(frame: &HidFrame) -> Option<u8> {
    frame.payload().get(4).copied() // The HID transaction follows the basic L2CAP header.
}

fn encode_acl(slot: usize, payload: &[u8], output: &mut [u8]) -> Result<usize, AclError> {
    AclPacket {
        handle: remote_handle(slot),
        boundary: Boundary::Start,
        payload,
    }
    .encode(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_signaling_responses_are_bounded_without_reporting_unaccepted_packet_credit() {
        let mut adapter = WiiBluetooth::default();
        adapter.links[0] = RemoteLink::Connected;
        let frame = [0, 0x21, 12, 0, 8, 0, 1, 0, 2, 1, 4, 0, 1, 0, 0x72, 0];
        for _ in 0..MAX_ACL_SIGNALS {
            assert_eq!(adapter.submit_acl(&frame), Ok(()));
            expect_event(&mut adapter, &[0x13, 5, 1, 0, 1, 1, 0]);
        }
        assert_eq!(
            adapter.submit_acl(&frame),
            Err(AclSubmitError::EventQueueFull)
        );
        assert_eq!(adapter.read_event(&mut [0; 16]), Ok(None));
        assert_eq!(adapter.read_acl(&mut [0; 32]), Ok(Some(20)));
        assert_eq!(adapter.submit_acl(&frame), Ok(()));
        expect_event(&mut adapter, &[0x13, 5, 1, 0, 1, 1, 0]);
    }

    fn expect_next_event(adapter: &mut WiiBluetooth, bytes: &[u8]) {
        let mut output = [0xcc; MAX_COMPLETE_LEN + 1];
        assert_eq!(adapter.read_event(&mut output), Ok(Some(bytes.len())));
        assert_eq!(&output[..bytes.len()], bytes);
        assert!(output[bytes.len()..].iter().all(|byte| *byte == 0xcc));
    }

    fn expect_event(adapter: &mut WiiBluetooth, bytes: &[u8]) {
        expect_next_event(adapter, bytes);
        let mut output = [0; MAX_COMPLETE_LEN];
        assert_eq!(adapter.read_event(&mut output), Ok(None));
    }

    #[test]
    fn guest_disconnect_discards_only_its_own_traffic_and_requires_reconnect() {
        let mut adapter = WiiBluetooth::default();
        let connect_request = [0, 0x21, 12, 0, 8, 0, 1, 0, 2, 1, 4, 0, 1, 0, 0x72, 0];
        for slot in 0..2 {
            assert!(adapter.set_remote_enabled(slot, true));
            adapter.links[slot] = RemoteLink::Connected;
            adapter.link_data[slot].policy = 0xf;
            let mut frame = connect_request;
            frame[0] = slot as u8;
            assert_eq!(adapter.submit_acl(&frame), Ok(()));
            expect_event(&mut adapter, &[0x13, 5, 1, slot as u8, 1, 1, 0]);
            let status = adapter.hid[slot].status(None);
            adapter.hid[slot].stream = Some(status);
            adapter.hid[slot].initial_status = true;
            adapter
                .hid_replies
                .push_back((slot, HidFrame::input(0x50, status)));
            assert!(adapter.set_remote_sample(slot, RemoteSample::default()));
        }
        adapter.active_hid = 0b11;
        adapter.scan_enable = PAGE_SCAN;
        let disconnect = [6, 4, 3, 0, 1, 0x13];
        for rejected in [&[6, 4, 2, 0, 1][..], &[6, 4, 3, 0, 1, 0x16]] {
            assert_eq!(adapter.submit_command(rejected), Ok(()));
            expect_event(&mut adapter, &[0x0f, 4, 0x12, 1, 6, 4]);
        }
        assert_eq!(adapter.diagnostics().connected_links, 2);
        assert_eq!(adapter.submit_command(&disconnect), Ok(()));
        expect_next_event(&mut adapter, &[0x0f, 4, 0, 1, 6, 4]);
        expect_event(&mut adapter, &[5, 4, 0, 0, 1, 0x16]);
        assert_eq!(adapter.diagnostics().connected_links, 1);
        assert_eq!(adapter.diagnostics().hid_ready_links, 1);
        assert_eq!(adapter.active_hid, 0b10);
        assert_eq!(adapter.link_data[0].policy, 0);
        assert_eq!(adapter.link_data[1].policy, 0xf);
        assert!(adapter.hid[0].stream.is_none());
        assert!(adapter.hid[1].stream.is_some());
        assert!(!adapter.hid[0].initial_status);
        assert!(adapter.hid[1].initial_status);
        assert_eq!(adapter.acl_outgoing.len(), 1);
        assert_eq!(adapter.acl_outgoing[0].0, 1);
        assert_eq!(adapter.hid_replies.len(), 1);
        assert_eq!(adapter.hid_replies[0].0, 1);
        assert!(adapter.remote_samples[0].is_some());
        assert!(adapter.remotes.identity(0).is_some());
        assert_eq!(adapter.submit_command(&disconnect), Ok(()));
        expect_event(&mut adapter, &[0x0f, 4, 2, 1, 6, 4]);
        assert!(adapter.set_remote_enabled(0, false));
        assert!(adapter.set_remote_enabled(0, true));
        expect_event(
            &mut adapter,
            &[4, 10, 1, 0, 0x1f, 0x19, 0, 0, 4, 0x25, 0, 1],
        );
    }

    #[test]
    fn diagnostics_keep_only_recent_framed_hci_opcodes_across_close() {
        let mut adapter = WiiBluetooth::default();
        assert_eq!(adapter.diagnostics(), WiiBluetoothDiagnostics::default());
        assert_eq!(
            adapter.submit_command(&[3, 12]),
            Err(CommandError::MissingHeader)
        );
        for low in 0..20 {
            adapter.submit_command(&[low, 0xfc, 0]).unwrap();
            assert_eq!(
                adapter.submit_command(&[3, 12, 0]),
                Err(CommandError::EventPending)
            );
            expect_event(&mut adapter, &[0x0e, 4, 1, low, 0xfc, UNKNOWN_COMMAND]);
        }
        let reported = adapter.diagnostics();
        let expected: Vec<_> = (0xfc04..=0xfc13).collect();
        assert_eq!(reported.hci_commands_received, 20);
        assert_eq!(reported.recent_hci_opcodes(), expected);
        adapter.close_transport();
        assert_eq!(adapter.diagnostics(), reported);
    }

    #[test]
    fn hides_or_removes_undelivered_offers_and_preserves_opt_in_across_reset() {
        let mut adapter = WiiBluetooth::default();
        assert!(adapter.set_remote_enabled(1, true));
        assert!(adapter.set_remote_enabled(3, true));
        assert_eq!(adapter.read_event(&mut [0; 16]), Ok(None));

        let scan = [0x1a, 0x0c, 1, 2];
        let scan_reply = [0x0e, 4, 1, 0x1a, 0x0c, 0];
        adapter.submit_command(&scan).unwrap();
        expect_next_event(&mut adapter, &scan_reply);
        assert_eq!(
            adapter.read_event(&mut [0; 5]),
            Err(EventBufferTooSmall { required: 12 })
        );
        let accept_undelivered = [0x09, 0x04, 7, 1, 0, 0x1f, 0x19, 0, 1, 0];
        adapter.submit_command(&accept_undelivered).unwrap();
        expect_next_event(
            &mut adapter,
            &[4, 10, 1, 0, 0x1f, 0x19, 0, 1, 4, 0x25, 0, 1],
        );
        expect_event(&mut adapter, &[0x0f, 4, 2, 1, 0x09, 0x04]);

        adapter.submit_command(&[3, 0x0c, 0]).unwrap();
        expect_event(&mut adapter, &[0x0e, 4, 1, 3, 0x0c, 0]);
        assert_eq!(adapter.bt_dinf()[0], 2);

        adapter.submit_command(&scan).unwrap();
        expect_next_event(&mut adapter, &scan_reply);
        assert!(adapter.set_remote_enabled(1, false));
        expect_event(
            &mut adapter,
            &[4, 10, 1, 0, 0x1f, 0x19, 0, 3, 4, 0x25, 0, 1],
        );
        adapter.close_transport();
        assert_eq!(adapter.bt_dinf()[0], 1);
        assert_eq!(adapter.read_event(&mut [0; 16]), Ok(None));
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
