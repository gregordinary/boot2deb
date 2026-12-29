//! Read back what a *finished* image artifact says about itself. That is its partition
//! table (both copies of a GPT, or the MBR), its rootfs superblock, its boot volume, and
//! the bytes of its boot region.
//!
//! The counterpart of this module's `ext4`, `bootvol`, `gpt` and `mbr` siblings, which
//! write those structures. This module exists so the acceptance gate asks the questions in the same
//! language the image was written in. The alternative is a second implementation of every
//! parser, in a second language, that nothing tests.
//!
//! **Every read is bounded by the image.** An artifact is opened as a [`RawImage`]. A raw
//! `.img` is read in place, and a compressed one is decompressed first into a sparse
//! temporary file. Every structure is then reached by seeking, not by decompressing
//! everything ahead of it.
//!
//! The table is read by this crate's strict readers (the `gptread` and `mbr` modules).
//! Every partition extent is checked against the image's length with checked arithmetic
//! before anything is read inside it. The filesystems are read by ferrosys, the library
//! that wrote them, each limited to its partition's extent. A corrupt or truncated
//! artifact is an error that says what is wrong with it. It is never an allocation the
//! size of a field's claim.
//!
//! Partitions are found by their PARTUUID, which the image's identity fixes, and their
//! type is a separate fact checked against it. Finding them by name would tie the
//! reader to a label the recipe can choose (`--rootfs-label`). It would also accept an
//! entry of the wrong type under the right name.
//!
//! Pure except for reading the artifact and writing the sparse temporary file: no mount,
//! no loop device, no root.

use super::gptread::{self, SECTOR};
use super::{bootvol, depthcharge, geometry, mbr, table, ImageIdentity, PartUuid, PartUuids};
use crate::error::EngineError;
use crate::press::seed::{SEED_FILE, SEED_LABEL};
use crate::press::verify::TableEntry;
use boot2deb_core::model::{BootVolume, ImageBuild, PartitionTable};
use boot2deb_core::press::{SEED_PARTITION_BYTES, SEED_PARTLABEL};
use cros_kpart::{KernelPartition, KERNEL_TYPE_GUID};
use ferrosys::ext;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// The GPT type GUID of a Linux filesystem partition, which the image node gives the
/// rootfs.
pub const LINUX_FS_TYPE: Uuid = Uuid::from_u128(0x0fc63daf_8483_4772_8e79_3d69d8477de4);

/// The GPT type GUID of an EFI system partition, which firmware selects the partition by.
pub const EFI_SYSTEM_TYPE: Uuid = Uuid::from_u128(0xc12a7328_f81f_11d2_ba4b_00a0c93ec93b);

/// GPT attribute bit 2, "legacy BIOS bootable", read back here as the writer's
/// [`gpt`](super::gpt) side sets it.
const LEGACY_BIOS_BOOTABLE: u64 = 1 << 2;

/// An MBR entry's status byte when the entry is marked active, the MBR's "bootable".
const MBR_ACTIVE: u64 = 0x80;

/// A finished image, readable by offset.
///
/// A raw `.img` is read where it is. A `.img.xz` or `.img.gz` cannot seek, so it is
/// decompressed into a sparse temporary file in the caller's scratch directory.
/// The file has no name there, so the kernel frees its space when this is dropped and
/// also when the process is killed. It stays proportional to the image's data rather
/// than its length.
pub struct RawImage {
    /// The open image bytes: the artifact itself, or the decompressed temporary file.
    file: File,
    /// The image's length in bytes, which every read is checked against.
    len: u64,
    /// The artifact this was opened from, for messages.
    artifact: PathBuf,
}

impl RawImage {
    /// Open `artifact` for reading by offset, decompressing it into `scratch` first when
    /// it is a container.
    ///
    /// # Errors
    ///
    /// [`EngineError`] when the artifact cannot be read or decompressed, or is not an
    /// image artifact by name.
    pub fn open(artifact: &Path, scratch: &Path) -> Result<Self, EngineError> {
        use crate::press::write::Container;
        let file = if Container::of(artifact)? == Container::Raw {
            File::open(artifact).map_err(|s| EngineError::io(artifact, s))?
        } else {
            let mut temp =
                tempfile::tempfile_in(scratch).map_err(|s| EngineError::io(scratch, s))?;
            decompress_sparse(artifact, &mut temp, scratch)?;
            temp.rewind().map_err(|s| EngineError::io(scratch, s))?;
            temp
        };
        Self::of_file(file, artifact)
    }

    /// The raw image in the open `file`, which messages call `name`. For an image that has
    /// no name yet.
    ///
    /// # Errors
    ///
    /// [`EngineError::Io`] when the file's length cannot be read.
    pub fn of_file(file: File, name: &Path) -> Result<Self, EngineError> {
        let len = file.metadata().map_err(|s| EngineError::io(name, s))?.len();
        Ok(Self {
            file,
            len,
            artifact: name.to_path_buf(),
        })
    }

    /// The image's length in bytes: the decompressed disk, for a container.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether the image is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The artifact this image was opened from.
    #[must_use]
    pub fn artifact(&self) -> &Path {
        &self.artifact
    }

