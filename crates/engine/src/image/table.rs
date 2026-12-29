//! The partition table as the rest of the engine sees it, whichever kind the boot method
//! writes ([`PartitionTable`]). The module contains the PARTUUIDs the tree uses, the
//! writer, and the strict reader the press and acceptance gates check an image with.
//!
//! A GPT identifies each partition by a GUID of its own. An MBR identifies each by the
//! disk's 32-bit signature and the entry's number. Both are what the kernel matches
//! `root=PARTUUID=` against. Both come from the image's derived identity
//! ([`ImageIdentity`]) and its geometry. The rootfs can therefore refer to its partitions
//! before the table that contains them is written.

use crate::error::EngineError;
use crate::image::geometry::{BootRegion, Geometry, PartRole, SECTOR};
use crate::image::{gpt, gptread, mbr, ImageFile, ImageIdentity};
use boot2deb_core::model::PartitionTable;
use boot2deb_core::press::SEED_PARTLABEL;
use std::io::{Read, Seek, SeekFrom};
use uuid::Uuid;

/// The GPT type GUID of a Linux filesystem partition, which the image node gives the
/// rootfs.
pub const LINUX_FS_TYPE: Uuid = Uuid::from_u128(0x0fc63daf_8483_4772_8e79_3d69d8477de4);

/// The GPT type GUID of an EFI system partition, which firmware selects the partition by.
pub const EFI_SYSTEM_TYPE: Uuid = Uuid::from_u128(0xc12a7328_f81f_11d2_ba4b_00a0c93ec93b);

/// The GPT type GUID of a basic data partition, which the image node gives the seed:
/// desktop systems mount a FAT volume under it.
pub const BASIC_DATA_TYPE: Uuid = Uuid::from_u128(0xebd0a0a2_b9e5_4433_87c0_68b6b72699c7);

/// The GPT type GUID of a ChromeOS kernel partition, which depthcharge selects a kernel by.
pub const CHROMEOS_KERNEL_TYPE: Uuid = Uuid::from_u128(cros_kpart::KERNEL_TYPE_GUID);

/// GPT attribute bit 2, "legacy BIOS bootable" — the flag a scanning bootloader
/// reads to decide which partitions are boot candidates.
///
/// Required under `rockchip-rkbin`. U-Boot's `bootflow scan`, which is
/// `bootcmd` on every board this builds, considers **only** partitions having
/// this bit, and when no partition on the medium has it falls back to
/// scanning partition 1 alone. Partition 1 is the seed, so an unmarked table is
/// a board that gets to its prompt and finds no bootflow.
///
/// Set on the one partition holding what the scan must find. Under the `efi` loader
/// that is the EFI system partition, where u-boot's EFI boot method finds the loader
/// at the removable-media path. Otherwise it is the rootfs, which contains
/// `/boot/extlinux/extlinux.conf`. The rootfs keeps it through the first-boot grow
/// (`sfdisk -N` leaves fields the descriptor does not name alone), and depthcharge
/// firmware ignores it: there the selection is the type GUID plus the ChromeOS
/// attribute bits on the kernel slots.
pub(crate) const LEGACY_BIOS_BOOTABLE: u64 = 1 << 2;

/// An MBR entry's status byte when the entry is marked active, the MBR's "bootable".
pub(crate) const MBR_ACTIVE: u8 = 0x80;

/// A partition entry's type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartType {
    /// A GPT type GUID.
    Gpt(Uuid),
    /// An MBR type byte.
    Mbr(u8),
}

impl PartType {
    /// Whether the type is a Linux filesystem's, the type the image node gives the
    /// rootfs: the GPT's Linux filesystem GUID or MBR type `83`.
    #[must_use]
    pub fn is_linux_fs(&self) -> bool {
        *self == PartType::Gpt(LINUX_FS_TYPE) || *self == PartType::Mbr(mbr::LINUX_TYPE)
    }
}

impl std::fmt::Display for PartType {
    /// A GPT type GUID hyphenated, an MBR type as `0x` and two hex digits.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PartType::Gpt(guid) => write!(f, "{}", guid.hyphenated()),
            PartType::Mbr(byte) => write!(f, "{byte:#04x}"),
        }
    }
}

