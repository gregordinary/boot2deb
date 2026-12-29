//! The checks that read the disk image itself.
//!
//! Every structure is read by [`inspect`], at the offsets the image's own table and
//! identity give. A check that needs a structure another one could not read fails with
//! the same reason.

use super::{fact, Check};
use crate::inventory;
use crate::published::PublishedImage;
use boot2deb_core::inventory::{role, DiskDigest, InventoryFile, StageEntry};
use boot2deb_core::model::{BootVolume, ImageBuild, Layout, ResolvedBoot, ResolvedRkbinBoot};
use boot2deb_core::press::ArtifactRole;
use boot2deb_core::provenance::ProvenanceManifest;
use boot2deb_core::size::{parse_image_size, parse_size, ImageSize, Slack};
use boot2deb_engine::image::inspect::{self, DiskTable, Partition, RawImage, Superblock};
use boot2deb_engine::image::{files, part_uuids, ImageIdentity, PartUuids};
use boot2deb_engine::EngineError;

/// What a check found, or why it failed.
type Found = Result<String, String>;

/// A finished disk image, opened, with what its build says about it.
pub(super) struct Disk<'a> {
    built: &'a PublishedImage,
    /// The image stage's inventory entry.
    entry: &'a StageEntry,
    prov: &'a ProvenanceManifest,
    /// The artifact's own row of the entry.
    row: &'a InventoryFile,
    /// The disk that row records.
    recorded: &'a DiskDigest,
    ib: ImageBuild<'a>,
    identity: ImageIdentity,
    ids: PartUuids,
    raw: RawImage,
    /// The partition table, or why it does not read.
    table: Result<DiskTable, String>,
    /// The rootfs partition, found by its PARTUUID, or why there is none.
    rootfs: Result<Partition, String>,
    /// The superblock in it, or why it does not read.
    superblock: Result<Superblock, String>,
}

/// The message of `e`, which is all a check says of it.
fn message(e: EngineError) -> String {
    e.to_string()
}

impl<'a> Disk<'a> {
    /// Open the artifact of `row`. A container is decompressed once, into a sparse
    /// temporary file in the artifact directory that is removed with the returned value.
    ///
    /// # Errors
    ///
    /// An artifact that cannot be opened.
    pub(super) fn open(
        built: &'a PublishedImage,
        entry: &'a StageEntry,
        prov: &'a ProvenanceManifest,
        row: &'a InventoryFile,
        recorded: &'a DiskDigest,
    ) -> super::Result<Self> {
        let build = &built.pinned.build;
        let ib = build.as_image().ok_or("the build has no image")?;
        let identity = built.identity();
        let ids = part_uuids(ib, &identity)?;
        let raw = RawImage::open(&built.out_dir.join(&row.file), &built.out_dir)?;
        let table = inspect::read_table(&raw).map_err(message);
        let rootfs = table
            .as_ref()
            .map_err(Clone::clone)
            .and_then(|t| t.by_partuuid(&raw, &ids.rootfs).map_err(message));
        let superblock = rootfs
            .as_ref()
            .map_err(Clone::clone)
            .and_then(|p| inspect::superblock(&raw, p).map_err(message));
        Ok(Disk {
            built,
            entry,
            prov,
            row,
            recorded,
            ib,
            identity,
            ids,
            raw,
            table,
            rootfs,
            superblock,
        })
    }

    /// Every check of the disk, in order.
    ///
    /// # Errors
    ///
    /// A recorded image size that does not parse.
    pub(super) fn checks(&self) -> super::Result<Vec<Check>> {
        let mut checks = vec![
            fact("size", self.length()),
            fact("disk sha256", self.digest()),
            fact("partition table", self.partition_table()),
            fact("rootfs partition", self.rootfs_partition()),
            fact("rootfs uuid", self.rootfs_uuid()),
            fact("fstab", self.fstab()),
            fact("ext4 fits", self.ext4_fits()),
        ];
        checks.extend(self.bootable());
        if let ImageSize::Fit(slack) = parse_image_size(&self.prov.image.image_size)? {
            checks.push(fact("slack", self.slack(slack)));
        }
        if let Some(boot) = self.ib.build.rkbin_boot() {
            checks.push(self.boot_region(boot));
        }
        checks.push(fact("seed partition", self.seed()));
        if matches!(self.ib.build.boot, ResolvedBoot::Depthcharge(_)) {
            checks.push(fact("kernel slots", self.kernel_slots()));
        }
        checks.push(fact("rootfs files", self.rootfs_files()));
        Ok(checks)
    }