    /// A second handle on the image bytes, for a reader that takes ownership of one.
    ///
    /// # Errors
    ///
    /// [`EngineError::Io`] when the handle cannot be duplicated.
    pub fn handle(&self) -> Result<File, EngineError> {
        self.file
            .try_clone()
            .map_err(|s| EngineError::io(&self.artifact, s))
    }

    /// The sha256 of `len` bytes at `offset`, read a chunk at a time.
    ///
    /// # Errors
    ///
    /// [`EngineError::ImageFileInvalid`] when the extent runs past the image's end, and
    /// [`EngineError::Io`] when it cannot be read.
    pub fn sha256_at(&self, offset: u64, len: u64) -> Result<String, EngineError> {
        self.check_extent(offset, len, "the region")?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 1 << 20];
        let mut done = 0u64;
        while done < len {
            let n = buf
                .len()
                .min(usize::try_from(len - done).unwrap_or(buf.len()));
            self.file
                .read_exact_at(&mut buf[..n], offset + done)
                .map_err(|s| EngineError::io(&self.artifact, s))?;
            hasher.update(&buf[..n]);
            done += n as u64;
        }
        Ok(boot2deb_core::hex::encode(&hasher.finalize()))
    }

    /// The `len` bytes at `offset`, read whole. For a region with a small fixed limit, such
    /// as a kernel slot.
    fn bytes_at(&self, offset: u64, len: u64, what: &str) -> Result<Vec<u8>, EngineError> {
        self.check_extent(offset, len, what)?;
        let len = usize::try_from(len).map_err(|_| self.invalid(format!("{what} is too large")))?;
        let mut bytes = vec![0u8; len];
        self.file
            .read_exact_at(&mut bytes, offset)
            .map_err(|s| EngineError::io(&self.artifact, s))?;
        Ok(bytes)
    }

    /// Fail unless `len` bytes at `offset` lie inside the image.
    fn check_extent(&self, offset: u64, len: u64, what: &str) -> Result<(), EngineError> {
        match offset.checked_add(len) {
            Some(end) if end <= self.len => Ok(()),
            _ => Err(self.invalid(format!(
                "{what} at byte {offset} ({len} bytes) runs past the image's end ({} bytes)",
                self.len
            ))),
        }
    }

    /// An [`EngineError::ImageFileInvalid`] naming this image.
    fn invalid(&self, detail: String) -> EngineError {
        EngineError::ImageFileInvalid {
            target: self.artifact.display().to_string(),
            detail,
        }
    }

    /// A `Read + Seek` view of the image bytes, for the table reader.
    fn device(&self) -> Result<File, EngineError> {
        let mut f = self.handle()?;
        f.seek(SeekFrom::Start(0))
            .map_err(|s| EngineError::io(&self.artifact, s))?;
        Ok(f)
    }
}

/// An image's partition table as the strict reader found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskTable {
    /// Which table the image has.
    pub kind: PartitionTable,
    /// The used entries of the primary table, in index order.
    pub entries: Vec<TableEntry>,
    /// What a GPT's backup copy came to: `Ok` when it sits on the image's last LBA and
    /// agrees with the primary, otherwise why not. An image file is exactly its disk, so
    /// anything but `Ok` is a defect in the file. `None` under an MBR, which has no
    /// backup.
    pub backup: Option<Result<(), String>>,
}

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
    /// rootfs: [`LINUX_FS_TYPE`] or MBR type `83`.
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

/// One partition, its extent resolved and checked against the image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Partition {
    /// The entry's index (1-based).
    pub index: u32,
    /// The entry's label. Empty under an MBR.
    pub name: String,
    /// Byte offset of the partition's first sector.
    pub start: u64,
    /// The partition's length in bytes.
    pub bytes: u64,
    /// The entry's type.
    pub part_type: PartType,
    /// Whether the entry is marked bootable: a GPT entry's legacy-BIOS-bootable
    /// attribute, or an MBR entry's active status.
    ///
    /// U-Boot's `bootflow scan` narrows to the partitions marked with it as soon as any
    /// partition on the medium is. It scans partition 1 alone when none is, and
    /// partition 1 is the seed. An unmarked boot partition is therefore a board that
    /// gets to its prompt and finds nothing to boot, which no filesystem-level check can
    /// see.
    pub bootable: bool,
}

/// Read `image`'s partition table: the primary, strictly, and a GPT's backup against it.
///
/// # Errors
///
/// [`EngineError::ImageVerifyTable`] when the primary table does not validate.
pub fn read_table(image: &RawImage) -> Result<DiskTable, EngineError> {
    let mut dev = image.device()?;
    let primary = table::read_primary(&mut dev, image.len).map_err(|detail| {
        EngineError::ImageVerifyTable {
            target: image.artifact.display().to_string(),
            detail,
        }
    })?;
    let backup = match &primary {
        table::Table::Gpt(gpt) => Some(gptread::check_backup(&mut dev, image.len, gpt)),
        table::Table::Mbr(_) => None,
    };
    Ok(DiskTable {
        kind: primary.kind(),
        entries: primary.into_entries(),
        backup,
    })
}