/// One used entry of a partition table, a GPT's or an MBR's: the fields the firmware and
/// the kernel act on.
///
/// The PARTUUID is one of them, because on depthcharge it is how the booted slot knows
/// itself. The flags contain the boot selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableEntry {
    /// Entry index (1-based).
    pub index: u32,
    /// Entry label. Empty under an MBR, which has none.
    pub name: String,
    /// First LBA.
    pub first_lba: u64,
    /// Last LBA (inclusive).
    pub last_lba: u64,
    /// The entry's type.
    pub part_type: PartType,
    /// The entry's PARTUUID.
    pub partuuid: PartUuid,
    /// A GPT entry's 64-bit attribute word, or an MBR entry's status byte.
    pub flags: u64,
}

impl TableEntry {
    /// The byte offset and length of the partition, which must lie inside a medium
    /// `medium_len` bytes long. The one place an entry's sectors become bytes: whatever
    /// reads or writes a partition gets an extent that is known to be there.
    ///
    /// # Errors
    ///
    /// A sentence naming the entry when its extent is empty, does not fit an offset, or runs
    /// past the medium's end.
    pub fn extent(&self, medium_len: u64) -> Result<(u64, u64), String> {
        let extent = (|| {
            let start = self.first_lba.checked_mul(SECTOR)?;
            let sectors = self.last_lba.checked_sub(self.first_lba)?.checked_add(1)?;
            let bytes = sectors.checked_mul(SECTOR)?;
            (start.checked_add(bytes)? <= medium_len).then_some((start, bytes))
        })();
        extent.ok_or_else(|| {
            format!(
                "partition {} (LBA {}..{}) runs past the image's end ({medium_len} bytes)",
                self.index, self.first_lba, self.last_lba
            )
        })
    }

    /// Whether this is the seed partition, by the rule the board and `boot2deb seed` use.
    /// In a GPT it is the [`SEED_PARTLABEL`] label. An MBR has no labels, so there it is
    /// the type.
    #[must_use]
    pub fn is_seed(&self) -> bool {
        match self.part_type {
            PartType::Gpt(_) => self.name == SEED_PARTLABEL,
            PartType::Mbr(byte) => byte == mbr::SEED_TYPE,
        }
    }

    /// Whether the entry is marked bootable: a GPT entry's legacy-BIOS-bootable
    /// attribute, or an MBR entry's active status.
    ///
    /// U-Boot's `bootflow scan` narrows to the partitions marked with it as soon as any
    /// partition on the medium is. It scans partition 1 alone when none is, and
    /// partition 1 is the seed. An unmarked boot partition is therefore a board that
    /// gets to its prompt and finds nothing to boot, which no filesystem-level check can
    /// see.
    #[must_use]
    pub fn is_bootable(&self) -> bool {
        match self.part_type {
            PartType::Gpt(_) => self.flags & LEGACY_BIOS_BOOTABLE != 0,
            PartType::Mbr(_) => self.flags == u64::from(MBR_ACTIVE),
        }
    }
}

/// A partition's PARTUUID: the identifier the kernel matches `root=PARTUUID=`
/// against, and `/etc/fstab` mounts by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PartUuid {
    /// A GPT entry's partition GUID.
    Gpt(Uuid),
    /// An MBR entry: the disk signature and the entry's number (1-based).
    Mbr {
        /// The table's disk signature.
        signature: u32,
        /// The entry's number.
        entry: u32,
    },
}

impl PartUuid {
    /// The serial of a FAT volume formatted into this partition.
    ///
    /// A GPT partition's is its GUID's leading four bytes. An MBR partition's is the disk
    /// signature with the entry number folded into its top byte. The FAT volumes on one
    /// disk therefore have serials of their own. Either way the volume needs no identity
    /// source of its own, and a fresh identity gives it a fresh serial. A rewrite that
    /// reads the table back (`boot2deb seed`) reproduces it.
    #[must_use]
    pub fn volume_id(&self) -> u32 {
        match *self {
            PartUuid::Gpt(guid) => u32::from_le_bytes(
                guid.as_bytes()[..4]
                    .try_into()
                    .expect("a UUID has 16 bytes"),
            ),
            PartUuid::Mbr { signature, entry } => signature ^ (entry << 24),
        }
    }
}

impl std::fmt::Display for PartUuid {
    /// The spelling the kernel and `blkid` use: a lowercase hyphenated GUID, or
    /// `<signature>-<nn>` in lowercase hex.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PartUuid::Gpt(guid) => write!(f, "{}", guid.hyphenated()),
            PartUuid::Mbr { signature, entry } => write!(f, "{signature:08x}-{entry:02x}"),
        }
    }
}