    /// The partition table, or why it does not read.
    fn table(&self) -> Result<&DiskTable, String> {
        self.table.as_ref().map_err(Clone::clone)
    }

    /// The rootfs partition, or why it was not found.
    fn rootfs(&self) -> Result<&Partition, String> {
        self.rootfs
            .as_ref()
            .map_err(|e| format!("could not find the rootfs partition: {e}"))
    }

    /// 5. The disk is the length every record states: the build's digest record, the
    ///    provenance, and what the container decompressed to.
    fn length(&self) -> Found {
        let (len, image) = (self.raw.len(), &self.prov.image);
        if len == self.recorded.bytes && len == image.image_bytes && len > 0 {
            return Ok(format!(
                "{} -> {len} bytes on disk, as recorded",
                image.image_size
            ));
        }
        Err(format!(
            "the disk is {len} bytes; the build recorded {} and the provenance {}",
            self.recorded.bytes, image.image_bytes
        ))
    }

    /// 5. Its bytes are the disk the build recorded. A raw artifact is the disk, and has
    ///    been hashed as the artifact already.
    fn digest(&self) -> Found {
        let found = if self.row.is_raw_disk() {
            self.row.sha256.clone()
        } else {
            self.raw.sha256_at(0, self.raw.len()).map_err(message)?
        };
        if found == self.recorded.sha256 {
            return Ok("the disk the build recorded, byte for byte".into());
        }
        Err(format!(
            "the disk hashes to {found}, and the build recorded {}",
            self.recorded.sha256
        ))
    }

    /// 6. The partition table is the kind the boot method writes, and reads strictly: the
    ///    primary validates, and a GPT's backup is on the disk's last LBA and agrees with
    ///    it.
    fn partition_table(&self) -> Found {
        let table = self.table()?;
        let want = self.ib.build.boot.partition_table();
        if table.kind != want {
            return Err(format!(
                "the disk's partition table is {}, and the boot method writes {want}",
                table.kind
            ));
        }
        let entries = format!("{}, {} entries", table.kind, table.entries.len());
        match &table.backup {
            None => Ok(entries),
            Some(Ok(())) => Ok(format!(
                "{entries}; the backup on the last LBA agrees with the primary"
            )),
            Some(Err(why)) => Err(why.clone()),
        }
    }

    /// 7. The rootfs partition has the PARTUUID the image's identity gives it, and a Linux
    ///    filesystem's type.
    fn rootfs_partition(&self) -> Found {
        let p = self.rootfs.as_ref().map_err(Clone::clone)?;
        if !p.part_type.is_linux_fs() {
            return Err(format!(
                "entry {} has type {}, not a Linux filesystem's",
                p.index, p.part_type
            ));
        }
        Ok(format!(
            "entry {} ({:?}), PARTUUID {}, Linux filesystem type",
            p.index, p.name, self.ids.rootfs
        ))
    }

    /// 7. The filesystem in it has the image's own UUID.
    fn rootfs_uuid(&self) -> Found {
        inspect::check_rootfs_uuid(&self.raw, self.rootfs()?, &self.identity).map_err(message)
    }

    /// 7. Its `/etc/fstab` mounts this disk's partitions.
    fn fstab(&self) -> Found {
        inspect::check_fstab(&self.raw, self.rootfs()?, self.ib, &self.identity).map_err(message)
    }

    /// 8. The ext4 filesystem is exactly its partition, as the superblock on the disk
    ///    states it and as the provenance recorded it. Larger and it will not mount;
    ///    smaller and the difference is wasted.
    fn ext4_fits(&self) -> Found {
        let p = self.rootfs()?;
        let sb = self.superblock.as_ref().map_err(Clone::clone)?;
        let geometry = &self.prov.filesystem.geometry;
        let recorded = geometry.total_blocks * geometry.block_size as u64;
        if sb.bytes() == Some(p.bytes) && p.bytes == recorded {
            return Ok(format!(
                "{} x {} = {} bytes — the filesystem fills the partition exactly, as recorded",
                sb.blocks, sb.block_size, p.bytes
            ));
        }
        Err(format!(
            "the partition is {} bytes, the superblock states {} x {}, and the provenance \
             {} x {}",
            p.bytes, sb.blocks, sb.block_size, geometry.total_blocks, geometry.block_size
        ))
    }

