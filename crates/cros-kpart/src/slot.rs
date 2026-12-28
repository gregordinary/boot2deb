//! Kernel slots: the GPT attributes that decide which kernel the firmware boots.
//!
//! Pure bit packing, and the one place the layout is written down.

use crate::error::AttributeError;

/// The GPT partition type GUID of a ChromeOS kernel slot,
/// `FE3A2A5D-4F32-41A7-B725-ACCC3285A309`.
///
/// The number's hex digits are the GUID as it is written, so `Uuid::from_u128` of the
/// `uuid` crate reads it. In a partition table the first three fields are little-endian.
pub const KERNEL_TYPE_GUID: u128 = 0xFE3A2A5D_4F32_41A7_B725_ACCC3285A309;

/// Bit position of the `successful` flag.
const SUCCESSFUL_BIT: u32 = 56;
/// Least-significant bit of the 4-bit `tries` field.
const TRIES_SHIFT: u32 = 52;
/// Least-significant bit of the 4-bit `priority` field.
const PRIORITY_SHIFT: u32 = 48;
/// `priority` and `tries` are 4 bits each.
const NIBBLE_MAX: u8 = 0xF;
/// The bits of the attribute word that the three fields occupy.
const FIELDS: u64 = 0x01FF << PRIORITY_SHIFT;

/// The boot attributes of one kernel slot.
///
/// They are three fields in the top 16 bits of the GPT entry's 64-bit attribute word:
///
/// | Field | Bits | Meaning |
/// |---|---|---|
/// | `priority` | 51:48 | Boot order. 15 is highest, and 0 means never boot |
/// | `tries` | 55:52 | Boot attempts left |
/// | `successful` | 56 | Known to work, so attempts are not counted |
///
/// # Upgrades and fallback
///
/// Together the fields let a disk with two slots replace its kernel safely. An upgrade
/// writes the slot that is not running, gives it the highest priority with `tries = 1` and
/// `successful` clear, and restarts. The running system sets `successful` when the new
/// kernel comes up. If it never does, the firmware goes back to the other slot by itself.
///
/// The firmware updates the entry before it starts the kernel, so a kernel that hangs has
/// already used its attempt. When it uses the last one it clears `priority` as well as
/// `tries`. After a failed upgrade the slot therefore has [`EMPTY`](Self::EMPTY)
/// attributes, the same as one that was never written. Only its contents tell the two
/// apart. The same is true during the first boot of an upgrade, until `successful` is set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct SlotAttributes {
    priority: u8,
    tries: u8,
    successful: bool,
}

impl SlotAttributes {
    /// A slot the firmware never boots: every field zero.
    ///
    /// This is right for a slot with no kernel in it. Tools find slots by type GUID, so an
    /// upgrade can still write to one.
    pub const EMPTY: Self = Self {
        priority: 0,
        tries: 0,
        successful: false,
    };

    /// Attributes with these values.
    ///
    /// # Errors
    ///
    /// [`AttributeError`] when `priority` or `tries` is above 15.
    pub const fn new(priority: u8, tries: u8, successful: bool) -> Result<Self, AttributeError> {
        if priority > NIBBLE_MAX {
            return Err(AttributeError::Priority(priority));
        }
        if tries > NIBBLE_MAX {
            return Err(AttributeError::Tries(tries));
        }
        Ok(Self {
            priority,
            tries,
            successful,
        })
    }

    /// Read the attributes from a GPT entry's attribute word. Every other bit is ignored.
    #[must_use]
    pub const fn from_word(word: u64) -> Self {
        Self {
            priority: (word >> PRIORITY_SHIFT) as u8 & NIBBLE_MAX,
            tries: (word >> TRIES_SHIFT) as u8 & NIBBLE_MAX,
            successful: word >> SUCCESSFUL_BIT & 1 == 1,
        }
    }

    /// The attributes as a new entry's attribute word, with every other bit zero.
    #[must_use]
    pub const fn to_word(self) -> u64 {
        self.apply_to(0)
    }

    /// `word` with these attributes in it, and every other bit as it was. Use this to
    /// change an entry that exists.
    #[must_use]
    pub const fn apply_to(self, word: u64) -> u64 {
        word & !FIELDS
            | (self.priority as u64) << PRIORITY_SHIFT
            | (self.tries as u64) << TRIES_SHIFT
            | (self.successful as u64) << SUCCESSFUL_BIT
    }

    /// The boot priority. 15 is highest, and 0 means never boot.
    #[must_use]
    pub const fn priority(self) -> u8 {
        self.priority
    }

    /// The boot attempts left. The firmware ignores it when the slot is
    /// [`successful`](Self::successful).
    #[must_use]
    pub const fn tries(self) -> u8 {
        self.tries
    }