impl std::str::FromStr for PartUuid {
    type Err = String;

    /// Parse either spelling [`Display`](std::fmt::Display) writes, in either case: a
    /// hyphenated GUID, or eight hex digits, a hyphen and two more.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if let Ok(guid) = Uuid::try_parse(s) {
            return Ok(PartUuid::Gpt(guid));
        }
        let hex = |part: &str, digits| {
            (part.len() == digits && part.bytes().all(|b| b.is_ascii_hexdigit()))
                .then(|| u32::from_str_radix(part, 16).ok())
                .flatten()
        };
        s.split_once('-')
            .and_then(|(signature, entry)| Some((hex(signature, 8)?, hex(entry, 2)?)))
            .map(|(signature, entry)| PartUuid::Mbr { signature, entry })
            .ok_or_else(|| format!("{s:?} is neither a GUID nor an MBR PARTUUID"))
    }
}

/// The PARTUUIDs of one image's partitions, by what each is for.
///
/// The ChromeOS kernel slots are not here: they exist only under a GPT, where each is
/// its GUID in [`ImageIdentity::kpart_guids`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PartUuids {
    /// The seed partition's.
    pub seed: PartUuid,
    /// The boot volume's, where the image has one.
    pub boot_volume: Option<PartUuid>,
    /// The rootfs partition's.
    pub rootfs: PartUuid,
}

impl PartUuids {
    /// The PARTUUIDs `identity` gives a GPT image with no boot volume.
    #[cfg(test)]
    pub(crate) fn gpt(identity: &ImageIdentity) -> Self {
        Self {
            seed: PartUuid::Gpt(identity.seed_partuuid),
            boot_volume: None,
            rootfs: PartUuid::Gpt(identity.rootfs_partuuid),
        }
    }

    /// Each PARTUUID with what it identifies, for a message.
    #[must_use]
    pub fn named(&self) -> Vec<(PartUuid, &'static str)> {
        let mut named = vec![(self.rootfs, "root PARTUUID"), (self.seed, "seed PARTUUID")];
        if let Some(volume) = self.boot_volume {
            named.push((volume, "boot volume PARTUUID"));
        }
        named
    }
}

/// The PARTUUIDs `identity` gives the partitions `region` places.
pub(crate) fn part_uuids(region: &BootRegion, identity: &ImageIdentity) -> PartUuids {
    let id = |role: PartRole, guid: Uuid| match region.table {
        PartitionTable::Gpt => PartUuid::Gpt(guid),
        PartitionTable::Mbr => PartUuid::Mbr {
            signature: identity.mbr_signature(),
            entry: region
                .index_of(role)
                .expect("a PARTUUID is asked of a partition the region places"),
        },
    };
    PartUuids {
        seed: id(PartRole::Seed, identity.seed_partuuid),
        boot_volume: region
            .volume
            .map(|_| id(PartRole::BootVolume, identity.boot_volume_partuuid)),
        rootfs: id(PartRole::Rootfs, identity.rootfs_partuuid),
    }
}

/// Write `geom`'s partition table into the full-size `image` file.
/// `rootfs_label` is the rootfs entry's label where the table has labels.
///
/// # Errors
///
/// The writer's own: [`EngineError::Gpt`] or [`EngineError::ImageGeometry`], and I/O
/// errors naming `image`.
pub(crate) fn write(
    image: ImageFile<'_>,
    geom: &Geometry,
    rootfs_label: &str,
    identity: &ImageIdentity,
) -> Result<(), EngineError> {
    match geom.region.table {
        PartitionTable::Gpt => gpt::write_table(image, geom, rootfs_label, identity),
        PartitionTable::Mbr => mbr::write_table(image, geom, identity),
    }
}

/// A primary partition table read off a medium.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Table {
    /// A GPT's primary header and entries.
    Gpt(gptread::Table),
    /// An MBR's signature and entries.
    Mbr(mbr::Table),
}

impl Table {
    /// Which kind of table this is.
    pub(crate) fn kind(&self) -> PartitionTable {
        match self {
            Table::Gpt(_) => PartitionTable::Gpt,
            Table::Mbr(_) => PartitionTable::Mbr,
        }
    }

