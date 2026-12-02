// SPDX-License-Identifier: GPL-3.0-or-later
//! Identities for explicitly enabled virtual Wii Remotes.
//!
//! An enabled slot provides the same identity to SYSCONF and HCI. Connection,
//! authentication, and input transport belong to the runtime that uses it.

pub(crate) const REMOTE_SLOTS: usize = 4;
pub(crate) const BT_DINF_LEN: usize = 0x461;

const REGISTERED_RECORDS: usize = 10;
const ADDRESS_LEN: usize = 6;
const NAME_LEN: usize = 64;
const RECORD_LEN: usize = ADDRESS_LEN + NAME_LEN;
const ACTIVE_START: usize = 1 + REGISTERED_RECORDS * RECORD_LEN;
const REMOTE_NAME: &[u8] = b"Nintendo RVL-CNT-01";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RemoteIdentity {
    /// Address in HCI wire order.
    pub(crate) address: [u8; ADDRESS_LEN],
    pub(crate) class_of_device: [u8; 3],
    pub(crate) name: &'static [u8],
}

impl RemoteIdentity {
    fn for_slot(slot: usize) -> Self {
        Self {
            address: [0x01, 0x00, 0x1f, 0x19, 0x00, slot as u8],
            class_of_device: [0x04, 0x25, 0x00],
            name: REMOTE_NAME,
        }
    }

    fn write_sysconf_record(self, record: &mut [u8]) {
        let mut stored_address = self.address;
        stored_address.reverse();
        record[..ADDRESS_LEN].copy_from_slice(&stored_address);
        record[ADDRESS_LEN..ADDRESS_LEN + self.name.len()].copy_from_slice(self.name);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InvalidRemoteSlot(pub(crate) usize);

#[derive(Default)]
pub(crate) struct WiiRemoteIdentities {
    enabled: [bool; REMOTE_SLOTS],
}

impl WiiRemoteIdentities {
    /// Configure a zero-based virtual remote slot.
    pub(crate) fn set_enabled(
        &mut self,
        slot: usize,
        enabled: bool,
    ) -> Result<(), InvalidRemoteSlot> {
        *self.enabled.get_mut(slot).ok_or(InvalidRemoteSlot(slot))? = enabled;
        Ok(())
    }

    pub(crate) fn identity(&self, slot: usize) -> Option<RemoteIdentity> {
        self.enabled
            .get(slot)
            .copied()
            .unwrap_or(false)
            .then(|| RemoteIdentity::for_slot(slot))
    }

    /// Project enabled remotes into the BT.DINF SYSCONF value.
    ///
    /// Registered records are dense in slot order. Active records keep their
    /// slot index, and reserved records and the Balance Board slot stay zeroed.
    pub(crate) fn bt_dinf(&self) -> [u8; BT_DINF_LEN] {
        let mut image = [0; BT_DINF_LEN];
        let mut count = 0;
        for slot in 0..REMOTE_SLOTS {
            let Some(identity) = self.identity(slot) else {
                continue;
            };
            let registered = 1 + count * RECORD_LEN;
            identity.write_sysconf_record(&mut image[registered..registered + RECORD_LEN]);
            let active = ACTIVE_START + slot * RECORD_LEN;
            identity.write_sysconf_record(&mut image[active..active + RECORD_LEN]);
            count += 1;
        }
        image[0] = count as u8;
        image
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_and_sysconf_are_empty_until_host_opt_in() {
        let remotes = WiiRemoteIdentities::default();
        assert!((0..REMOTE_SLOTS).all(|slot| remotes.identity(slot).is_none()));
        assert_eq!(remotes.bt_dinf(), [0; BT_DINF_LEN]);
    }

    #[test]
    fn sparse_enabled_slots_share_the_same_addresses_in_hci_and_bt_dinf() {
        let mut remotes = WiiRemoteIdentities::default();
        remotes.set_enabled(3, true).unwrap();
        remotes.set_enabled(1, true).unwrap();
        assert_eq!(remotes.identity(0), None);
        assert_eq!(
            remotes.identity(1),
            Some(RemoteIdentity {
                address: [1, 0, 0x1f, 0x19, 0, 1],
                class_of_device: [4, 0x25, 0],
                name: b"Nintendo RVL-CNT-01",
            }),
        );
        assert_eq!(
            remotes.identity(3).unwrap().address,
            [1, 0, 0x1f, 0x19, 0, 3]
        );

        let mut expected = [0; 0x461];
        expected[0] = 2;
        for (start, slot) in [(1, 1), (71, 3), (771, 1), (911, 3)] {
            expected[start..start + 6].copy_from_slice(&[slot, 0, 0x19, 0x1f, 0, 1]);
            expected[start + 6..start + 6 + 19].copy_from_slice(b"Nintendo RVL-CNT-01");
        }
        assert_eq!(remotes.bt_dinf(), expected);
    }

    #[test]
    fn disabling_a_slot_clears_both_projections_and_invalid_slot_leaves_state_intact() {
        let mut remotes = WiiRemoteIdentities::default();
        remotes.set_enabled(0, true).unwrap();
        let initial = remotes.bt_dinf();
        assert_eq!(remotes.set_enabled(4, true), Err(InvalidRemoteSlot(4)));
        assert_eq!(remotes.identity(4), None);
        assert_eq!(remotes.bt_dinf(), initial);
        remotes.set_enabled(0, false).unwrap();
        assert_eq!(remotes.identity(0), None);
        assert_eq!(remotes.bt_dinf(), [0; BT_DINF_LEN]);
    }
}