    /// 9. The partition the firmware or bootloader will look inside is marked so.
    ///
    /// Without a boot volume that is the rootfs: U-Boot's `bootflow scan` considers
    /// only partitions marked bootable once any is marked, and only partition 1 when
    /// none is, and partition 1 is the seed. Nothing about a filesystem's contents says
    /// whether the bootloader will ever open it, so the attribute is its own check.
    ///
    /// With a boot volume, the volume is found by its PARTUUID, checked against the
    /// type the firmware selects it by, and read back with what the firmware loads from
    /// it.
    fn bootable(&self) -> Vec<Check> {
        let Some((kind, _)) = self.ib.boot_volume() else {
            let marked = self.rootfs().and_then(|p| {
                if p.bootable {
                    Ok("the table entry is marked bootable".to_string())
                } else {
                    Err(
                        "the rootfs table entry is not marked bootable — a scanning \
                         bootloader will never open it"
                            .to_string(),
                    )
                }
            });
            return vec![fact("rootfs bootable", marked)];
        };
        let name = kind.describe();
        let volume = self
            .table()
            .and_then(|t| {
                let id = self.ids.boot_volume.as_ref();
                let id =
                    id.ok_or_else(|| "the image's identity gives it no PARTUUID".to_string())?;
                t.by_partuuid(&self.raw, id)
                    .and_then(|p| inspect::boot_volume(&self.raw, &p, self.ib, kind))
                    .map_err(message)
            })
            .map_err(|e| format!("could not read the {name}: {e}"));
        let volume = volume.as_ref().map_err(Clone::clone);
        // The rpi boot ROM reads the first MBR entry by its type and ignores the
        // active flag; u-boot's UEFI scan reads only a partition marked bootable.
        let selected = volume.clone().and_then(|v| match kind {
            BootVolume::Firmware if v.typed => {
                Ok("the MBR's first entry, typed FAT32 by LBA (0x0c)")
            }
            BootVolume::Firmware => Err("the boot volume is not the MBR's first entry typed \
                                         FAT32 by LBA (0x0c) — the boot ROM will not read it"
                .to_string()),
            BootVolume::Esp if !v.typed => Err("the EFI system partition's entry does not have \
                                                the EFI system type — firmware will not select it"
                .to_string()),
            BootVolume::Esp if !v.bootable => Err("the EFI system partition is not marked \
                                                   bootable — u-boot's scan will never open it"
                .to_string()),
            BootVolume::Esp => {
                Ok("the EFI system partition has the EFI system type and the bootable attribute")
            }
        });
        let contents = volume.and_then(|v| match &v.findings {
            _ if !v.fat32 => Err("the volume is not FAT32".to_string()),
            Some(found) => Err(format!("the volume does not scan clean:\n{found}")),
            None if !v.missing.is_empty() => {
                Err(format!("the volume holds no {}", v.missing.join(", ")))
            }
            None => Ok(format!(
                "FAT32, scans clean, holds {}",
                v.required.join(", ")
            )),
        });
        let (selected_by, contains) = match kind {
            BootVolume::Esp => ("esp bootable", "esp contents"),
            BootVolume::Firmware => ("boot volume type", "boot volume contents"),
        };
        vec![
            fact(selected_by, selected.map(str::to_string)),
            fact(contains, contents),
        ]
    }

    /// 10. A fitted size left the slack it asked for, measured as the formatter measures
    ///     it: free blocks once the source is written, by the superblock on the disk.
    fn slack(&self, slack: Slack) -> Found {
        let sb = self.superblock.as_ref();
        let sb = sb.map_err(|e| format!("could not read the free-block count: {e}"))?;
        let geometry = &self.prov.filesystem.geometry;
        let block_size = geometry.block_size as u64;
        let required = required_free_blocks(slack, geometry.total_blocks, block_size);
        if sb.free_blocks >= required {
            return Ok(format!(
                "{} free of {} blocks; the minimum is {required} — honored",
                sb.free_blocks, sb.blocks
            ));
        }
        Err(format!(
            "{} free blocks, under the {required} that {} requires",
            sb.free_blocks, self.prov.image.image_size
        ))
    }

    /// 11. The boot region contains the bootloader the image stage placed, byte for byte.
    ///     A split build has it in the boot image, which is checked against the same
    ///     record.
    fn boot_region(&self, boot: &ResolvedRkbinBoot) -> Check {
        if self.entry.layout != Some(Layout::Split) {
            return fact("boot region", self.payloads(&self.raw, boot));
        }
        let dir = &self.built.out_dir;
        let raw = self
            .built
            .disk_image(ArtifactRole::Boot)
            .and_then(|(row, _)| Ok(RawImage::open(&inventory::verified(dir, row)?, dir)?));
        match raw {
            Ok(raw) => fact("boot image region", self.payloads(&raw, boot)),
            Err(e) => fact("boot image", Err(e.to_string())),
        }
    }