impl DiskTable {
    /// The partition whose PARTUUID is `id`, its extent checked against `image`.
    ///
    /// # Errors
    ///
    /// [`EngineError::ImageVerifyTable`] when no entry has the PARTUUID, and
    /// [`EngineError::ImageFileInvalid`] when its extent runs past the image's end.
    pub fn by_partuuid(&self, image: &RawImage, id: &PartUuid) -> Result<Partition, EngineError> {
        let want = id.to_string();
        let entry = self
            .entries
            .iter()
            .find(|e| e.partuuid == want)
            .ok_or_else(|| EngineError::ImageVerifyTable {
                target: image.artifact.display().to_string(),
                detail: format!("no partition with PARTUUID {want} in the primary table"),
            })?;
        // The table reader already held first <= last; the byte extent is what the image
        // must contain.
        let start = entry.first_lba.checked_mul(SECTOR);
        let bytes = (entry.last_lba - entry.first_lba)
            .checked_add(1)
            .and_then(|n| n.checked_mul(SECTOR));
        let (Some(start), Some(bytes)) = (start, bytes) else {
            return Err(image.invalid(format!(
                "partition {} (LBA {}..{}) is beyond any addressable offset",
                entry.index, entry.first_lba, entry.last_lba
            )));
        };
        image.check_extent(start, bytes, &format!("partition {}", entry.index))?;
        let (part_type, bootable) = match self.kind {
            PartitionTable::Gpt => (
                PartType::Gpt(Uuid::parse_str(&entry.part_type).unwrap_or(Uuid::nil())),
                entry.flags & LEGACY_BIOS_BOOTABLE != 0,
            ),
            PartitionTable::Mbr => (
                PartType::Mbr(
                    u8::from_str_radix(entry.part_type.trim_start_matches("0x"), 16).unwrap_or(0),
                ),
                entry.flags == MBR_ACTIVE,
            ),
        };
        Ok(Partition {
            index: entry.index,
            name: entry.name.clone(),
            start,
            bytes,
            part_type,
            bootable,
        })
    }
}

/// What an ext4 superblock says about the filesystem's size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Superblock {
    /// The block size in bytes.
    pub block_size: u64,
    /// The filesystem's length in blocks.
    pub blocks: u64,
    /// The free-block count.
    ///
    /// This is the number a fitted `image_size` was measured against. The formatter
    /// decides how large the filesystem is from what it wrote. Nothing outside the
    /// superblock says whether the slack a recipe asked for survived.
    pub free_blocks: u64,
}

impl Superblock {
    /// The filesystem's length in bytes, `None` when it overflows (which no partition
    /// can contain).
    #[must_use]
    pub fn bytes(&self) -> Option<u64> {
        self.blocks.checked_mul(self.block_size)
    }
}

/// Open the ext4 filesystem in `part`, where it sits in the image.
///
/// The reader is ferrosys's, the library that wrote the filesystem. It is limited to the
/// partition's extent as well as its start, so it reads what a kernel mounting the
/// partition reads. A read past the partition's end fails, as one past the image's end
/// does, rather than taking bytes from whatever follows.
///
/// The open is strict: a superblock whose checksum does not hold is refused, and so is a
/// filesystem longer than its partition.
pub(super) fn open_ext4(
    image: &RawImage,
    part: &Partition,
) -> Result<ext::Reader<BufReader<File>>, EngineError> {
    let options = ext::OpenOptions::new().base(part.start).len(part.bytes);
    ext::Reader::open_with(BufReader::new(image.handle()?), &options).map_err(|e| {
        image.invalid(format!(
            "partition {} does not open as an ext4 filesystem: {e}",
            part.index
        ))
    })
}

/// Read what the superblock of the ext4 filesystem in `part` says about its size.
///
/// # Errors
///
/// [`EngineError::ImageFileInvalid`] when the partition does not hold an ext4 filesystem
/// that a strict open accepts.
pub fn superblock(image: &RawImage, part: &Partition) -> Result<Superblock, EngineError> {
    let reader = open_ext4(image, part)?;
    let sb = reader.superblock();
    Ok(Superblock {
        // The open bounded the shift: it refuses a block size ext4 does not define.
        block_size: 1024 << sb.log_block_size,
        blocks: sb.blocks_count,
        free_blocks: sb.free_blocks_count,
    })
}

/// What an image's boot volume contains, read back from the artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeReport {
    /// Which volume it is.
    pub kind: BootVolume,
    /// Whether the entry has the type the firmware selects the volume by. That is the EFI
    /// system type for an EFI system partition. A firmware volume needs FAT32 by LBA
    /// (`0x0c`) on the MBR's first entry, the one the boot ROM reads.
    pub typed: bool,
    /// Whether the entry is marked bootable. Under the `efi` loader it is the partition
    /// u-boot's scan has to open. The Raspberry Pi boot ROM does not read it.
    pub bootable: bool,
    /// Whether the volume reads as FAT32. The UEFI specification requires it of a system
    /// partition on fixed media, and the image node formats every boot volume as FAT32.
    pub fat32: bool,
    /// The reader's scan of the whole volume, rendered, or `None` for a clean one.
    pub findings: Option<String>,
    /// The files the firmware reads from the volume, as paths from its root. They are the
    /// files the image node requires when it formats the volume. A firmware volume's
    /// include what its `config.txt` loads.
    pub required: Vec<String>,
    /// The required paths the volume does not hold as files.
    pub missing: Vec<String>,
}