    /// The used entries, taken.
    pub(crate) fn into_entries(self) -> Vec<TableEntry> {
        match self {
            Table::Gpt(t) => t.entries,
            Table::Mbr(t) => t.entries,
        }
    }
}

/// Read and validate the primary table of a device `len` bytes long: a GPT where
/// sector 1 has one, otherwise an MBR.
///
/// A GPT's protective MBR is not read as an MBR of its own, so a damaged GPT reports
/// as one rather than as a one-partition disk.
///
/// # Errors
///
/// A sentence naming what does not hold.
pub(crate) fn read_primary<R: Read + Seek>(dev: &mut R, len: u64) -> Result<Table, String> {
    let mut sector0 = [0u8; SECTOR as usize];
    dev.seek(SeekFrom::Start(0))
        .and_then(|_| dev.read_exact(&mut sector0))
        .map_err(|e| format!("the medium's first sector cannot be read: {e}"))?;
    if mbr::is_mbr(&sector0) {
        return mbr::read(dev).map(Table::Mbr);
    }
    gptread::read_primary(dev, len).map(Table::Gpt)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The spellings match the kernel's: a GUID in lowercase, and an MBR's signature and
    /// entry number as `%08x-%02x`.
    #[test]
    fn a_partuuid_is_spelled_as_the_kernel_spells_it() {
        let guid = Uuid::from_u128(0xABCD_EF01_2345_6789_ABCD_EF01_2345_6789);
        assert_eq!(
            PartUuid::Gpt(guid).to_string(),
            "abcdef01-2345-6789-abcd-ef0123456789"
        );
        let mbr = PartUuid::Mbr {
            signature: 0x00c0_ffee,
            entry: 3,
        };
        assert_eq!(mbr.to_string(), "00c0ffee-03");
        assert_eq!("00C0FFEE-03".parse::<PartUuid>(), Ok(mbr));
        assert_eq!(
            "ABCDEF01-2345-6789-abcd-ef0123456789".parse::<PartUuid>(),
            Ok(PartUuid::Gpt(guid))
        );
        assert!("00c0ffee-3".parse::<PartUuid>().is_err());
        assert!("00c0ffe-03".parse::<PartUuid>().is_err());
        assert!("rootfs".parse::<PartUuid>().is_err());
    }

    /// The type GUIDs are the specification's, written the way it prints them.
    #[test]
    fn the_type_guids_are_the_specifications() {
        for (guid, spec) in [
            (LINUX_FS_TYPE, "0fc63daf-8483-4772-8e79-3d69d8477de4"),
            (EFI_SYSTEM_TYPE, "c12a7328-f81f-11d2-ba4b-00a0c93ec93b"),
            (BASIC_DATA_TYPE, "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7"),
            (CHROMEOS_KERNEL_TYPE, "fe3a2a5d-4f32-41a7-b725-accc3285a309"),
        ] {
            assert_eq!(PartType::Gpt(guid).to_string(), spec);
        }
    }

    /// An extent is inside the medium or it is an error, whatever the entry claims.
    #[test]
    fn an_extent_is_held_to_the_medium() {
        let entry = |first_lba, last_lba| TableEntry {
            index: 3,
            name: String::new(),
            first_lba,
            last_lba,
            part_type: PartType::Mbr(0x83),
            partuuid: PartUuid::Mbr {
                signature: 1,
                entry: 3,
            },
            flags: 0,
        };
        assert_eq!(entry(2, 7).extent(8 * 512), Ok((1024, 3072)));
        for (first, last) in [(2, 8), (7, 2), (u64::MAX, u64::MAX), (0, u64::MAX)] {
            let err = entry(first, last).extent(8 * 512).unwrap_err();
            assert!(err.contains("partition 3"), "{err}");
        }
    }

    /// A GPT partition's FAT serial is its GUID's leading bytes; the FAT volumes of one
    /// MBR disk have serials that differ by entry.
    #[test]
    fn a_volume_serial_follows_the_partuuid() {
        let guid = Uuid::from_bytes([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
        assert_eq!(PartUuid::Gpt(guid).volume_id(), 0x0403_0201);
        let at = |entry| PartUuid::Mbr {
            signature: 0x1234_5678,
            entry,
        };
        assert_eq!(at(1).volume_id(), 0x1334_5678);
        assert_ne!(at(1).volume_id(), at(2).volume_id());
    }
}
