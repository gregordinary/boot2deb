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
use crate::image::geometry::{BootRegion, Geometry, PartRole};
use crate::image::{gpt, gptread, mbr, ImageIdentity};
use crate::press::verify::TableEntry;
use boot2deb_core::model::PartitionTable;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use uuid::Uuid;

/// The MBR entry type of the seed partition, which is how a reader finds the seed on a
/// table without labels.
pub(crate) const MBR_SEED_TYPE: u8 = mbr::SEED_TYPE;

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

/// Write `geom`'s partition table into the existing, full-size `image` file.
/// `rootfs_label` is the rootfs entry's label where the table has labels.
///
/// # Errors
///
/// The writer's own: [`EngineError::Gpt`] or [`EngineError::ImageGeometry`], and I/O
/// errors naming `image`.
pub(crate) fn write(
    image: &Path,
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

    /// The whole-image size the table states, read without anything past it: a GPT's
    /// backup header sits on the image's last LBA, and an MBR image ends with its last
    /// partition.
    ///
    /// # Errors
    ///
    /// A sentence when a GPT places its backup past any disk.
    pub(crate) fn stated_bytes(&self) -> Result<u64, String> {
        match self {
            Table::Gpt(t) => t
                .header
                .other_lba
                .checked_add(1)
                .and_then(|sectors| sectors.checked_mul(gptread::SECTOR))
                .ok_or_else(|| {
                    format!(
                        "the primary GPT header places its backup at LBA {}, past any disk",
                        t.header.other_lba
                    )
                }),
            Table::Mbr(t) => Ok(t.stated_bytes()),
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
    let mut sector0 = [0u8; gptread::SECTOR as usize];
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