/// Read the boot volume `part` of `ib`'s image back, and look for each file the firmware
/// reads from it. The volume is read where it sits, bounded to the partition.
///
/// # Errors
///
/// [`EngineError::ImageFileInvalid`] when its bytes do not open as a FAT volume.
pub fn boot_volume(
    image: &RawImage,
    part: &Partition,
    ib: ImageBuild,
    kind: BootVolume,
) -> Result<VolumeReport, EngineError> {
    use ferrosys::fat::{FatType, OpenOptions, Reader};
    let options = OpenOptions::new().base(part.start).len(part.bytes);
    let mut reader = Reader::open_with(image.handle()?, &options)
        .map_err(|e| image.invalid(format!("the {} does not open as FAT: {e}", kind.describe())))?;
    let fat32 = reader.layout().fat_type == FatType::Fat32;
    let scan = reader.scan();
    let findings = (!scan.is_clean()).then(|| scan.to_report().to_table());
    let config = match kind {
        BootVolume::Esp => None,
        BootVolume::Firmware => reader
            .lookup(format!("/{}", bootvol::CONFIG_TXT).as_bytes())
            .ok()
            .filter(|node| !node.is_dir())
            .and_then(|node| reader.read_data(&node).ok())
            .and_then(|bytes| String::from_utf8(bytes).ok()),
    };
    let required = bootvol::required_files(ib, kind, config.as_deref());
    let missing = required
        .iter()
        .filter(|path| {
            reader
                .lookup(path.as_bytes())
                .map_or(true, |node| node.is_dir())
        })
        .cloned()
        .collect();
    let typed = match kind {
        BootVolume::Esp => part.part_type == PartType::Gpt(EFI_SYSTEM_TYPE),
        BootVolume::Firmware => {
            part.part_type == PartType::Mbr(mbr::BOOT_VOLUME_TYPE) && part.index == 1
        }
    };
    Ok(VolumeReport {
        kind,
        typed,
        bootable: part.bootable,
        fat32,
        findings,
        required,
        missing,
    })
}

/// The rootfs of a finished image, once it is known to be the one its partition table
/// roots on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootedImage {
    /// The image's partition table.
    pub table: DiskTable,
    /// The rootfs partition.
    pub rootfs: Partition,
}

/// Check that the rootfs in `image` belongs to the partition table around it.
///
/// `identity` is what the image was assembled with. Every fact is read back out of the
/// image itself:
///
/// - The table validates, both copies of a GPT included, and has the root PARTUUID.
/// - That partition contains an ext4 filesystem with the identity's UUID.
/// - The `/etc/fstab` in it mounts root, and the boot volume where there is one, by an
///   identifier this disk has. An entry in another form, such as a label or a device
///   name, states no identifier to compare. Neither does an entry for any other mount
///   point, which can be on another disk.
///
/// # Errors
///
/// [`EngineError::ImageVerifyTable`] when the table does not validate, and
/// [`EngineError::ImageFileInvalid`] naming what disagrees with it.
pub fn rooted_image(
    image: &RawImage,
    ib: ImageBuild,
    identity: &ImageIdentity,
) -> Result<RootedImage, EngineError> {
    let ids = super::part_uuids(ib, identity)?;
    let table = read_table(image)?;
    if let Some(Err(why)) = &table.backup {
        return Err(EngineError::ImageVerifyTable {
            target: image.artifact.display().to_string(),
            detail: why.clone(),
        });
    }
    let rootfs = table.by_partuuid(image, &ids.rootfs)?;
    let mut reader = open_ext4(image, &rootfs)?;
    let uuid = Uuid::from_bytes(reader.superblock().uuid);
    if uuid != identity.ext4_uuid {
        return Err(image.invalid(format!(
            "partition {} contains the filesystem {uuid}, and the image was assembled with {}",
            rootfs.index, identity.ext4_uuid
        )));
    }
    let unreadable =
        |e: ext::ReadError| image.invalid(format!("its /etc/fstab cannot be read: {e}"));
    let (_, inode) = reader.lookup(b"/etc/fstab").map_err(unreadable)?;
    let fstab = reader.read_data(&inode).map_err(unreadable)?;
    check_fstab(
        &String::from_utf8_lossy(&fstab),
        &ids,
        uuid,
        ib.boot_volume().map(|(kind, _)| kind.mount_point()),
    )
    .map_err(|why| image.invalid(why))?;
    Ok(RootedImage { table, rootfs })
}

/// Check that `fstab` mounts `/`, and the boot volume at `volume_mount` where there is one,
/// from the partitions in `ids`. `ext4_uuid` is the rootfs filesystem's.
fn check_fstab(
    fstab: &str,
    ids: &PartUuids,
    ext4_uuid: Uuid,
    volume_mount: Option<&str>,
) -> Result<(), String> {
    for line in fstab.lines() {
        let mut fields = line.split_whitespace();
        let (Some(source), Some(mount)) = (fields.next(), fields.next()) else {
            continue;
        };
        if source.starts_with('#') {
            continue;
        }
        let partition = if mount == "/" {
            Some(ids.rootfs)
        } else if Some(mount) == volume_mount {
            ids.boot_volume
        } else {
            None
        };
        let (Some(partition), Some((tag, value))) = (partition, source.split_once('=')) else {
            continue;
        };
        let want = match tag {
            "PARTUUID" => partition.to_string(),
            "UUID" if mount == "/" => ext4_uuid.hyphenated().to_string(),
            _ => continue,
        };
        if !value.trim_matches('"').eq_ignore_ascii_case(&want) {
            return Err(format!(
                "its /etc/fstab mounts {mount} from {source}, and on this disk that is \
                 {tag}={want}"
            ));
        }
    }
    Ok(())
}