    /// Whether the slot is known to work.
    #[must_use]
    pub const fn successful(self) -> bool {
        self.successful
    }

    /// Whether the firmware will try this slot: it has a priority, and it is successful or
    /// has attempts left.
    ///
    /// This reads the attributes alone. The firmware also checks the kernel's signatures,
    /// and passes over a slot that fails.
    #[must_use]
    pub const fn is_bootable(self) -> bool {
        self.priority > 0 && (self.successful || self.tries > 0)
    }
}

/// The order the firmware tries a disk's kernel slots in, as indexes into `slots`.
///
/// `slots` is in partition-table order. The highest priority comes first, and the earlier
/// entry wins a tie. Slots that are not [bootable](SlotAttributes::is_bootable) are left
/// out, so an empty result is a disk the firmware cannot boot.
#[must_use]
pub fn boot_order(slots: &[SlotAttributes]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..slots.len())
        .filter(|&i| slots[i].is_bootable())
        .collect();
    // The sort is stable, which is what keeps equal priorities in table order.
    order.sort_by_key(|&i| std::cmp::Reverse(slots[i].priority));
    order
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(priority: u8, tries: u8, successful: bool) -> SlotAttributes {
        SlotAttributes::new(priority, tries, successful).unwrap()
    }

    #[test]
    fn the_attributes_of_a_working_board_pack_to_the_value_on_its_disk() {
        // priority=10, tries=5, successful=1, read back from a board that boots. If this
        // constant changes, an image stops booting, so it is asserted literally.
        assert_eq!(slot(10, 5, true).to_word(), 0x015A_0000_0000_0000);
    }

    #[test]
    fn each_field_occupies_its_own_bits() {
        assert_eq!(slot(15, 0, false).to_word(), 0x000F_0000_0000_0000);
        assert_eq!(slot(0, 15, false).to_word(), 0x00F0_0000_0000_0000);
        assert_eq!(slot(0, 0, true).to_word(), 0x0100_0000_0000_0000);
        assert_eq!(SlotAttributes::EMPTY.to_word(), 0);
        assert_eq!(SlotAttributes::default(), SlotAttributes::EMPTY);
    }

    #[test]
    fn every_value_reads_back_as_it_was_written() {
        for priority in 0..=15 {
            for tries in 0..=15 {
                for successful in [false, true] {
                    let attributes = slot(priority, tries, successful);
                    assert_eq!(SlotAttributes::from_word(attributes.to_word()), attributes);
                }
            }
        }
    }

    #[test]
    fn a_field_out_of_range_is_an_error_not_a_truncation() {
        // 16 does not fit 4 bits. Truncating it would write priority 0, "never boot".
        assert_eq!(
            SlotAttributes::new(16, 5, true),
            Err(AttributeError::Priority(16))
        );
        assert_eq!(
            SlotAttributes::new(10, 16, true),
            Err(AttributeError::Tries(16))
        );
        assert!(SlotAttributes::new(15, 15, true).is_ok());
    }

    #[test]
    fn changing_an_entry_keeps_every_bit_that_is_not_a_slot_attribute() {
        // All other bits set: the specification's own, and the ones above `successful`.
        let others = !FIELDS;
        let word = slot(3, 2, false).apply_to(others);
        assert_eq!(word & others, others);
        assert_eq!(SlotAttributes::from_word(word), slot(3, 2, false));
        assert_eq!(SlotAttributes::EMPTY.apply_to(u64::MAX), others);
    }

    #[test]
    fn a_slot_boots_with_a_priority_and_either_success_or_a_try() {
        assert!(slot(1, 0, true).is_bootable());
        assert!(slot(1, 1, false).is_bootable());
        assert!(!slot(1, 0, false).is_bootable());
        // Priority 0 means never, whatever the other fields say.
        assert!(!slot(0, 15, true).is_bootable());
    }

    #[test]
    fn the_firmware_order_is_priority_then_table_position() {
        let slots = [
            slot(5, 0, true),
            slot(0, 5, true),
            slot(9, 1, false),
            slot(5, 3, false),
            slot(15, 0, false),
        ];
        assert_eq!(boot_order(&slots), [2, 0, 3]);
        assert!(boot_order(&[SlotAttributes::EMPTY; 2]).is_empty());
        assert!(boot_order(&[]).is_empty());
    }

    #[test]
    fn the_type_guid_is_the_one_chromeos_documents() {
        assert_eq!(
            format!("{KERNEL_TYPE_GUID:032X}"),
            "FE3A2A5D4F3241A7B725ACCC3285A309"
        );
    }
}
