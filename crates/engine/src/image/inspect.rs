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
use super::{bootvol, mbr, table, PartUuid};
use crate::error::EngineError;
use crate::press::verify::TableEntry;
use boot2deb_core::model::{BootVolume, ImageBuild, PartitionTable};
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
            decompress_sparse(artifact, &mut temp)?;
            temp.rewind().map_err(|s| EngineError::io(scratch, s))?;
            temp
        };
        let len = file
            .metadata()
            .map_err(|s| EngineError::io(artifact, s))?
            .len();
        Ok(Self {
            file,
            len,
            artifact: artifact.to_path_buf(),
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
        Ok(crate::blobs::hex(&hasher.finalize()))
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

/// Decompress `artifact` into `out`, seeking past every all-zero chunk rather than
/// writing it. An image is mostly unallocated filesystem, so the file stays sparse and
/// the write stays proportional to the data.
fn decompress_sparse(artifact: &Path, out: &mut File) -> Result<(), EngineError> {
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
                .map_err(|s| EngineError::io(artifact, s))?;
        } else {
            out.write_all(&buf[..n])
                .map_err(|s| EngineError::io(artifact, s))?;
        }
        len += n as u64;
    }
    // A trailing run of zeros was seeked over, not written, so the length is set.
    out.set_len(len).map_err(|s| EngineError::io(artifact, s))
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
}
