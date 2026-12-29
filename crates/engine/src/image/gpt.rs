//! GPT partition table for the whole-disk image, written in pure Rust. It is a
//! protective MBR, the primary header and entry array, and their backup at the end of the
//! medium.
//!
//! Two shapes, one writer. A `rockchip-rkbin` image has a single Linux-filesystem
//! partition, and its bootloader lives in a raw gap *outside* the table. Under the
//! `efi` loader an **EFI system partition** precedes the rootfs. A `depthcharge`
//! image adds a **ChromeOS kernel partition** ahead of it instead, which is the
//! entire boot mechanism on that board. The firmware scans every medium's GPT
//! for that type GUID, and picks among the candidates by the entry's attribute
//! bits.
//!
//! Both are ordinary GPT entries. The type GUID and the raw 64-bit `flags` field are all
//! it takes, and no ChromeOS host tooling is needed.
//!
//! [`write_table`] turns a geometry into entries, and [`write_parts`] encodes a list of
//! them. The encoder refuses a partition outside the usable range or over its neighbour,
//! which is what checks the geometry's arithmetic. The strict reader that checks the
//! result is [`gptread`](super::gptread).

use crate::error::EngineError;
use crate::image::bootvol::ESP_PARTLABEL;
use crate::image::geometry::{
    BootGeometry, Geometry, PartRole, GPT_BACK_SECTORS, GPT_FRONT_SECTORS, SECTOR,
};
use crate::image::mbr;
use crate::image::table::{
    BASIC_DATA_TYPE, CHROMEOS_KERNEL_TYPE, EFI_SYSTEM_TYPE, LEGACY_BIOS_BOOTABLE, LINUX_FS_TYPE,
};
use crate::image::{ImageFile, ImageIdentity};
use boot2deb_core::model::BootVolume;
use boot2deb_core::model::MAX_KPART_SLOTS;
use boot2deb_core::press::{SEED_PARTITION_BYTES, SEED_PARTLABEL};
use std::io::{self, Seek, SeekFrom, Write};
use uuid::Uuid;

/// The header signature.
pub(crate) const SIGNATURE: &[u8; 8] = b"EFI PART";

/// The bytes of one entry: the only size the specification's readers must accept.
pub(crate) const ENTRY_SIZE: usize = 128;

/// How many entries a written array has, used or not: the least the specification allows.
const ENTRY_COUNT: usize = 128;

/// The bytes of a header, which its CRC covers.
const HEADER_SIZE: usize = 92;

/// The bytes of an entry array.
const ARRAY_BYTES: usize = ENTRY_COUNT * ENTRY_SIZE;

/// The UTF-16 units an entry's label has room for.
const NAME_UNITS: usize = 36;

/// GPT entry labels for the kernel slots, in on-disk order. ChromeOS calls its kernel
/// partitions `KERN-A`, `KERN-B`, ... and every tool and guide on these boards speaks
/// that language, so the table says so too.
///
/// The length of this array *is*
/// [`MAX_KPART_SLOTS`] — resolution rejects a
/// slot count above it, so indexing here cannot run off the end.
const KPART_NAMES: [&str; MAX_KPART_SLOTS as usize] = ["KERN-A", "KERN-B", "KERN-C", "KERN-D"];

/// One partition to write: everything the GPT entry needs.
pub(crate) struct PartitionSpec<'a> {
    /// Partition name (GPT entry label).
    pub(crate) name: &'a str,
    /// First LBA.
    pub(crate) first_lba: u64,
    /// Length in sectors.
    pub(crate) length_lba: u64,
    /// Type GUID.
    pub(crate) part_type: Uuid,
    /// The 64-bit attribute word: [`LEGACY_BIOS_BOOTABLE`] on the partition a
    /// scanning bootloader must open, the boot selection itself on a ChromeOS kernel
    /// partition, zero on the seed.
    pub(crate) flags: u64,
    /// The deterministic partition GUID (a rootfs partition's is its PARTUUID).
    pub(crate) guid: Uuid,
}