/// Check the seed partition of a build's image, and describe it.
///
/// It is found by its PARTUUID in `ids`. It has to have the label (a GPT) or the type (an
/// MBR) that the board and `boot2deb seed` find it by, and its fixed length. Its volume has
/// to be FAT12, scan clean, and have the `B2D-SEED` label and a `seed.txt`.
///
/// # Errors
///
/// [`EngineError::ImageVerifyTable`] when the table has no such partition, and
/// [`EngineError::ImageFileInvalid`] naming what is wrong with it.
pub fn check_seed(
    image: &RawImage,
    table: &DiskTable,
    ids: &PartUuids,
) -> Result<String, EngineError> {
    use ferrosys::fat::{FatType, OpenOptions, Reader};
    let part = table.by_partuuid(image, &ids.seed)?;
    let findable = match table.kind {
        PartitionTable::Gpt => part.name == SEED_PARTLABEL,
        PartitionTable::Mbr => part.part_type == PartType::Mbr(table::MBR_SEED_TYPE),
    };
    if !findable {
        return Err(image.invalid(format!(
            "partition {} is the seed, but its label {:?} and type {} are not what the board \
             finds it by",
            part.index, part.name, part.part_type
        )));
    }
    if part.bytes != SEED_PARTITION_BYTES {
        return Err(image.invalid(format!(
            "the seed partition is {} bytes, not {SEED_PARTITION_BYTES}",
            part.bytes
        )));
    }
    let bad = |detail: String| image.invalid(format!("the seed partition {detail}"));
    let options = OpenOptions::new().base(part.start).len(part.bytes);
    let mut reader = Reader::open_with(image.handle()?, &options)
        .map_err(|e| bad(format!("does not open as FAT: {e}")))?;
    let fat_type = reader.layout().fat_type;
    if fat_type != FatType::Fat12 {
        return Err(bad(format!("is {fat_type:?}, not FAT12")));
    }
    let scan = reader.scan();
    if !scan.is_clean() {
        return Err(bad(format!(
            "does not scan clean:\n{}",
            scan.to_report().to_table()
        )));
    }
    let label = reader
        .volume_label()
        .map_err(|e| bad(format!("has an unreadable volume label: {e}")))?
        .map(|l| String::from_utf8_lossy(&l).trim_end().to_string())
        .unwrap_or_default();
    if label != SEED_LABEL {
        return Err(bad(format!(
            "has the volume label {label:?}, not {SEED_LABEL:?}"
        )));
    }
    match reader.lookup(format!("/{SEED_FILE}").as_bytes()) {
        Ok(node) if !node.is_dir() => {}
        _ => return Err(bad(format!("contains no {SEED_FILE}"))),
    }
    Ok(format!(
        "entry {}, FAT12 labeled {SEED_LABEL}, scans clean, contains {SEED_FILE}",
        part.index
    ))
}

/// Check the ChromeOS kernel slots of a `depthcharge` image, and describe them. `None` for
/// a boot method that has none.
///
/// Each slot is found by the GUID `identity` gives it. Its place, type and attributes have
/// to be the ones the geometry gives it, since the firmware selects a slot by them. The
/// first slot has to contain a kernel whose signatures verify and whose command line roots
/// on this image. Each spare slot has to be empty, so the first upgrade has something to
/// fall back to.
///
/// # Errors
///
/// - [`EngineError::ImageVerifyTable`] when a slot is missing from the table.
/// - [`EngineError::KpartInvalid`] when the kernel is not one this image can boot.
/// - [`EngineError::ImageFileInvalid`] naming anything else that is wrong.
pub fn check_kernel_slots(
    image: &RawImage,
    table: &DiskTable,
    ib: ImageBuild,
    identity: &ImageIdentity,
) -> Result<Option<String>, EngineError> {
    let region = geometry::BootRegion::resolve(&ib.build.boot, bootvol::volume(ib)?)?;
    let geometry::BootGeometry::Kpart { slots } = &region.boot else {
        return Ok(None);
    };
    for (i, (slot, guid)) in slots.iter().zip(identity.kpart_guids).enumerate() {
        let id = PartUuid::Gpt(guid);
        let part = table.by_partuuid(image, &id)?;
        let bad = |detail: String| {
            image.invalid(format!(
                "partition {} is kernel slot {}, and it {detail}",
                part.index,
                i + 1
            ))
        };
        if part.part_type != PartType::Gpt(Uuid::from_u128(KERNEL_TYPE_GUID)) {
            return Err(bad(format!(
                "has type {}, not a ChromeOS kernel's",
                part.part_type
            )));
        }
        let bytes = slot.length_lba * SECTOR;
        if (part.start, part.bytes) != (slot.offset, bytes) {
            return Err(bad(format!(
                "is {} bytes at {}, not {bytes} at {}",
                part.bytes, part.start, slot.offset
            )));
        }
        let flags = table
            .entries
            .iter()
            .find(|e| e.partuuid == id.to_string())
            .map(|e| e.flags);
        if flags != Some(slot.flags) {
            return Err(bad(format!(
                "has the attributes {:#018x}, not {:#018x}",
                flags.unwrap_or_default(),
                slot.flags
            )));
        }
        let content = image.bytes_at(part.start, part.bytes, "a kernel slot")?;
        if i == 0 {
            depthcharge::verify_kpart_bytes(&content, identity.rootfs_partuuid)?;
            KernelPartition::parse(content).map_err(|e| bad(format!("does not verify: {e}")))?;
        } else if content.iter().any(|&b| b != 0) {
            return Err(bad("is a spare one that is not empty".into()));
        }
    }
    Ok(Some(format!(
        "slot 1 of {} contains a signed kernel that roots on PARTUUID={}",
        slots.len(),
        identity.rootfs_partuuid.hyphenated()
    )))
}

