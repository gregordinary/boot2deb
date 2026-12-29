//! MBR (DOS) partition table for an `rpi-firmware` image, written and read in pure Rust.
//!
//! A Raspberry Pi's boot ROM reads the first sector of the card as an MBR. It loads the
//! GPU firmware from the table's first partition, a FAT volume. That is the whole of
//! what the table has to say to the board, so the writer lays exactly that down. It
//! writes four 16-byte primary entries and the `55 AA` signature at the end of sector
//! 0, and nothing anywhere else. No extended partition, no boot code, no backup copy.
//!
//! The entries come from the geometry's disk-order list
//! ([`BootRegion::entries`](super::geometry::BootRegion::entries)): the boot volume,
//! the seed, the rootfs. The kernel identifies each partition by the table's 32-bit disk
//! signature and the entry's number, `PARTUUID=<signature>-<nn>`. The signature comes
//! from the image's derived identity ([`ImageIdentity::mbr_signature`]). The table is
//! therefore a function of the lock, and the rootfs knows its own PARTUUID before the
//! table exists.
//!
//! The reader checks a table against what the writer can produce, and turns every failure
//! into a sentence, as the GPT reader does. The signature has to be present and every
//! status byte `00` or `80`. An extended or protective entry is refused. A used entry
//! has to start past sector 0, be non-empty, and overlap no other. It reads one sector.

use crate::error::EngineError;
use crate::image::geometry::{Geometry, PartRole, SECTOR};
use crate::image::table::{PartType, PartUuid, TableEntry, MBR_ACTIVE};
use crate::image::{ImageFile, ImageIdentity};
use boot2deb_core::model::BootVolume;
use std::io::{Read, Seek, SeekFrom, Write};

/// The entry type of the boot volume: FAT32 addressed by LBA, which the boot ROM reads.
pub(crate) const BOOT_VOLUME_TYPE: u8 = 0x0c;

/// The entry type of the seed: FAT12, the type its 1 MiB volume formats as. Desktop
/// systems mount it from the type, and the device finds it by its volume label.
pub(crate) const SEED_TYPE: u8 = 0x01;

/// The entry type of the rootfs: a Linux filesystem.
pub(crate) const LINUX_TYPE: u8 = 0x83;

/// Where the disk signature sits in sector 0: four bytes, little-endian.
const SIGNATURE_OFFSET: usize = 440;

/// Where the four primary entries start in sector 0.
const ENTRIES_OFFSET: usize = 446;

/// The bytes of one primary entry.
const ENTRY_BYTES: usize = 16;

/// The number of primary entries.
const ENTRY_COUNT: usize = 4;

/// The boot-sector signature that ends sector 0.
const BOOT_SIGNATURE: [u8; 2] = [0x55, 0xaa];

/// The entry type a GPT's protective MBR uses.
const PROTECTIVE_TYPE: u8 = 0xee;

/// The entry types of an extended partition, which the writer never lays down.
const EXTENDED_TYPES: [u8; 3] = [0x05, 0x0f, 0x85];

/// Heads per cylinder and sectors per track of the CHS fields: the translation every
/// partitioning tool uses for media of this size.
const HEADS: u64 = 255;

/// Sectors per track of the CHS fields.
const SECTORS_PER_TRACK: u64 = 63;

/// One primary entry to write.
struct Entry {
    /// The entry's type byte.
    part_type: u8,
    /// First LBA.
    first_lba: u32,
    /// Length in sectors.
    length_lba: u32,
}

/// Write the MBR into sector 0 of the full-size `image` file.
///
/// # Errors
///
/// [`EngineError::ImageGeometry`] when the geometry has a partition an MBR cannot hold
/// (a kernel slot, an EFI system partition, more than four entries, or an extent past
/// 32 bits), and I/O errors naming `image`.
pub(crate) fn write_table(
    image: ImageFile<'_>,
    geom: &Geometry,
    identity: &ImageIdentity,
) -> Result<(), EngineError> {
    let sector = sector(geom, identity.mbr_signature())?;
    let mut file = image.file;
    file.seek(SeekFrom::Start(0))
        .and_then(|_| file.write_all(&sector))
        .map_err(|s| EngineError::io(image.name, s))
}