/// Write a protective MBR and the image's partitions into the full-size `image` file.
/// `rootfs_label` labels the rootfs GPT entry.
///
/// The rootfs partition spans `[rootfs_first_lba, rootfs_first_lba +
/// rootfs_length_lba)` — the exact range the ext4 filesystem is formatted into —
/// typed `LINUX_FS`, having the identity's rootfs PARTUUID. Under the `efi` loader an
/// EFI system partition precedes it, typed as one and having the
/// [`LEGACY_BIOS_BOOTABLE`] attribute that points a scanning bootloader at it; otherwise
/// the rootfs has that attribute. Under `depthcharge` a ChromeOS kernel partition
/// precedes the rootfs, having the attribute bits the firmware selects on; under
/// `rockchip-rkbin` the bootloader payloads live in the raw gap ahead of the table and
/// are not GPT entries at all.
///
/// Every GUID comes from `identity`, which the caller derived from the lock. The whole
/// table is therefore a function of the lock. On depthcharge the rootfs PARTUUID is also
/// known *before* the rootfs is built, which is what lets its `/etc/fstab` name the
/// partition the signed kernel will root on.
pub(crate) fn write_table(
    image: ImageFile<'_>,
    geom: &Geometry,
    rootfs_label: &str,
    identity: &ImageIdentity,
) -> Result<(), EngineError> {
    let region = &geom.region;
    let has_volume = region.volume.is_some();
    // Table order = disk order, whatever the boot method: the geometry's entry list is
    // in disk order, so an operator reading `lsblk` sees partitions in the order they sit
    // on the medium, and the first-boot resize grows "the partition `/` is on", not
    // "partition N".
    let mut parts = Vec::with_capacity(usize::from(MAX_KPART_SLOTS) + 3);
    for (role, offset) in region.entries() {
        let spec = match role {
            PartRole::Seed => PartitionSpec {
                name: SEED_PARTLABEL,
                first_lba: offset / SECTOR,
                length_lba: SEED_PARTITION_BYTES / SECTOR,
                // Basic data, not Linux-filesystem: the seed is the partition an operator
                // edits from any laptop, and this is the type GUID that desktop OSes
                // auto-mount a FAT volume under. The device side finds it by its label.
                part_type: BASIC_DATA_TYPE,
                flags: 0,
                guid: identity.seed_partuuid,
            },
            PartRole::KernelSlot(slot) => {
                let BootGeometry::Kpart { ref slots } = region.boot else {
                    unreachable!("the entry list has kernel slots only under depthcharge");
                };
                PartitionSpec {
                    // The conventional ChromeOS names. The firmware selects by type GUID
                    // and attributes, never by name, so this is for whoever reads the
                    // table — but it is the name every ChromeOS tool and guide uses for
                    // these, so it is worth getting right.
                    name: KPART_NAMES[slot],
                    first_lba: slots[slot].first_lba,
                    length_lba: slots[slot].length_lba,
                    part_type: CHROMEOS_KERNEL_TYPE,
                    flags: slots[slot].flags,
                    guid: identity.kpart_guids[slot],
                }
            }
            PartRole::BootVolume => {
                let volume = region.volume.expect("the entry list has a volume");
                // The firmware volume is read by a boot ROM that reads an MBR; the
                // boot method that has one writes an MBR, so a GPT never contains it.
                if volume.kind != BootVolume::Esp {
                    return Err(gpt_err(
                        "add boot volume",
                        "a Raspberry Pi firmware volume needs an MBR, not a GPT",
                    ));
                }
                PartitionSpec {
                    name: ESP_PARTLABEL,
                    first_lba: volume.first_lba(),
                    length_lba: volume.length_lba(),
                    part_type: EFI_SYSTEM_TYPE,
                    // The partition u-boot's EFI boot method opens — see the constant.
                    flags: LEGACY_BIOS_BOOTABLE,
                    guid: identity.boot_volume_partuuid,
                }
            }
            PartRole::Rootfs => PartitionSpec {
                name: rootfs_label,
                first_lba: geom.rootfs_first_lba,
                length_lba: geom.rootfs_length_lba,
                part_type: LINUX_FS_TYPE,
                // The partition a scanning bootloader must look inside, unless an ESP is
                // the one it opens — see the constant.
                flags: if has_volume { 0 } else { LEGACY_BIOS_BOOTABLE },
                guid: identity.rootfs_partuuid,
            },
        };
        parts.push(spec);
    }

    write_parts(
        &mut &*image.file,
        geom.total_size,
        identity.disk_guid,
        &parts,
    )
    .map_err(|e| e.at(image.name))
}