    /// Each payload the image stage consumed is in `raw` at its offset, by the digest the
    /// stage recorded for it.
    fn payloads(&self, raw: &RawImage, boot: &ResolvedRkbinBoot) -> Found {
        let mut found = Vec::new();
        for (name, offset) in [
            (role::IDBLOADER, &boot.offsets.idbloader),
            (role::UBOOT_ITB, &boot.offsets.uboot_itb),
        ] {
            let input = self.entry.input(name);
            let input =
                input.ok_or_else(|| format!("the image stage recorded no {name} it placed"))?;
            let at = parse_size(offset)
                .map_err(|e| format!("the {name} offset {offset:?} does not parse: {e}"))?;
            let sha256 = raw.sha256_at(at, input.size).map_err(message)?;
            if sha256 != input.sha256 {
                return Err(format!(
                    "the {} bytes at {at} hash to {sha256}, not to the {} ({}) the image \
                     stage placed",
                    input.size, input.file, input.sha256
                ));
            }
            found.push(format!("{} at {at}", input.file));
        }
        Ok(format!("holds {}", found.join(" and ")))
    }

    /// 12. The seed partition, as the board finds it and reads it.
    fn seed(&self) -> Found {
        inspect::check_seed(&self.raw, self.table()?, &self.ids).map_err(message)
    }

    /// 13. The kernel slots, on a board whose firmware boots them. Each is found by the
    ///     GUID the image's identity gives it.
    fn kernel_slots(&self) -> Found {
        inspect::check_kernel_slots(&self.raw, self.table()?, self.ib, &self.identity)
            .map_err(message)?
            .ok_or_else(|| "the geometry has no kernel slot".into())
    }

    /// 14. The files in the rootfs are the files its manifest lists, down to every field.
    ///
    /// The manifest was written from this filesystem before it was placed, so any
    /// difference is a defect in the placement or the record, and nothing is set aside.
    fn rootfs_files(&self) -> Found {
        let listed = crate::artifacts::files_manifest(self.prov, &self.built.out_dir)
            .map_err(|e| format!("could not read the file manifest: {e}"))?
            .ok_or("the provenance records no file manifest")?;
        let found = files::manifest_of_image(&self.raw, self.rootfs()?)
            .map_err(|e| format!("could not walk the rootfs partition: {e}"))?;
        let diff = boot2deb_core::files::compare(&listed, &found);
        if diff.is_empty() {
            return Ok(format!(
                "{} paths, each as the manifest lists it",
                found.entries.len() + 1
            ));
        }
        let first = diff.changed.first();
        Err(format!(
            "{} changed, {} added, {} removed against the manifest{}",
            diff.changed.len(),
            diff.added.len(),
            diff.removed.len(),
            first
                .map(|c| format!(", first {} ({})", c.path, c.fields.join(", ")))
                .unwrap_or_default()
        ))
    }
}

/// The fewest free blocks a fitted filesystem of `total_blocks` must keep to honor
/// `slack`.
///
/// Both minimums round up to whole blocks, because the formatter cannot leave a fraction
/// of one free. A share is the fewest blocks that are at least that share of the
/// filesystem, which is what the formatter searches for, so a filesystem sitting exactly
/// at the minimum passes and one a fraction of a block short of the share does not.
fn required_free_blocks(slack: Slack, total_blocks: u64, block_size: u64) -> u64 {
    match slack {
        Slack::Share(hundredths) => (total_blocks * hundredths as u64).div_ceil(10_000),
        Slack::Bytes(bytes) => bytes.div_ceil(block_size),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A share asks for whole blocks rounded up, as the formatter's fit search does: a
    /// fifth of 1001 blocks is 200.2, so 200 free is short and 201 is the minimum.
    #[test]
    fn a_slack_minimum_rounds_up_to_whole_blocks() {
        assert_eq!(required_free_blocks(Slack::Share(2000), 1001, 4096), 201);
        // A share that divides exactly asks for exactly that many.
        assert_eq!(required_free_blocks(Slack::Share(2000), 1000, 4096), 200);
        assert_eq!(required_free_blocks(Slack::Share(150), 10_000, 4096), 150);
        // A byte minimum is whole blocks too: one byte past a block needs a second.
        assert_eq!(required_free_blocks(Slack::Bytes(4097), 1000, 4096), 2);
        assert_eq!(required_free_blocks(Slack::Bytes(8192), 1000, 4096), 2);
    }
}