/// Sector 0 of an image with `geom`'s partitions and disk signature `signature`.
fn sector(geom: &Geometry, signature: u32) -> Result<[u8; SECTOR as usize], EngineError> {
    let fail = |detail: String| EngineError::ImageGeometry { detail };
    let region = &geom.region;
    let mut entries = Vec::with_capacity(ENTRY_COUNT);
    for (role, offset) in region.entries() {
        let (part_type, bytes) = match role {
            PartRole::BootVolume => {
                let volume = region.volume.expect("the entry list has a volume");
                if volume.kind != BootVolume::Firmware {
                    return Err(fail(
                        "an EFI system partition needs a GPT, and this image's boot method \
                         writes an MBR"
                            .into(),
                    ));
                }
                (BOOT_VOLUME_TYPE, volume.bytes)
            }
            PartRole::Seed => (SEED_TYPE, boot2deb_core::press::SEED_PARTITION_BYTES),
            PartRole::Rootfs => (LINUX_TYPE, geom.rootfs_bytes),
            PartRole::KernelSlot(_) => {
                return Err(fail(
                    "a ChromeOS kernel slot needs a GPT, and this image's boot method writes \
                     an MBR"
                        .into(),
                ))
            }
        };
        let lba = |value: u64, what: &str| {
            u32::try_from(value / SECTOR).map_err(|_| {
                fail(format!(
                    "the {what} of an MBR entry ({value} bytes) exceeds 32 bits"
                ))
            })
        };
        entries.push(Entry {
            part_type,
            first_lba: lba(offset, "start")?,
            length_lba: lba(bytes, "length")?,
        });
    }
    if entries.len() > ENTRY_COUNT {
        return Err(fail(format!(
            "an MBR holds {ENTRY_COUNT} primary entries, and the image has {} partitions",
            entries.len()
        )));
    }

    let mut sector = [0u8; SECTOR as usize];
    sector[SIGNATURE_OFFSET..SIGNATURE_OFFSET + 4].copy_from_slice(&signature.to_le_bytes());
    for (i, entry) in entries.iter().enumerate() {
        let at = ENTRIES_OFFSET + i * ENTRY_BYTES;
        let raw = &mut sector[at..at + ENTRY_BYTES];
        // Status 0: the boot ROM reads the first entry whatever its status, and no
        // board this writes for selects by it.
        raw[0] = 0;
        raw[1..4].copy_from_slice(&chs(u64::from(entry.first_lba)));
        raw[4] = entry.part_type;
        let last = u64::from(entry.first_lba) + u64::from(entry.length_lba) - 1;
        raw[5..8].copy_from_slice(&chs(last));
        raw[8..12].copy_from_slice(&entry.first_lba.to_le_bytes());
        raw[12..16].copy_from_slice(&entry.length_lba.to_le_bytes());
    }
    sector[510..512].copy_from_slice(&BOOT_SIGNATURE);
    Ok(sector)
}

/// Sector 0 of a GPT disk whose last sector is `last_lba`: one entry of the protective type
/// over everything behind the sector itself. A tool that reads only an MBR then sees a disk
/// in use. The length saturates on a disk past 32 bits of sectors.
pub(crate) fn protective_sector(last_lba: u64) -> [u8; SECTOR as usize] {
    let mut sector = [0u8; SECTOR as usize];
    let entry = &mut sector[ENTRIES_OFFSET..ENTRIES_OFFSET + ENTRY_BYTES];
    // The CHS fields span the whole of the addressing, as the specification asks: from
    // sector 2 of the first track to the maximum.
    entry[1..4].copy_from_slice(&[0x00, 0x02, 0x00]);
    entry[4] = PROTECTIVE_TYPE;
    entry[5..8].copy_from_slice(&[0xff, 0xff, 0xff]);
    entry[8..12].copy_from_slice(&1u32.to_le_bytes());
    let length = u32::try_from(last_lba).unwrap_or(u32::MAX);
    entry[12..16].copy_from_slice(&length.to_le_bytes());
    sector[510..512].copy_from_slice(&BOOT_SIGNATURE);
    sector
}