/// Decompress `artifact` into `out`, seeking past every all-zero chunk rather than
/// writing it. An image is mostly unallocated filesystem, so the file stays sparse and
/// the write stays proportional to the data. `scratch` is the directory `out` was made in,
/// which a failed write is reported against.
fn decompress_sparse(artifact: &Path, out: &mut File, scratch: &Path) -> Result<(), EngineError> {
    use std::io::Write;
    let mut decoder = crate::press::write::open_decoded(artifact)?;
    let mut buf = vec![0u8; 1 << 20];
    let mut len: u64 = 0;
    loop {
        let n = decoder
            .read(&mut buf)
            .map_err(|s| EngineError::io(artifact, s))?;
        if n == 0 {
            break;
        }
        if buf[..n].iter().all(|&b| b == 0) {
            out.seek(SeekFrom::Current(n as i64))
                .map_err(|s| EngineError::io(scratch, s))?;
        } else {
            out.write_all(&buf[..n])
                .map_err(|s| EngineError::io(scratch, s))?;
        }
        len += n as u64;
    }
    // A trailing run of zeros was seeked over, not written, so the length is set.
    out.set_len(len).map_err(|s| EngineError::io(scratch, s))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A compressed artifact reads back whole, and its decompressed copy has no name in
    /// the scratch directory, so a killed run leaves nothing there to clean up.
    #[test]
    fn a_decompressed_image_leaves_no_file_in_the_scratch_directory() {
        use std::io::Write;
        let artifacts = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let mut raw = vec![0u8; 3 << 20];
        raw[..4].copy_from_slice(b"head");
        raw[(2 << 20)..(2 << 20) + 4].copy_from_slice(b"tail");
        let path = artifacts.path().join("small.img.gz");
        let mut encoder = flate2::write::GzEncoder::new(
            File::create(&path).unwrap(),
            flate2::Compression::fast(),
        );
        encoder.write_all(&raw).unwrap();
        encoder.finish().unwrap();

        let image = RawImage::open(&path, scratch.path()).unwrap();
        assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 0);
        assert_eq!(image.len(), raw.len() as u64);
        assert_eq!(
            image.sha256_at(0, image.len()).unwrap(),
            crate::blobs::sha256_hex(&raw)
        );
    }

    /// The reader, against a real shipped artifact: the filesystem fills its partition,
    /// and the free-block count is a plausible fraction of it.
    ///
    /// `#[ignore]` because it needs a built image, which a plain `cargo test` has no
    /// business producing. Run it with an artifact of a GPT image and the build point's
    /// root PARTUUID:
    /// `IMAGE=build/<recipe>/artifacts/<stem>.img.xz PARTUUID=<uuid> cargo test -- --ignored`.
    #[test]
    #[ignore = "needs a built image artifact; set IMAGE=<path> PARTUUID=<uuid>"]
    fn the_superblock_reader_agrees_with_a_shipped_artifact() {
        let (Some(image), Some(guid)) = (std::env::var_os("IMAGE"), std::env::var("PARTUUID").ok())
        else {
            panic!("set IMAGE=<path to a built .img/.img.xz> and PARTUUID=<root partuuid>");
        };
        let scratch = tempfile::tempdir().unwrap();
        let image = RawImage::open(Path::new(&image), scratch.path()).unwrap();
        let table = read_table(&image).unwrap();
        assert_eq!(table.backup, Some(Ok(())));
        let part = table
            .by_partuuid(&image, &PartUuid::Gpt(Uuid::parse_str(&guid).unwrap()))
            .unwrap();
        assert!(part.part_type.is_linux_fs());
        let sb = superblock(&image, &part).unwrap();
        assert_eq!(sb.bytes(), Some(part.bytes));
        assert!(sb.free_blocks > 0 && sb.free_blocks < sb.blocks);
    }

    /// The type GUIDs are the specification's, written the way the table reader
    /// renders them.
    #[test]
    fn the_type_guids_are_the_specifications() {
        assert_eq!(
            LINUX_FS_TYPE,
            Uuid::parse_str("0fc63daf-8483-4772-8e79-3d69d8477de4").unwrap()
        );
        assert_eq!(
            EFI_SYSTEM_TYPE,
            Uuid::parse_str("c12a7328-f81f-11d2-ba4b-00a0c93ec93b").unwrap()
        );
        assert_eq!(gpt::partition_types::EFI.guid, EFI_SYSTEM_TYPE);
    }

    /// A raw image too short for the region asked of it is an error before any read, and
    /// a partition whose entry runs past the image is refused, not read.
    #[test]
    fn every_read_is_held_to_the_images_end() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("small.img");
        std::fs::write(&path, vec![0u8; 4096]).unwrap();
        let image = RawImage::open(&path, dir.path()).unwrap();
        assert!(image.sha256_at(0, 4096).is_ok());
        assert!(image.sha256_at(4000, 97).is_err());
        assert!(image.sha256_at(u64::MAX, 2).is_err());
        let table = DiskTable {
            kind: PartitionTable::Gpt,
            entries: vec![TableEntry {
                index: 1,
                name: "rootfs".into(),
                first_lba: 4,
                last_lba: 1 << 40,
                part_type: LINUX_FS_TYPE.hyphenated().to_string(),
                partuuid: Uuid::from_bytes([7; 16]).hyphenated().to_string(),
                flags: 0,
            }],
            backup: Some(Ok(())),
        };
        let err = table
            .by_partuuid(&image, &PartUuid::Gpt(Uuid::from_bytes([7; 16])))
            .unwrap_err()
            .to_string();
        assert!(err.contains("past the image's end"), "{err}");
        assert!(table
            .by_partuuid(&image, &PartUuid::Gpt(Uuid::from_bytes([8; 16])))
            .is_err());
    }

    /// A bootable Linux partition at byte `start`, `bytes` long.
    fn linux_partition(start: u64, bytes: u64) -> Partition {
        Partition {
            index: 1,
            name: "x".into(),
            start,
            bytes,
            part_type: PartType::Gpt(LINUX_FS_TYPE),
            bootable: true,
        }
    }

    /// A partition holding no ext4 filesystem is an error naming the partition, and so is
    /// one too short to hold a superblock.
    #[test]
    fn a_partition_without_ext4_is_an_error_naming_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.img");
        std::fs::write(&path, vec![0u8; 8192]).unwrap();
        let image = RawImage::open(&path, dir.path()).unwrap();
        for bytes in [1024, 8192] {
            let err = superblock(&image, &linux_partition(0, bytes))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("partition 1 does not open as an ext4"),
                "{err}"
            );
        }
    }

    /// The superblock is read at the partition's own offset, and its numbers are the ones
    /// the formatter wrote. A filesystem longer than its partition is refused, which is
    /// the image that will not mount, and so is a superblock whose checksum fails.
    #[test]
    fn a_superblock_is_read_from_the_filesystem_in_its_partition() {
        const START: u64 = 1 << 20;
        const BYTES: u64 = 64 << 20;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("disk.img");
        let mut fs = std::io::Cursor::new(Vec::new());
        ext::FormatPlan::new(
            Vec::<ferrosys::SourceEntry>::new(),
            BYTES,
            ext::FormatOptions::new(
                [7; 16],
                ferrosys::Timestamp::from_secs(1_700_000_000),
                [9; 16],
            ),
        )
        .unwrap()
        .write_to(&mut fs)
        .unwrap();
        let mut disk = vec![0u8; START as usize];
        disk.extend(fs.into_inner());
        std::fs::write(&path, disk).unwrap();

        let image = RawImage::open(&path, dir.path()).unwrap();
        let sb = superblock(&image, &linux_partition(START, BYTES)).unwrap();
        assert_eq!(sb.block_size, 4096);
        assert_eq!(sb.bytes(), Some(BYTES));
        assert!(sb.free_blocks > 0 && sb.free_blocks < sb.blocks);

        assert!(superblock(&image, &linux_partition(START, BYTES - 4096)).is_err());
        assert!(superblock(&image, &linux_partition(0, BYTES)).is_err());

        // A byte of the volume label, which nothing but the checksum covers.
        let file = File::options().write(true).open(&path).unwrap();
        file.write_all_at(&[0xff], START + 1024 + 0x78).unwrap();
        assert!(superblock(&image, &linux_partition(START, BYTES)).is_err());
    }

    /// An MBR entry reads back with its type byte, its active status as the bootable
    /// flag, and the PARTUUID the kernel derives, and its type passes the Linux check.
    #[test]
    fn an_mbr_entry_reads_back_by_its_partuuid() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mbr.img");
        std::fs::write(&path, vec![0u8; 1 << 20]).unwrap();
        let image = RawImage::open(&path, dir.path()).unwrap();
        let entry = |index: u32, part_type: &str, flags| TableEntry {
            index,
            name: String::new(),
            first_lba: u64::from(index) * 100,
            last_lba: u64::from(index) * 100 + 49,
            part_type: part_type.into(),
            partuuid: PartUuid::Mbr {
                signature: 0xfeed_beef,
                entry: index,
            }
            .to_string(),
            flags,
        };
        let table = DiskTable {
            kind: PartitionTable::Mbr,
            entries: vec![entry(1, "0x0c", 0x80), entry(3, "0x83", 0)],
            backup: None,
        };
        let at = |entry| PartUuid::Mbr {
            signature: 0xfeed_beef,
            entry,
        };
        let volume = table.by_partuuid(&image, &at(1)).unwrap();
        assert_eq!(volume.part_type, PartType::Mbr(0x0c));
        assert!(volume.bootable);
        let rootfs = table.by_partuuid(&image, &at(3)).unwrap();
        assert!(rootfs.part_type.is_linux_fs());
        assert!(!rootfs.bootable);
        assert_eq!((rootfs.start, rootfs.bytes), (300 * 512, 50 * 512));
        assert!(table.by_partuuid(&image, &at(2)).is_err());
    }

    /// Root and the boot volume are compared by the identifiers the disk has. A comment, an
    /// entry for another mount point, and a source in another form are not.
    #[test]
    fn an_fstab_is_compared_by_the_identifiers_it_states() {
        let mbr = |entry| PartUuid::Mbr {
            signature: 0xfeed_beef,
            entry,
        };
        let ids = PartUuids {
            seed: mbr(2),
            boot_volume: Some(mbr(1)),
            rootfs: mbr(3),
        };
        let fs = Uuid::from_bytes([0xab; 16]);
        let check = |text: &str| check_fstab(text, &ids, fs, Some("/boot/firmware"));
        for good in [
            "# PARTUUID=0-1 / ext4\n\nPARTUUID=FEEDBEEF-03\t/\text4 defaults 0 1\n\
             PARTUUID=feedbeef-01 /boot/firmware vfat nofail 0 2\n\
             PARTUUID=00000000-09 /srv ext4 nofail 0 2\n",
            "UUID=\"abababab-abab-abab-abab-abababababab\" / ext4 defaults 0 1\n",
            "/dev/mmcblk0p3 / ext4 defaults 0 1\nLABEL=BOOT /boot/firmware vfat nofail 0 2\n",
        ] {
            assert_eq!(check(good), Ok(()), "{good}");
        }
        for bad in [
            "PARTUUID=feedbeef-02 / ext4 defaults 0 1\n",
            "UUID=00000000-0000-0000-0000-000000000000 / ext4 defaults 0 1\n",
            "PARTUUID=feedbeef-03 / ext4 defaults 0 1\n\
             PARTUUID=deadbeef-01 /boot/firmware vfat nofail 0 2\n",
        ] {
            assert!(check(bad).is_err(), "{bad}");
        }
    }

    /// The seed check passes the volume a build writes, under either table, and refuses one
    /// the board would not find or could not read.
    #[test]
    fn the_seed_check_reads_what_the_board_finds() {
        use crate::press::seed::{partition_image, SeedKeys};
        const START: u64 = 1 << 20;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seed.img");
        let seed = partition_image(&SeedKeys::default(), 7, 1_700_000_000, 2048).unwrap();
        let check = |volume: &[u8], gpt: bool, name: &str, part_type: &str| {
            let mut disk = vec![0u8; START as usize];
            disk.extend_from_slice(volume);
            std::fs::write(&path, disk).unwrap();
            let image = RawImage::open(&path, dir.path()).unwrap();
            let id = if gpt {
                PartUuid::Gpt(Uuid::from_bytes([5; 16]))
            } else {
                PartUuid::Mbr {
                    signature: 1,
                    entry: 2,
                }
            };
            let table = DiskTable {
                kind: if gpt {
                    PartitionTable::Gpt
                } else {
                    PartitionTable::Mbr
                },
                entries: vec![TableEntry {
                    index: 2,
                    name: name.into(),
                    first_lba: START / SECTOR,
                    last_lba: (START + volume.len() as u64) / SECTOR - 1,
                    part_type: part_type.into(),
                    partuuid: id.to_string(),
                    flags: 0,
                }],
                backup: None,
            };
            let ids = PartUuids {
                seed: id,
                boot_volume: None,
                rootfs: id,
            };
            check_seed(&image, &table, &ids).map_err(|e| e.to_string())
        };
        let basic = gpt::partition_types::BASIC.guid.hyphenated().to_string();
        assert!(check(&seed, true, SEED_PARTLABEL, &basic).is_ok());
        assert!(check(&seed, false, "", "0x01").is_ok());

        let refused = |result: Result<String, String>, why: &str| {
            let err = result.unwrap_err();
            assert!(err.contains(why), "{err}");
        };
        refused(check(&seed, true, "seed", &basic), "finds it by");
        refused(check(&seed, false, "", "0x0c"), "finds it by");
        refused(
            check(&seed[..seed.len() / 2], true, SEED_PARTLABEL, &basic),
            "bytes, not",
        );
        refused(
            check(&vec![0; seed.len()], true, SEED_PARTLABEL, &basic),
            "does not open as FAT",
        );
        let mut renamed = seed.clone();
        while let Some(at) = renamed.windows(8).position(|w| w == SEED_LABEL.as_bytes()) {
            renamed[at..at + 8].copy_from_slice(b"OTHER   ");
        }
        refused(
            check(&renamed, true, SEED_PARTLABEL, &basic),
            "volume label",
        );
    }
}