/// Why [`write_parts`] wrote no table.
#[derive(Debug)]
pub(crate) enum WriteError {
    /// The partitions do not make a legal table, and which one is at fault.
    Layout(String),
    /// The medium could not be written.
    Io(io::Error),
}

impl WriteError {
    /// The error as the engine reports it, for the image called `name`.
    fn at(self, name: &std::path::Path) -> EngineError {
        match self {
            WriteError::Layout(detail) => gpt_err("lay out the partitions", &detail),
            WriteError::Io(e) => EngineError::io(name, e),
        }
    }
}

/// Write a protective MBR and a GPT with `parts`, numbered from 1 in the order given, onto a
/// medium `len` bytes long: the primary table at its start and the backup at its end.
///
/// # Errors
///
/// [`WriteError::Layout`] when the medium is too short, when there are more partitions than
/// entries, when a label is too long, or when a partition is empty, lies outside the usable
/// range or overlaps an earlier one. Nothing is written in that case.
pub(crate) fn write_parts(
    dev: &mut (impl Write + Seek),
    len: u64,
    disk_guid: Uuid,
    parts: &[PartitionSpec<'_>],
) -> Result<(), WriteError> {
    let refuse = |detail: String| Err(WriteError::Layout(detail));
    let sectors = len / SECTOR;
    if sectors <= GPT_FRONT_SECTORS + GPT_BACK_SECTORS {
        return refuse(format!("a {len}-byte medium has no room for a GPT"));
    }
    let last_lba = sectors - 1;
    let (first_usable, last_usable) = (GPT_FRONT_SECTORS, last_lba - GPT_BACK_SECTORS);
    if parts.len() > ENTRY_COUNT {
        return refuse(format!(
            "{} partitions, and a table has {ENTRY_COUNT} entries",
            parts.len()
        ));
    }

    let mut array = vec![0u8; ARRAY_BYTES];
    for (i, (part, entry)) in parts
        .iter()
        .zip(array.as_chunks_mut::<ENTRY_SIZE>().0)
        .enumerate()
    {
        let extent = |p: &PartitionSpec<'_>| {
            let last = p.first_lba.checked_add(p.length_lba.checked_sub(1)?)?;
            Some((p.first_lba, last))
        };
        let (first, last) = match extent(part) {
            Some((first, last)) if first >= first_usable && last <= last_usable => (first, last),
            _ => {
                return refuse(format!(
                    "{} ({} sectors at LBA {}) lies outside the usable range \
                     {first_usable}..{last_usable}",
                    part.name, part.length_lba, part.first_lba
                ))
            }
        };
        let over = parts[..i]
            .iter()
            .find(|p| extent(p).is_some_and(|(f, l)| first <= l && f <= last));
        if let Some(over) = over {
            return refuse(format!("{} overlaps {}", part.name, over.name));
        }
        let name: Vec<u8> = part
            .name
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        if name.len() > NAME_UNITS * 2 {
            return refuse(format!(
                "the label {:?} is longer than {NAME_UNITS} UTF-16 units",
                part.name
            ));
        }
        entry[0..16].copy_from_slice(&part.part_type.to_bytes_le());
        entry[16..32].copy_from_slice(&part.guid.to_bytes_le());
        entry[32..40].copy_from_slice(&first.to_le_bytes());
        entry[40..48].copy_from_slice(&last.to_le_bytes());
        entry[48..56].copy_from_slice(&part.flags.to_le_bytes());
        entry[56..56 + name.len()].copy_from_slice(&name);
    }

    let array_crc = crc32fast::hash(&array);
    let header = |own_lba: u64, other_lba: u64, array_lba: u64| {
        let mut h = [0u8; SECTOR as usize];
        h[0..8].copy_from_slice(SIGNATURE);
        h[8..12].copy_from_slice(&0x0001_0000_u32.to_le_bytes()); // revision 1.0
        h[12..16].copy_from_slice(&(HEADER_SIZE as u32).to_le_bytes());
        h[24..32].copy_from_slice(&own_lba.to_le_bytes());
        h[32..40].copy_from_slice(&other_lba.to_le_bytes());
        h[40..48].copy_from_slice(&first_usable.to_le_bytes());
        h[48..56].copy_from_slice(&last_usable.to_le_bytes());
        h[56..72].copy_from_slice(&disk_guid.to_bytes_le());
        h[72..80].copy_from_slice(&array_lba.to_le_bytes());
        h[80..84].copy_from_slice(&(ENTRY_COUNT as u32).to_le_bytes());
        h[84..88].copy_from_slice(&(ENTRY_SIZE as u32).to_le_bytes());
        h[88..92].copy_from_slice(&array_crc.to_le_bytes());
        // Over the header with its own CRC field still zero.
        let crc = crc32fast::hash(&h[..HEADER_SIZE]);
        h[16..20].copy_from_slice(&crc.to_le_bytes());
        h
    };
    let front = [
        &mbr::protective_sector(last_lba)[..],
        &header(1, last_lba, 2),
        &array,
    ]
    .concat();
    let back = [&array[..], &header(last_lba, 1, last_usable + 1)].concat();
    let mut put = |lba: u64, bytes: &[u8]| {
        dev.seek(SeekFrom::Start(lba * SECTOR))?;
        dev.write_all(bytes)
    };
    put(0, &front)
        .and_then(|()| put(last_usable + 1, &back))
        .map_err(WriteError::Io)
}