/// `lba` as the three CHS bytes of an entry, under [`HEADS`] and [`SECTORS_PER_TRACK`].
/// An address past cylinder 1023 is written as the maximum, as partitioning tools do;
/// every reader of these media uses the LBA fields.
fn chs(lba: u64) -> [u8; 3] {
    let cylinder = lba / (HEADS * SECTORS_PER_TRACK);
    if cylinder > 1023 {
        return [0xfe, 0xff, 0xff];
    }
    let head = (lba / SECTORS_PER_TRACK) % HEADS;
    let sector = lba % SECTORS_PER_TRACK + 1;
    [
        head as u8,
        (sector as u8) | (((cylinder >> 8) as u8) << 6),
        cylinder as u8,
    ]
}

/// A table read off a medium: its disk signature and its used entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Table {
    /// The disk signature, which every PARTUUID on the disk begins with.
    pub(crate) signature: u32,
    /// The used entries, in entry order. An entry's `name` is empty, since an MBR has
    /// no labels, and its `flags` contain the status byte.
    pub(crate) entries: Vec<TableEntry>,
}

/// Whether sector 0 of a device is an MBR this module reads: it ends with the boot
/// signature and its first entry is not a GPT's protective one.
pub(crate) fn is_mbr(sector: &[u8]) -> bool {
    sector.len() >= SECTOR as usize
        && sector[510..512] == BOOT_SIGNATURE
        && sector[ENTRIES_OFFSET + 4] != PROTECTIVE_TYPE
}

/// Read and validate the MBR in sector 0 of `dev`.
///
/// # Errors
///
/// A sentence naming what does not hold.
pub(crate) fn read<R: Read + Seek>(dev: &mut R) -> Result<Table, String> {
    let mut sector = [0u8; SECTOR as usize];
    dev.seek(SeekFrom::Start(0))
        .and_then(|_| dev.read_exact(&mut sector))
        .map_err(|e| format!("the MBR cannot be read: {e}"))?;
    if sector[510..512] != BOOT_SIGNATURE {
        return Err("sector 0 does not end with the 55 AA boot signature".into());
    }
    let signature = u32::from_le_bytes(
        sector[SIGNATURE_OFFSET..SIGNATURE_OFFSET + 4]
            .try_into()
            .expect("four bytes"),
    );
    let mut entries = Vec::new();
    for i in 0..ENTRY_COUNT {
        let at = ENTRIES_OFFSET + i * ENTRY_BYTES;
        let raw = &sector[at..at + ENTRY_BYTES];
        let index = i as u32 + 1;
        let part_type = raw[4];
        if part_type == 0 {
            continue;
        }
        if part_type == PROTECTIVE_TYPE {
            return Err(format!(
                "entry {index} is a GPT's protective entry, so the medium holds a GPT"
            ));
        }
        if EXTENDED_TYPES.contains(&part_type) {
            return Err(format!(
                "entry {index} is an extended partition, which no image writes"
            ));
        }
        if raw[0] != 0 && raw[0] != MBR_ACTIVE {
            return Err(format!(
                "entry {index} has the status byte {:#04x}, neither 00 nor 80",
                raw[0]
            ));
        }
        let first = u64::from(u32::from_le_bytes(raw[8..12].try_into().expect("four")));
        let length = u64::from(u32::from_le_bytes(raw[12..16].try_into().expect("four")));
        if first == 0 {
            return Err(format!(
                "entry {index} starts on sector 0, over the MBR itself"
            ));
        }
        if length == 0 {
            return Err(format!("entry {index} has a type but no sectors"));
        }
        entries.push(TableEntry {
            index,
            name: String::new(),
            first_lba: first,
            last_lba: first + length - 1,
            part_type: PartType::Mbr(part_type),
            partuuid: PartUuid::Mbr {
                signature,
                entry: index,
            },
            flags: u64::from(raw[0]),
        });
    }
    let mut extents: Vec<&TableEntry> = entries.iter().collect();
    extents.sort_by_key(|e| e.first_lba);
    for pair in extents.windows(2) {
        if pair[0].last_lba >= pair[1].first_lba {
            return Err(format!(
                "entries {} and {} overlap",
                pair[0].index, pair[1].index
            ));
        }
    }
    Ok(Table { signature, entries })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::geometry::Geometry;
    use boot2deb_core::model::{GpuFirmware, ResolvedBoot, ResolvedRpiBoot};
    use std::io::Cursor;

    const MIB: u64 = 1 << 20;

    fn rpi_geometry(total: u64) -> Geometry {
        let boot = ResolvedBoot::RpiFirmware(ResolvedRpiBoot {
            partition_offset: "4MiB".parse().unwrap(),
            boot_size: "256MiB".parse().unwrap(),
            config_txt: Vec::new(),
            gpu_firmware: GpuFirmware {
                files: vec!["start.elf".into()],
                upstream: boot2deb_core::BlobUpstream {
                    git: "https://example.invalid/firmware.git".into(),
                    git_ref: "1".into(),
                    dir: "boot".into(),
                },
            },
        });
        Geometry::resolve(&boot, Some((BootVolume::Firmware, 256 * MIB)), total).unwrap()
    }

    /// The sector the writer lays down reads back as the partitions the geometry placed,
    /// in disk order and with the signature-based PARTUUIDs the kernel derives.
    #[test]
    fn the_written_table_reads_back_as_the_geometry() {
        let geom = rpi_geometry(2 << 30);
        let sector = sector(&geom, 0x1234_abcd).unwrap();
        assert!(is_mbr(&sector));
        assert_eq!(&sector[440..444], &[0xcd, 0xab, 0x34, 0x12]);
        let table = read(&mut Cursor::new(sector.to_vec())).unwrap();
        assert_eq!(table.signature, 0x1234_abcd);
        let summary: Vec<_> = table
            .entries
            .iter()
            .map(|e| {
                (
                    e.index,
                    e.part_type.to_string(),
                    e.first_lba,
                    e.last_lba,
                    e.partuuid.to_string(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                (
                    1,
                    "0x0c".to_string(),
                    8192,
                    8192 + 524_288 - 1,
                    "1234abcd-01".to_string()
                ),
                (
                    2,
                    "0x01".to_string(),
                    532_480,
                    532_480 + 2048 - 1,
                    "1234abcd-02".to_string()
                ),
                (
                    3,
                    "0x83".to_string(),
                    534_528,
                    (2 << 30) / SECTOR - 1,
                    "1234abcd-03".to_string()
                ),
            ]
        );
    }

    /// The CHS fields follow the 255/63 translation and saturate past cylinder 1023.
    #[test]
    fn chs_addresses_use_the_conventional_translation() {
        assert_eq!(chs(0), [0, 1, 0]);
        assert_eq!(chs(8192), [130, 3, 0]);
        assert_eq!(chs(1023 * 255 * 63 + 254 * 63 + 62), [254, 0xff, 0xff]);
        assert_eq!(chs(1024 * 255 * 63), [0xfe, 0xff, 0xff]);
    }

    /// What the reader refuses: no signature, a GPT's protective entry, an extended
    /// partition, a bad status byte, an empty or overlapping entry.
    #[test]
    fn the_reader_refuses_what_no_image_writes() {
        let good = sector(&rpi_geometry(2 << 30), 1).unwrap();
        let refused = |edit: &dyn Fn(&mut [u8; 512]), why: &str| {
            let mut s = good;
            edit(&mut s);
            let err = read(&mut Cursor::new(s.to_vec())).unwrap_err();
            assert!(err.contains(why), "{err}");
        };
        refused(&|s| s[511] = 0, "55 AA");
        refused(&|s| s[446 + 4] = PROTECTIVE_TYPE, "protective");
        refused(&|s| s[446 + 16 + 4] = 0x05, "extended");
        refused(&|s| s[446] = 0x7f, "status byte");
        refused(
            &|s| s[446 + 12..446 + 16].copy_from_slice(&[0; 4]),
            "no sectors",
        );
        refused(
            &|s| s[446 + 8..446 + 12].copy_from_slice(&[0; 4]),
            "sector 0",
        );
        refused(
            &|s| s[446 + 16 + 8..446 + 16 + 12].copy_from_slice(&8192u32.to_le_bytes()),
            "overlap",
        );
        assert!(!is_mbr(&[0u8; 512]));
    }
}