/// An [`EngineError::Gpt`] from what was being done and what went wrong.
fn gpt_err(context: &str, detail: &str) -> EngineError {
    EngineError::Gpt {
        context: context.to_string(),
        detail: detail.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blobs::hash_reader;
    use crate::image::gptread;
    use crate::image::region::Region;
    use crate::image::table::{PartType, PartUuid, TableEntry};
    use boot2deb_core::model::{
        InitramfsCompress, Kpart, Offsets, ResolvedBoot, ResolvedDepthchargeBoot,
        ResolvedRkbinBoot, Rkbin,
    };

    /// An image of `geom`'s size with the table [`write_table`] gives it, and that table read
    /// back strictly with its backup checked.
    fn written(geom: &Geometry) -> (std::fs::File, gptread::Table) {
        let file = tempfile::tempfile().unwrap();
        file.set_len(geom.total_size).unwrap();
        let image = ImageFile {
            file: &file,
            name: std::path::Path::new("disk.img"),
        };
        write_table(image, geom, "rootfs", &identity()).unwrap();
        let table = gptread::read_primary(&mut &file, geom.total_size).unwrap();
        gptread::check_backup(&mut &file, geom.total_size, &table).unwrap();
        (file, table)
    }

    /// The length of `entry` in sectors.
    fn sectors(entry: &TableEntry) -> u64 {
        entry.last_lba - entry.first_lba + 1
    }

    fn rkbin_boot() -> ResolvedBoot {
        ResolvedBoot::RockchipRkbin(Box::new(ResolvedRkbinBoot {
            uboot_defconfig: "d".into(),
            uboot_source: "s".into(),
            uboot_ref: "v1".into(),
            uboot_series: None,
            uboot_patches_url: None,
            uboot_patches_ref: None,
            bl31: boot2deb_core::model::Bl31::Rkbin { file: "atf".into() },
            rkbin: Rkbin {
                tpl: Some("tpl".into()),
                bl32: None,
                upstream: boot2deb_core::BlobUpstream {
                    git: "https://example.invalid/rkbin.git".into(),
                    git_ref: "master".into(),
                    dir: "bin".into(),
                },
            },
            offsets: Offsets {
                idbloader: "32KiB".parse().unwrap(),
                uboot_itb: "8MiB".parse().unwrap(),
                partitions: "16MiB".parse().unwrap(),
            },
        }))
    }

    fn depthcharge_boot() -> ResolvedBoot {
        ResolvedBoot::Depthcharge(ResolvedDepthchargeBoot {
            board: "speedy".into(),
            kpart: Kpart {
                offset: "12MiB".parse().unwrap(),
                size: "16MiB".parse().unwrap(),
                slots: 2,
                priority: 10,
                tries: 5,
                successful: true,
                flags: 0x015A_0000_0000_0000,
            },
            cmdline: "console=tty1 rootwait ro".into(),
            rootfs_offset: "44MiB".parse().unwrap(),
            initramfs_compress: InitramfsCompress::Xz,
        })
    }

    const DISK_GUID: Uuid = Uuid::from_bytes([0xa1; 16]);
    const ROOTFS_GUID: Uuid = Uuid::from_bytes([0xb2; 16]);
    const SEED_GUID: Uuid = Uuid::from_bytes([0x5e; 16]);
    const ESP_GUID: Uuid = Uuid::from_bytes([0xe5; 16]);
    const KPART_GUIDS: [Uuid; MAX_KPART_SLOTS as usize] = [
        Uuid::from_bytes([0xc3; 16]),
        Uuid::from_bytes([0xc4; 16]),
        Uuid::from_bytes([0xc5; 16]),
        Uuid::from_bytes([0xc6; 16]),
    ];

    /// The fixed identifiers every table below is written with.
    fn identity() -> ImageIdentity {
        ImageIdentity {
            ext4_uuid: Uuid::from_bytes([0xe4; 16]),
            disk_guid: DISK_GUID,
            rootfs_partuuid: ROOTFS_GUID,
            seed_partuuid: SEED_GUID,
            boot_volume_partuuid: ESP_GUID,
            kpart_guids: KPART_GUIDS,
        }
    }

    /// The whole table is a function of the geometry and the identity. Its bytes are pinned,
    /// because they are part of every image: a change here changes the digest of an image
    /// nothing else changed.
    #[test]
    fn the_table_bytes_are_a_function_of_the_identity() {
        let geom = Geometry::resolve(&rkbin_boot(), None, 192 << 20).unwrap();
        let (file, table) = written(&geom);
        let table_bytes = [
            Region::new(&file, 0, GPT_FRONT_SECTORS * SECTOR),
            Region::new(
                &file,
                geom.total_size - GPT_BACK_SECTORS * SECTOR,
                GPT_BACK_SECTORS * SECTOR,
            ),
        ]
        .map(|region| hash_reader::<sha2::Sha256>(region).unwrap().1);
        assert_eq!(
            table_bytes,
            [
                "bf5a659524f5bd911734c0425286d0200438a00df66055e2d27852ae20338106",
                "9fb91e668dc4ae0890944938fcc59a1d8f74859be87f51541fadc2b7772cde97"
            ]
        );

        assert_eq!(table.header.disk_guid, DISK_GUID);
        let entries = &table.entries;
        assert_eq!(
            entries.len(),
            2,
            "seed + rootfs — a raw-gap bootloader is not a GPT entry"
        );
        // The seed sits in the MiB directly below the rootfs (16 MiB here), so
        // in disk order it is entry 1 and the rootfs entry 2.
        assert_eq!(entries[0].name, "b2d-seed");
        assert_eq!(entries[0].first_lba, 15 * 1024 * 1024 / 512);
        assert_eq!(entries[0].partuuid, PartUuid::Gpt(SEED_GUID));
        assert_eq!(entries[1].partuuid, PartUuid::Gpt(ROOTFS_GUID));
    }

    /// What the encoder refuses, and that it writes nothing when it does.
    #[test]
    fn an_illegal_partition_list_is_refused_before_anything_is_written() {
        const LEN: u64 = 1 << 20;
        let part = |name, first_lba, length_lba| PartitionSpec {
            name,
            first_lba,
            length_lba,
            part_type: LINUX_FS_TYPE,
            flags: 0,
            guid: ROOTFS_GUID,
        };
        let last_usable = LEN / SECTOR - GPT_BACK_SECTORS - 1;
        let legal = [part("a", 34, 10), part("b", 44, last_usable - 43)];
        let mut disk = std::io::Cursor::new(vec![0u8; LEN as usize]);
        write_parts(&mut disk, LEN, DISK_GUID, &legal).unwrap();

        let long = "x".repeat(NAME_UNITS + 1);
        for (parts, why) in [
            (vec![part("a", 33, 10)], "usable range"),
            (vec![part("a", 34, last_usable)], "usable range"),
            (vec![part("a", 34, 0)], "usable range"),
            (vec![part("a", u64::MAX, 2)], "usable range"),
            (vec![part("a", 34, 10), part("b", 43, 10)], "b overlaps a"),
            (vec![part("a", 50, 10), part("b", 40, 11)], "b overlaps a"),
            (vec![part(&long, 34, 10)], "longer than"),
        ] {
            let mut disk = std::io::Cursor::new(vec![0u8; LEN as usize]);
            let WriteError::Layout(detail) =
                write_parts(&mut disk, LEN, DISK_GUID, &parts).unwrap_err()
            else {
                panic!("not a layout error");
            };
            assert!(detail.contains(why), "{detail}");
            assert!(disk.into_inner().iter().all(|&b| b == 0));
        }
        assert!(write_parts(&mut disk, 67 * SECTOR, DISK_GUID, &[]).is_err());
    }

    /// The rootfs entry has the legacy-BIOS-bootable attribute and the seed does
    /// not — the difference between a board that boots and one that stops at its
    /// prompt.
    ///
    /// U-Boot's `bootflow scan` narrows to the partitions marked bootable as soon as
    /// any partition is, and scans partition 1 alone when none is. The seed is
    /// partition 1 on every image, so an unmarked rootfs is never opened and no
    /// bootflow is ever found. Asserted on both boot shapes because the seed precedes
    /// the rootfs under each of them.
    #[test]
    fn the_rootfs_is_the_bootable_partition_and_the_seed_is_not() {
        for (name, boot) in [("rkbin", rkbin_boot()), ("depthcharge", depthcharge_boot())] {
            let geom = Geometry::resolve(&boot, None, 192 << 20).unwrap();
            let (_, table) = written(&geom);
            let named = |label: &str| {
                table
                    .entries
                    .iter()
                    .find(|e| e.name == label)
                    .unwrap_or_else(|| panic!("{name}: no {label} partition"))
            };
            let (seed, rootfs) = (named(SEED_PARTLABEL), named("rootfs"));
            assert_eq!(
                rootfs.flags & LEGACY_BIOS_BOOTABLE,
                LEGACY_BIOS_BOOTABLE,
                "{name}: the rootfs must be the partition a bootloader scans"
            );
            assert_eq!(
                seed.flags, 0,
                "{name}: the seed holds personalization, never a bootflow"
            );
            assert!(
                seed.first_lba < rootfs.first_lba,
                "{name}: the seed precedes the rootfs, which is why the flag is needed"
            );
        }
    }

    /// A fitted image sizes the disk to the *exact* minimum that contains its rootfs plus
    /// the backup table, so its last partition LBA is the last usable LBA and there is no
    /// spare sector anywhere to absorb an off-by-one.
    ///
    /// [`Geometry::resolve`] cannot catch that: it starts from a disk size and rounds the
    /// partition down into what is left, so it always ends at or below the limit however the
    /// reservation is counted. Only the inverse direction puts the arithmetic against the
    /// real GPT writer, which is the one that decides whether the range is legal.
    ///
    /// Both boot shapes, because they place the rootfs at different offsets and the
    /// depthcharge one also has to fit its kernel entries into the same table.
    #[test]
    fn a_fitted_geometry_ends_exactly_on_the_last_usable_lba() {
        for (name, boot) in [("rkbin", rkbin_boot()), ("depthcharge", depthcharge_boot())] {
            let rootfs_bytes = 256 * 1024 * 1024;
            let region = crate::image::geometry::BootRegion::resolve(&boot, None).unwrap();
            let geom = Geometry::around_rootfs(region, rootfs_bytes).unwrap();
            // The writer refuses a partition past the usable range, so reaching here at
            // all is the assertion: the disk is one sector-perfect fit.
            let (_, table) = written(&geom);
            let rootfs = table.entries.last().unwrap();
            assert_eq!(
                rootfs.first_lba, geom.rootfs_first_lba,
                "{name}: rootfs starts where the geometry said"
            );
            assert_eq!(
                sectors(rootfs) * SECTOR,
                rootfs_bytes,
                "{name}: the partition is exactly the filesystem, with nothing floored away"
            );
            let header = &table.header;
            assert_eq!(
                rootfs.last_lba, header.last_usable,
                "{name}: a fitted disk wastes no sector — the rootfs ends on the last usable LBA"
            );
            assert!(
                rootfs.first_lba >= header.first_usable,
                "{name}: the rootfs must clear the primary table ({} < {})",
                rootfs.first_lba,
                header.first_usable
            );
        }
    }

    /// The depthcharge table is the whole boot mechanism, so every field the firmware
    /// reads is asserted: the ChromeOS kernel type GUID, the exact LBA range, and the
    /// attribute word that says "boot this". A wrong value here is a board that
    /// silently refuses the image.
    ///
    /// The **spare** slot is asserted just as closely, because it is what makes a
    /// kernel upgrade recoverable and each of its fields is required for a different
    /// reason: the type GUID is how `depthchargectl` finds it as an upgrade target
    /// at all, and priority 0 is what stops the firmware booting a partition that so
    /// far contains nothing but zeroes.
    #[test]
    fn a_depthcharge_table_contains_a_bootable_kernel_slot_and_an_unbootable_spare() {
        let geom = Geometry::resolve(&depthcharge_boot(), None, 512 << 20).unwrap();
        let (_, table) = written(&geom);
        let parts = &table.entries;
        assert_eq!(parts.len(), 4, "seed + KERN-A + KERN-B + rootfs");

        // The seed sits below the kernel slots (11 MiB, directly under the 12 MiB
        // slot offset), so in a disk-ordered table it is entry 1 and the slots
        // follow. The firmware selects by type GUID, never by index, so the shift
        // costs nothing on the boot path.
        let seed = &parts[0];
        assert_eq!(seed.name, "b2d-seed");
        assert_eq!(seed.first_lba, 11 * 1024 * 1024 / 512);
        assert_eq!(sectors(seed), 2048, "1 MiB");
        assert_eq!(seed.part_type, PartType::Gpt(BASIC_DATA_TYPE));
        assert_eq!(seed.partuuid, PartUuid::Gpt(SEED_GUID));
        assert_eq!(seed.flags, 0);

        let cros_kernel = PartType::Gpt(CHROMEOS_KERNEL_TYPE);

        let kern_a = &parts[1];
        assert_eq!(
            kern_a.part_type, cros_kernel,
            "the firmware finds the kernel by this type GUID and nothing else"
        );
        assert_eq!(kern_a.name, "KERN-A");
        assert_eq!(kern_a.first_lba, 24_576);
        assert_eq!(sectors(kern_a), 32_768);
        assert_eq!(
            kern_a.flags, 0x015A_0000_0000_0000,
            "priority=10 tries=5 successful=1 — the bits that make it boot"
        );
        assert_eq!(kern_a.partuuid, PartUuid::Gpt(KPART_GUIDS[0]));

        let kern_b = &parts[2];
        assert_eq!(
            kern_b.part_type, cros_kernel,
            "the spare has the kernel type GUID too — that is how depthchargectl \
             discovers it as an upgrade target, since it selects by type, not attributes"
        );
        assert_eq!(kern_b.name, "KERN-B");
        assert_eq!(
            kern_b.first_lba, 57_344,
            "the spare abuts KERN-A, so a payload sized for one slot cannot overrun into \
             the other"
        );
        assert_eq!(sectors(kern_b), 32_768);
        assert_eq!(
            kern_b.flags, 0,
            "priority 0 — the spare ships empty, and the firmware must never boot it \
             until an upgrade has put a kernel in it"
        );
        assert_ne!(
            kern_b.partuuid, kern_a.partuuid,
            "the slots must be distinguishable: depthcharge substitutes the booted slot's \
             PARTUUID into kern_guid=, which is how the running system knows which slot it \
             came up from and therefore which one it may overwrite"
        );
        assert_eq!(kern_b.partuuid, PartUuid::Gpt(KPART_GUIDS[1]));

        let root = &parts[3];
        assert_eq!(root.part_type, PartType::Gpt(LINUX_FS_TYPE));
        assert_eq!(root.first_lba, 90_112, "the rootfs sits behind both slots");
        assert_eq!(
            root.flags, LEGACY_BIOS_BOOTABLE,
            "the rootfs is marked bootable and has nothing else — none of the \
             selection bits, which live on the kernel slots the firmware picks among"
        );
        assert_eq!(
            root.partuuid,
            PartUuid::Gpt(ROOTFS_GUID),
            "the PARTUUID the signed kernel cmdline roots on"
        );
    }

    /// Under the efi loader the ESP sits between the seed and the rootfs, typed as an
    /// EFI system partition and having the derived GUID, and it is the one partition
    /// marked bootable: u-boot's scan then opens it and finds the loader, and never
    /// opens the rootfs, which has no extlinux menu.
    #[test]
    fn under_the_efi_loader_the_esp_is_the_bootable_partition() {
        let geom =
            Geometry::resolve(&rkbin_boot(), Some((BootVolume::Esp, 64 << 20)), 512 << 20).unwrap();
        let (_, table) = written(&geom);
        let parts = &table.entries;
        assert_eq!(parts.len(), 3, "seed + esp + rootfs");
        assert_eq!(parts[0].name, SEED_PARTLABEL);
        let esp = &parts[1];
        assert_eq!(esp.name, ESP_PARTLABEL);
        assert_eq!(esp.part_type, PartType::Gpt(EFI_SYSTEM_TYPE));
        assert_eq!(esp.first_lba, 16 * 1024 * 1024 / 512);
        assert_eq!(sectors(esp), 64 * 1024 * 1024 / 512);
        assert_eq!(esp.partuuid, PartUuid::Gpt(ESP_GUID));
        assert_eq!(esp.flags, LEGACY_BIOS_BOOTABLE);
        let rootfs = &parts[2];
        assert_eq!(
            rootfs.first_lba,
            80 * 1024 * 1024 / 512,
            "the rootfs follows the ESP"
        );
        assert_eq!(rootfs.flags, 0, "the ESP is the partition u-boot opens");
        assert_eq!(rootfs.partuuid, PartUuid::Gpt(ROOTFS_GUID));
    }

    /// The rootfs's entry number the boot region reports is the one the table gives it,
    /// in every layout: GRUB's core image finds the rootfs by that number.
    #[test]
    fn the_rootfs_index_the_region_reports_is_the_one_the_table_writes() {
        for (name, boot, esp) in [
            ("rkbin", rkbin_boot(), None),
            ("rkbin-efi", rkbin_boot(), Some((BootVolume::Esp, 64 << 20))),
            ("depthcharge", depthcharge_boot(), None),
        ] {
            let geom = Geometry::resolve(&boot, esp, 512 << 20).unwrap();
            let region = crate::image::geometry::BootRegion::resolve(&boot, esp).unwrap();
            let (_, table) = written(&geom);
            let rootfs = table.entries.iter().find(|e| e.name == "rootfs").unwrap();
            assert_eq!(rootfs.index, region.rootfs_index(), "{name}");
        }
    }
}
