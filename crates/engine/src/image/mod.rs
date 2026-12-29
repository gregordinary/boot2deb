//! The image node — unprivileged image assembly with no loop mount, no `dd`,
//! and no `sudo`.
//!
//! It takes a rootfs tarball plus the boot method's payload and writes a bootable disk
//! image with no `sudo`, no loop device, and no mount:
//!
//! - The ext4 filesystem is formatted in-process by the pure-Rust `ferrosys` formatter,
//!   straight from the rootfs tar (the `ext4` submodule). Under the `efi` loader the
//!   tree's `/boot/efi/` subtree is formatted into a FAT32 EFI system partition instead.
//!   Under `rpi-firmware` its `/boot/firmware/` subtree becomes the GPU firmware's boot
//!   volume (the `bootvol` submodule).
//! - The partition table is written in Rust: a GPT (`gpt`), or the MBR a Raspberry Pi
//!   boot ROM reads (`mbr`).
//! - Each filesystem, and the boot payload, is written at its own place in the image.
//! - The result is compressed with pure-Rust encoders, `.xz` via `lzma-rust2` and `.gz`
//!   via `flate2` ([`ImageCompression`]).
//!
//! All byte/LBA arithmetic is resolved and validated up front by the `geometry`
//! submodule.
//!
//! **Where the boot payload comes from is the boot method's business.** Under
//! `rockchip-rkbin` it is two blobs the u-boot stage compiled, written into a raw gap
//! outside any partition. Under `depthcharge` it is one vboot-signed kernel FIT that
//! `depthchargectl` built *inside the rootfs*. This node reads that back out of the
//! tarball and places it in a ChromeOS kernel partition (the `depthcharge` submodule).
//! Under `rpi-firmware` there is no payload outside the partitions: the GPU firmware
//! and everything it loads are files on the boot volume.
//!
//! Two layouts, selected by the resolved [`Layout`]:
//!
//! - **Combined** — one image, boot payload and rootfs on a single medium.
//! - **Split** — a bootloader-only image for the boot medium (eMMC/SPI), plus a
//!   bootloader-agnostic rootfs image for a separate disk. Mainline u-boot's
//!   distro-boot discovers the rootfs at runtime, so both share one rootfs build.
//!   Only `rockchip-rkbin` has a bootloader to split off, and resolution rejects the
//!   combination for any method that does not.

mod bootvol;
mod depthcharge;
mod ext4;
pub mod files;
pub(crate) mod geometry;
pub(crate) mod gpt;
mod gptread;
pub mod inspect;
mod mbr;
pub(crate) mod region;
pub(crate) mod table;

pub(crate) use bootvol::fat_time;
pub use ext4::{check_rootfs_label, ROOTFS_FS_KIND};
pub use table::{PartType, PartUuid, PartUuids, TableEntry};

use crate::blobs::{copy_hashed, CopyError, HashWriter};
use crate::error::EngineError;
use crate::event::{EventSink, Step};
use crate::press::additions::TreeAdditions;
use crate::press::identity::{PressIdentity, TreeRekey};
use crate::press::output::{Access, OutputFile};
use boot2deb_core::files::FileManifest;
use boot2deb_core::inventory::{role, DiskDigest, Stage};
use boot2deb_core::model::{Layout, ResolvedBoot, MAX_KPART_SLOTS};
use boot2deb_core::press::ArtifactRole;
use boot2deb_core::provenance::FilesystemProvenance;
use boot2deb_core::size::{parse_image_size, ImageSize};
use boot2deb_core::{ImageBuild, ResolvedBuild};
use geometry::{BootGeometry, Geometry};
use lzma_rust2::{XzOptions, XzWriterMt};
use region::Region;
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::fs::File;
use std::io::{Read, Write};
use std::num::NonZeroU64;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::Arc;
use uuid::Uuid;

/// `.xz` compression preset. Level 6 is the `xz(1)` default — a balanced size/time
/// point; `lzma-rust2` matches liblzma from level 4 up.
const XZ_PRESET: u32 = 6;

/// `.gz` compression level. 6 is the `gzip(1)` default, chosen for the same
/// size/time balance as [`XZ_PRESET`].
const GZ_LEVEL: u32 = 6;

/// A container a finished image is compressed into.
///
/// The two are not interchangeable, and each has a distinct reason to exist. `.xz`
/// is the smallest, and is what an operator pipes through `xzcat` into `dd`. `.gz`
/// exists because **u-boot has no xz decompressor**, since its `gzwrite` command reads
/// gzip only. An image meant to be written to a disk by the bootloader itself
/// therefore has to be in that container.
///
/// Size and speed run in opposite directions: `.xz` is the smaller and the slower
/// to produce, `.gz` the larger and the faster.
///
/// [`ImageOptions::compress`] is an ordered preference, not a set: the first
/// format a build asks for is the one the finished-build hint points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageCompression {
    /// `.xz`, via the pure-Rust multithreaded `lzma-rust2` encoder. The default,
    /// and the smaller artifact.
    Xz,
    /// `.gz`, via the pure-Rust `miniz_oxide` backend of `flate2`. Single-threaded
    /// (the format has no parallel container the way `.xz` blocks do), and a worse
    /// ratio than `.xz` — its reason to exist is that u-boot can read it.
    Gz,
}

impl ImageCompression {
    /// The suffix appended to the raw `<stem>.img`, without the dot.
    pub fn extension(self) -> &'static str {
        match self {
            ImageCompression::Xz => "xz",
            ImageCompression::Gz => "gz",
        }
    }

    /// The host command that streams this container back to raw bytes on stdout,
    /// for the `dd` pipe in a finished build's hint.
    pub fn decompressor(self) -> &'static str {
        match self {
            ImageCompression::Xz => "xzcat",
            ImageCompression::Gz => "zcat",
        }
    }
}

impl std::str::FromStr for ImageCompression {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "xz" => Ok(ImageCompression::Xz),
            "gz" | "gzip" => Ok(ImageCompression::Gz),
            other => Err(format!(
                "unknown image compression `{other}` (want xz or gz)"
            )),
        }
    }
}

impl std::fmt::Display for ImageCompression {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.extension())
    }
}

/// One compressed artifact, and the raw image it came from.
///
/// A build can ask for more than one container, so this states its `source`
/// rather than relying on position. With two formats there is no longer one
/// compressed file per raw image to pair index-wise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompressedImage {
    /// The raw image this was compressed from — one of [`ImageOutput::images`].
    pub source: PathBuf,
    /// The compressed file on disk.
    pub path: PathBuf,
    /// Which container [`path`](Self::path) is in.
    pub format: ImageCompression,
    /// The compressed file's length in bytes.
    pub bytes: u64,
    /// The compressed file's lowercase-hex sha256, taken as it was written.
    pub sha256: String,
}

/// Per-block size for the multithreaded `.xz` encoder. Blocks are the unit of
/// parallelism (one worker per block) and of the seekable index, so an
/// image-sized input splits into many blocks across cores. 32 MiB comfortably
/// exceeds the preset-6 dictionary (8 MiB), so the ratio hit from blocking is
/// negligible while a multi-GiB image still parallelizes well.
const XZ_BLOCK_SIZE: u64 = 32 * 1024 * 1024;

/// Where the image step's progress stands once the raw images are written. Compression
/// has the rest, being most of the step's time.
const COMPRESS_FROM: u8 = 20;

/// Where it stands once every container is written.
const COMPRESS_TO: u8 = 99;

/// The fewest percentage points between two progress events of one compression, so a
/// build log gains about fifteen lines rather than one per percent.
const PROGRESS_STRIDE: u8 = 5;

/// How often a running compression looks at how far it has got.
const PROGRESS_POLL: std::time::Duration = std::time::Duration::from_millis(500);

/// The part of the image step's `0..=100` that one container's compression covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProgressShare {
    /// The step's percentage when the compression starts.
    from: u8,
    /// Its percentage when the container is written.
    to: u8,
}

impl ProgressShare {
    /// The share of container `index` out of `count`, each an equal part of
    /// [`COMPRESS_FROM`] to [`COMPRESS_TO`].
    fn of_compression(index: usize, count: usize) -> Self {
        let span = usize::from(COMPRESS_TO - COMPRESS_FROM);
        let at = |i: usize| COMPRESS_FROM + (span * i / count.max(1)) as u8;
        Self {
            from: at(index),
            to: at(index + 1),
        }
    }

    /// The step's percentage once `done` of `total` bytes are compressed.
    fn at(self, done: u64, total: u64) -> u8 {
        if total == 0 {
            return self.to;
        }
        let span = u128::from(self.to - self.from);
        self.from + (span * u128::from(done.min(total)) / u128::from(total)) as u8
    }
}

/// Where the image's boot payload comes from, per boot method.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootPayload {
    /// `rockchip-rkbin`: the two raw-gap payloads the u-boot stage compiled
    /// ([`UbootArtifacts`](crate::build::uboot::UbootArtifacts)).
    RockchipRkbin {
        /// `idbloader.img`.
        idbloader: PathBuf,
        /// `u-boot.itb`.
        uboot_itb: PathBuf,
    },
    /// `depthcharge`: the signed kernel FIT, which contains no path because it is not
    /// produced by a compile stage at all. `depthchargectl` built it *inside the
    /// rootfs*, so the image node reads it out of the rootfs tarball (see the
    /// `depthcharge` submodule for why that is the right place for it to be built).
    Depthcharge,
    /// `rpi-firmware`: nothing outside the partitions. The GPU firmware, and the kernel
    /// it loads, are files in the rootfs tree under the boot volume's mount point.
    RpiFirmware,
}

/// What an image of the boot method `boot` takes from the stages before it, beside the
/// rootfs tarball.
///
/// `published` finds one file by the stage that published it and its role in the artifact
/// inventory ([`role`]). The build and the press both ask here, so
/// a new boot method is one decision.
///
/// # Errors
///
/// What `published` returns for a file it cannot give.
pub fn image_inputs<E>(
    boot: &ResolvedBoot,
    mut published: impl FnMut(Stage, &str) -> Result<PathBuf, E>,
) -> Result<BootPayload, E> {
    Ok(match boot {
        ResolvedBoot::RockchipRkbin(_) => BootPayload::RockchipRkbin {
            idbloader: published(Stage::Uboot, role::IDBLOADER)?,
            uboot_itb: published(Stage::Uboot, role::UBOOT_ITB)?,
        },
        ResolvedBoot::Depthcharge(_) => BootPayload::Depthcharge,
        ResolvedBoot::RpiFirmware(_) => BootPayload::RpiFirmware,
    })
}

/// Filesystem inputs for the image node.
pub struct ImageOptions<'a> {
    /// Rootfs as a `tar` archive — the artifact of the rootfs backend, staged
    /// and formatted by the `ext4` submodule. It contains `./dev/` and nothing under
    /// it. The export filters the tree's `/dev` contents out, because the kernel
    /// mounts devtmpfs over the mount point at boot. Under `depthcharge` it also
    /// contains the signed kernel partition image.
    pub rootfs_tar: &'a Path,
    /// The boot payload to place, per the resolved boot method ([`image_inputs`]).
    pub boot: &'a BootPayload,
    /// Directory the finished image(s) are written to.
    pub out_dir: &'a Path,
    /// The build point's
    /// [artifact stem](boot2deb_core::buildpoint::BuildPoint::artifact_stem) — the
    /// finished images are `<stem>.img`, `<stem>-boot.img`, `<stem>-rootfs.img`. It is
    /// named for the point rather than the board. A board has several recipes, and
    /// only one of their images can have a given file name.
    pub stem: &'a str,
    /// ext4 volume label and GPT partition name, e.g. `rootfs`
    /// ([`check_rootfs_label`] says what it can be).
    pub rootfs_label: &'a str,
    /// The image's deterministic on-disk identifiers ([`ImageIdentity`]).
    pub identity: ImageIdentity,
    /// Containers to emit alongside each raw image, in preference order — the
    /// first is what the finished-build hint points an operator at. Empty leaves
    /// the raw `.img` as the only output.
    ///
    /// Ordered rather than a set because the two formats serve different
    /// consumers: see [`ImageCompression`].
    pub compress: &'a [ImageCompression],
    /// Publish the raw `.img` beside its containers. The default is `false`. With
    /// compression on, the raw image is derivable from any of its containers. It then
    /// never gets a name, and its space is freed as the run ends. Ignored when
    /// [`compress`](Self::compress) is empty.
    pub keep_raw: bool,
    /// Upper bound on the `.xz` encoder's worker pool — the build's
    /// [`jobs`](crate::build::BuildEnv::jobs). `None` uses the host's available
    /// parallelism.
    ///
    /// Compression is the one image-node step with real concurrency, so `--jobs N`
    /// has to reach it. A flag that bounds the compile and then fans the encode
    /// across every core does not mean what it says on a shared machine.
    pub jobs: Option<usize>,
}

/// The image's on-disk identifiers, all derived from one lock-stable seed rather
/// than drawn from `/dev/urandom`. A rebuild from the same lock therefore reproduces
/// them, which is the reproducibility contract, while distinct recipes (or devices)
/// still get distinct values.
///
/// Every medium written from one build has the same values. A press can give one
/// medium identifiers of its own ([`fresh`](Self::fresh), [`PressIdentity::Fresh`]).
///
/// It is computed **once, by the caller**, and shared by the rootfs and image nodes.
/// Under `depthcharge` the rootfs's own `/etc/fstab` has to name the partition the
/// signed kernel will root on. That makes the rootfs PARTUUID an input to the rootfs,
/// not an output of the partition table. It is the one identifier that must be known
/// before the filesystem that references it exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageIdentity {
    /// The ext4 superblock UUID of the rootfs filesystem.
    pub ext4_uuid: Uuid,
    /// The GPT header's disk GUID.
    pub disk_guid: Uuid,
    /// The rootfs partition's GUID — its **PARTUUID**.
    pub rootfs_partuuid: Uuid,
    /// The seed partition's GUID under a GPT. The seed FAT's volume serial comes off
    /// the partition's PARTUUID ([`PartUuid::volume_id`]), so the volume needs no
    /// identity source of its own. A rewrite that reads the table back reproduces the
    /// same serial.
    pub seed_partuuid: Uuid,
    /// The boot volume's GUID under a GPT, its **PARTUUID**, which the rootfs's
    /// `/etc/fstab` mounts it by. Its FAT serial comes off the PARTUUID, as the seed's
    /// does. Unused under an image with no boot volume.
    pub boot_volume_partuuid: Uuid,
    /// The ChromeOS kernel slots' partition GUIDs, in on-disk order. Unused under a
    /// boot method that writes no kernel partition.
    ///
    /// **Distinct per slot, and that is essential.** depthcharge substitutes the
    /// booted slot's PARTUUID into `kern_guid=` on the kernel command line. That is
    /// how the running system knows *which* slot it came up from. It is therefore how
    /// it knows which slot to overwrite on the next kernel upgrade. Two slots sharing a
    /// GUID would make that answer ambiguous, and the upgrade could overwrite the
    /// kernel it is running.
    pub kpart_guids: [Uuid; MAX_KPART_SLOTS as usize],
}

impl ImageIdentity {
    /// Derive every identifier from a lock-stable `seed` and the `device`.
    ///
    /// `seed` identifies the build point (the recipe), so two images of the same
    /// recipe reproduce each other. Two different recipes, `asus-c201/forky` and
    /// `asus-c201/trixie` say, never collide on a PARTUUID. A collision would make two
    /// cards indistinguishable to a kernel that has both in front of it.
    pub fn derive(seed: &str, device: &str) -> Self {
        ImageIdentity {
            ext4_uuid: derive_uuid(seed, device, "ext4-rootfs"),
            disk_guid: derive_uuid(seed, device, "gpt-disk"),
            rootfs_partuuid: derive_uuid(seed, device, "gpt-partition"),
            seed_partuuid: derive_uuid(seed, device, "gpt-seed-partition"),
            boot_volume_partuuid: derive_uuid(seed, device, "gpt-boot-volume-partition"),
            // A distinct domain per slot, so the slots never collide with each other
            // (see the field's own note on why that matters), while each stays a pure
            // function of the seed.
            kpart_guids: std::array::from_fn(|i| {
                derive_uuid(seed, device, &format!("gpt-kernel-partition-{i}"))
            }),
        }
    }

    /// Draw identifiers for one medium, shared with no other image of any recipe.
    ///
    /// They are derived exactly as [`derive`](Self::derive) derives them, from a seed
    /// read out of the kernel CSPRNG instead of from the recipe. Every guarantee that
    /// does not rest on the seed is preserved, the distinct kernel-slot GUIDs among them.
    ///
    /// # Errors
    ///
    /// [`EngineError::Io`] when `/dev/urandom` cannot be read.
    pub fn fresh(device: &str) -> Result<Self, EngineError> {
        let mut seed = [0u8; 32];
        crate::secret::fill_random(&mut seed)?;
        Ok(Self::derive(&boot2deb_core::hex::encode(&seed), device))
    }

    /// The MBR disk signature, under an image whose boot method writes an MBR: the
    /// [`disk_guid`](Self::disk_guid)'s first four bytes that are not all zero. Every
    /// partition's PARTUUID begins with it ([`PartUuid::Mbr`]), so a fresh identity
    /// gives every partition a fresh PARTUUID.
    ///
    /// Never zero: a disk whose signature is zero has no PARTUUIDs a kernel can tell
    /// from another unsigned disk's.
    #[must_use]
    pub fn mbr_signature(&self) -> u32 {
        let (words, _) = self.disk_guid.as_bytes().as_chunks::<4>();
        words
            .iter()
            .map(|&word| u32::from_le_bytes(word))
            .find(|&signature| signature != 0)
            .unwrap_or(1)
    }
}

/// The image artifact(s) produced, per the resolved [`Layout`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageOutput {
    /// One whole-disk image with the bootloader in the raw gap.
    Combined {
        /// The `<stem>.img` file.
        image: PathBuf,
    },
    /// Separate bootloader and rootfs images for a two-medium install.
    Split {
        /// `<stem>-boot.img` — raw bootloader payloads for the boot medium.
        bootloader: PathBuf,
        /// `<stem>-rootfs.img` — GPT + rootfs partition, bootloader-agnostic.
        rootfs: PathBuf,
    },
}

impl ImageOutput {
    /// The raw image files, in a stable order — the inputs to compression, and the
    /// order a consumer walks them in. Each is given as the `source` of any
    /// [`CompressedImage`] made from it.
    pub fn images(&self) -> Vec<&Path> {
        match self {
            ImageOutput::Combined { image } => vec![image],
            ImageOutput::Split { bootloader, rootfs } => vec![bootloader, rootfs],
        }
    }
}

/// What [`build_image`] produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageArtifacts {
    /// The raw image(s), per layout. When [`raw_removed`](Self::raw_removed) is
    /// true these paths do not exist on disk: only their containers do.
    pub output: ImageOutput,
    /// The compressed artifacts — one per (raw image × requested container),
    /// grouped by image in [`ImageOutput::images`] order and, within an image, in
    /// the order the containers were requested. Empty when compression was off.
    pub compressed: Vec<CompressedImage>,
    /// Whether the raw image files were left unpublished, so a consumer knows only the
    /// compressed forms are there.
    pub raw_removed: bool,
    /// Each raw image's own length and sha256, in [`ImageOutput::images`] order, taken
    /// from the bytes its first container was compressed from. A consumer that decompresses a container
    /// checks what comes out against these. The check is then against the build's
    /// record, not against the bytes the consumer itself read.
    pub disks: Vec<(PathBuf, DiskDigest)>,
    /// The image node's earlier outputs this run removed, because it did not write them
    /// again. They are the containers the run's `--compress` did not ask for, and the
    /// images of the other layout. Left in place, each would read as current.
    pub retired: Vec<PathBuf>,
    /// The first-boot password this run drew and spliced into the image's account
    /// ([`ResolvedImage::user`](boot2deb_core::ResolvedImage::user)), unique per build.
    /// The caller writes it to the image's private credential document
    /// ([`boot2deb_core::credential`]) and to nothing else. `None` when the config
    /// supplies the password's hash: the build never sees that plaintext, and the image
    /// has no credential document.
    pub password: Option<String>,
    /// The checks the rootfs filesystem passed before it shipped, in the order they
    /// ran. Reported rather than re-probed by the caller. One of them is present only
    /// where the build host has `e2fsprogs`, so the record has to come from the
    /// node that actually ran it. Recorded in the provenance manifest's
    /// `[verification]`.
    pub rootfs_verified_with: Vec<String>,
    /// The on-disk contract the rootfs filesystem was formatted to, and the geometry
    /// that came out. Reported for the same reason as the checks above. The geometry is
    /// a function of the image's size as well as of the formatter's settings, so it
    /// cannot be computed without repeating the format. Recorded in the provenance
    /// manifest's `[filesystem]`.
    pub rootfs_filesystem: FilesystemProvenance,
    /// The rootfs file manifest, `<stem>.rootfs.uapi16`: every file the formatted rootfs
    /// contains, read back from the filesystem after the scan passed it ([`files`]). It
    /// contains the spliced `/etc/shadow`, so under a generated password it is as unique
    /// to this image as the image.
    pub files_manifest: PathBuf,
    /// The whole-disk size this build laid out, in bytes.
    ///
    /// Reported rather than re-parsed from the recipe, because under a fitted
    /// `image_size` the recipe does not contain it. The format decided how large the
    /// rootfs is, and the disk was sized around the answer. This node is therefore the
    /// only place the number exists. Recorded in the provenance manifest's `[image]`.
    pub image_bytes: u64,
}

/// What the rootfs says about the partitions this node will write for `ib` under
/// `identity`: their identifiers, and the rootfs partition's entry number.
///
/// The rootfs node takes these as inputs ([`crate::rootfs::RootfsOptions::partitions`])
/// because files in the tree name the partitions before they exist. They come from the
/// same geometry and identity [`build_image`] then writes, so the two cannot disagree.
///
/// # Errors
///
/// [`EngineError::ImageGeometry`] when the boot region does not resolve.
pub fn partitions(
    ib: ImageBuild,
    identity: &ImageIdentity,
) -> Result<crate::rootfs::Partitions, EngineError> {
    let region = geometry::BootRegion::resolve(&ib.build.boot, bootvol::volume(ib)?)?;
    let ids = table::part_uuids(&region, identity);
    Ok(crate::rootfs::Partitions {
        rootfs_partuuid: ids.rootfs,
        rootfs_fs_uuid: identity.ext4_uuid,
        rootfs_index: region.rootfs_index(),
        boot_volume: region
            .volume
            .zip(ids.boot_volume)
            .map(|(v, id)| (v.kind, id)),
    })
}

/// The PARTUUIDs this node gives the partitions of `ib`'s image under `identity`. They
/// are GUIDs under a GPT, and the disk signature with each entry's number under an MBR.
///
/// # Errors
///
/// [`EngineError::ImageGeometry`] when the boot region does not resolve.
pub fn part_uuids(ib: ImageBuild, identity: &ImageIdentity) -> Result<PartUuids, EngineError> {
    let region = geometry::BootRegion::resolve(&ib.build.boot, bootvol::volume(ib)?)?;
    Ok(table::part_uuids(&region, identity))
}

/// Make `disk` a sparse file of `total` bytes with `ib`'s partition table under `identity`
/// and nothing in the partitions, for a test of what reads one.
#[cfg(test)]
pub(crate) fn write_table_for_tests(
    disk: &Path,
    ib: ImageBuild,
    identity: &ImageIdentity,
    rootfs_label: &str,
    total: u64,
) {
    let file = std::fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(disk)
        .unwrap();
    file.set_len(total).unwrap();
    let volume = bootvol::volume(ib).unwrap();
    let geom = Geometry::resolve(&ib.build.boot, volume, total).unwrap();
    let image = ImageFile {
        file: &file,
        name: disk,
    };
    table::write(image, &geom, rootfs_label, identity).unwrap();
}

/// Validate the resolved build's image geometry (offsets, size, GPT/rootfs fit)
/// without writing anything. It is the cheap up-front check `build` runs right after
/// resolution, so a bad layout fails before any stage compiles.
///
/// A fitted `image_size` has no disk size to check. The rootfs decides it, and the
/// rootfs does not exist until several stages later. What *is* checkable now is the
/// slack spec and the head of the disk. That is where a mis-authored offset lives, and
/// the whole of what this check was ever catching for an authored size beyond the size
/// itself.
///
/// A u-boot deliverable has neither a size nor a rootfs, so only the boot region is
/// resolved. That is the whole of the disk it writes.
///
/// The boot volume's size is checked here too, where the image has one. It has to plan
/// as a conformant FAT32 volume, which only the formatter can say.
pub fn validate_geometry(build: &ResolvedBuild) -> Result<(), EngineError> {
    let Some(ib) = build.as_image() else {
        return geometry::BootRegion::resolve(&build.boot, None).map(|_| ());
    };
    let volume = bootvol::volume(ib)?;
    if let Some((kind, bytes)) = volume {
        bootvol::check_size(kind, bytes)?;
    }
    match parse_image_size(&ib.image.image_size)? {
        ImageSize::Fixed(total) => Geometry::resolve(&build.boot, volume, total).map(|_| ()),
        ImageSize::Fit(slack) => {
            geometry::fit_slack(&ib.image.image_size, slack)?;
            geometry::BootRegion::resolve(&build.boot, volume).map(|_| ())
        }
    }
}

/// Derive a deterministic, RFC-4122-shaped UUID for one image identifier from the
/// lock `seed`, the `device`, and a per-purpose `domain` tag.
///
/// The identifier is a function of the locked build, so a rebuild reproduces it
/// — no `/dev/urandom`. `domain` separates the ext4 UUID from the two GPT
/// GUIDs (a shared seed must not collapse them into one value); `device` keeps two
/// boards' images distinct. The 16-byte SHA-256 prefix is stamped with the
/// version-4/variant bits so the result is a well-formed UUID any tool accepts,
/// while remaining fully determined by the inputs.
fn derive_uuid(seed: &str, device: &str, domain: &str) -> Uuid {
    // NUL separators keep the fields unambiguous — no concatenation collision
    // between e.g. ("ab", "c") and ("a", "bc").
    let digest = Sha256::digest([domain, device, seed].join("\0"));
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    // `from_random_bytes` sets the version-4 + RFC-4122 variant nibbles; the input
    // is our hash, not randomness, so the UUID stays fully determined by the seed.
    uuid::Builder::from_random_bytes(bytes).into_uuid()
}

/// Assemble the disk image(s) for `build`, emitting the image step's
/// [`Event`](crate::event::Event)s to `sink`.
///
/// Each image is assembled in a file with no name, compressed from there, and published
/// with its containers once all of them are written. A run that fails or is killed
/// therefore leaves the previous run's images as they were.
///
/// # Errors
///
/// [`EngineError::StageNotApplicable`] when the layout and the boot method disagree.
/// Otherwise the geometry's, the formatters' and the encoders' own errors, and I/O errors.
pub fn build_image(
    ib: ImageBuild,
    opts: &ImageOptions,
    sink: &dyn EventSink,
) -> Result<ImageArtifacts, EngineError> {
    let step = Step::start(sink, "image");
    let open = |role: ArtifactRole| {
        OutputFile::create(&opts.out_dir.join(role.file_name(opts.stem)), Access::Umask)
    };
    // A split build's bootloader is a medium of its own, and its rootfs image is
    // bootloader-agnostic: the raw gap is empty. The seed belongs with the rootfs — it is
    // the OS that reads it — and so does the ESP, which the firmware finds on whichever
    // medium it is on.
    let (role, boot, bootloader) = match ib.build.layout {
        Layout::Combined => (ArtifactRole::Combined, Some(opts.boot), None),
        Layout::Split => {
            let bootloader = open(ArtifactRole::Boot)?;
            let region = geometry::BootRegion::resolve(&ib.build.boot, bootvol::volume(ib)?)?;
            write_bootloader(ImageFile::of(&bootloader), &region, opts.boot, &step)?;
            (ArtifactRole::Rootfs, None, Some(bootloader))
        }
    };
    let disk = open(role)?;
    let assembled = assemble(
        ib,
        &Assembly {
            rootfs_tar: opts.rootfs_tar,
            boot,
            rootfs_label: opts.rootfs_label,
            identity: PressIdentity::Built(opts.identity),
            additions: None,
            output: ImageFile::of(&disk),
        },
        &step,
    )?;
    let output = match &bootloader {
        None => ImageOutput::Combined {
            image: disk.dest().to_path_buf(),
        },
        Some(bootloader) => ImageOutput::Split {
            bootloader: bootloader.dest().to_path_buf(),
            rootfs: disk.dest().to_path_buf(),
        },
    };
    step.progress(COMPRESS_FROM);

    // In the order of `ImageOutput::images`.
    let media: Vec<OutputFile> = bootloader.into_iter().chain([disk]).collect();
    let containers = media.len() * opts.compress.len();
    let mut finished = Vec::new();
    let mut compressed = Vec::new();
    let mut disks = Vec::new();
    for medium in &media {
        let image = ImageFile::of(medium);
        let mut disk = None;
        for &format in opts.compress {
            let container =
                OutputFile::create(&append_ext(image.name, format.extension()), Access::Umask)?;
            let share = ProgressShare::of_compression(compressed.len(), containers);
            let done = compress(image, format, &container, opts.jobs, &step, share)?;
            step.log(format!("compressed {}", container.dest().display()));
            step.progress(share.to);
            compressed.push(CompressedImage {
                source: image.name.to_path_buf(),
                path: container.dest().to_path_buf(),
                format,
                bytes: done.bytes,
                sha256: done.sha256,
            });
            disk.get_or_insert(done.disk);
            finished.push(container);
        }
        let disk = match disk {
            Some(disk) => disk,
            None => image.digest()?,
        };
        disks.push((image.name.to_path_buf(), disk));
    }

    // The raw image is derivable from any of its containers, and it is the largest
    // artifact, so it is published only when it is asked for or is all there is.
    let raw_removed = !opts.compress.is_empty() && !opts.keep_raw;
    if raw_removed {
        for medium in &media {
            // An earlier run's, which this image replaces.
            match std::fs::remove_file(medium.dest()) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(EngineError::io(medium.dest(), e))
                }
                _ => {}
            }
        }
        let kept: Vec<String> = opts.compress.iter().map(|f| format!(".{f}")).collect();
        step.log(format!("kept {} only, not the raw image", kept.join(" + ")));
    } else {
        finished.extend(media);
    }
    let mut written = Vec::new();
    for file in finished {
        written.push(file.dest().to_path_buf());
        file.publish()?;
    }
    // The listing of what the formatted filesystem contains, read back from it once the scan
    // has passed it: the partition's own account of its files, beside the image.
    let files_manifest = opts.out_dir.join(files::manifest_name(opts.stem));
    crate::publish::write(&files_manifest, &assembled.files.to_bytes())?;
    step.log(format!(
        "wrote the rootfs file manifest ({} entries) to {}",
        assembled.files.entries.len() + 1,
        files_manifest.display()
    ));
    let retired = retire_stale_outputs(opts.out_dir, opts.stem, &written)?;
    for path in &retired {
        step.log(format!(
            "removed {}: an earlier run's output, which this run did not write",
            path.display()
        ));
    }

    step.progress(100);
    step.finish();
    Ok(ImageArtifacts {
        output,
        compressed,
        raw_removed,
        disks,
        retired,
        password: assembled.password,
        rootfs_verified_with: assembled.rootfs.verified_with,
        rootfs_filesystem: assembled.rootfs.provenance,
        files_manifest,
        image_bytes: assembled.bytes,
    })
}

/// Remove every file the image node can publish for `stem` that this run did not write.
///
/// The names are fixed: each [`ArtifactRole`]'s image, raw and in each container. A run
/// that switches `--compress` or `--layout` writes a different subset of them, and the
/// rest are an earlier run's. They are removed only once this run has written its own, so
/// a run that fails leaves the previous one's outputs where they were.
///
/// The raw boot image is the exception. `--stage uboot` publishes the same file as its
/// standalone bootloader medium, so its presence says nothing about an image run. The
/// artifact inventory ([`boot2deb_core::inventory`]) says which run each file belongs
/// to, and every consumer reads that rather than the directory.
fn retire_stale_outputs(
    out_dir: &Path,
    stem: &str,
    written: &[PathBuf],
) -> Result<Vec<PathBuf>, EngineError> {
    let mut retired = Vec::new();
    for role in [
        ArtifactRole::Combined,
        ArtifactRole::Boot,
        ArtifactRole::Rootfs,
    ] {
        let raw = out_dir.join(role.file_name(stem));
        let names = [
            (role != ArtifactRole::Boot).then(|| raw.clone()),
            Some(append_ext(&raw, ImageCompression::Xz.extension())),
            Some(append_ext(&raw, ImageCompression::Gz.extension())),
        ];
        for path in names.into_iter().flatten() {
            if written.contains(&path) || std::fs::symlink_metadata(&path).is_err() {
                continue;
            }
            std::fs::remove_file(&path).map_err(|s| EngineError::io(&path, s))?;
            retired.push(path);
        }
    }
    Ok(retired)
}

/// Assemble just the bootloader image from the u-boot payloads, returning its path.
/// It is a flashable, GPT-less raw medium sized to the raw gap, holding
/// `idbloader.img` and `u-boot.itb` at their offsets.
///
/// Unlike [`build_image`] this needs no rootfs. A `--stage uboot` run can therefore
/// emit a directly-flashable boot medium without bootstrapping a Debian rootfs first.
/// That is an eMMC (or SPI) that chain-loads the OS from a separate disk. The image
/// is the same `<stem>-boot.img` the [`Split`](Layout::Split) layout produces, named
/// for the build point's
/// [artifact stem](boot2deb_core::buildpoint::BuildPoint::artifact_stem).
/// It is left raw and uncompressed: gap-sized (a few MiB) and written straight to
/// the medium, so `.xz` would only add a decompress step before flashing.
pub fn build_bootloader_image(
    build: &ResolvedBuild,
    stem: &str,
    idbloader: &Path,
    uboot_itb: &Path,
    out_dir: &Path,
    sink: &dyn EventSink,
) -> Result<PathBuf, EngineError> {
    let step = Step::start(sink, "bootloader-image");
    // Only the head of the disk: this image *is* the boot region, so it has no rootfs
    // partition and no backup GPT, and the recipe's `image_size` says nothing about it.
    let region = geometry::BootRegion::resolve(&build.boot, None)?;
    let boot = BootPayload::RockchipRkbin {
        idbloader: idbloader.to_path_buf(),
        uboot_itb: uboot_itb.to_path_buf(),
    };
    let image = out_dir.join(ArtifactRole::Boot.file_name(stem));
    let output = OutputFile::create(&image, Access::Umask)?;
    write_bootloader(ImageFile::of(&output), &region, &boot, &step)?;
    output.publish()?;
    step.log(format!("wrote bootloader image {}", image.display()));
    step.finish();
    Ok(image)
}

/// A disk image being written: the open file, and the name to call it in messages.
///
/// The two are separate because the file has no name until it is finished
/// ([`OutputFile`]).
#[derive(Debug, Clone, Copy)]
pub struct ImageFile<'a> {
    /// The image, open for reading and writing.
    pub file: &'a File,
    /// What an error or a log line calls it.
    pub name: &'a Path,
}

impl<'a> ImageFile<'a> {
    /// The file `output` is for.
    fn of(output: &'a OutputFile) -> Self {
        ImageFile {
            file: output.file(),
            name: output.dest(),
        }
    }

    /// Give the empty image its full length. Every byte that is not written then reads as
    /// zero and takes no space, which is what the formatters expect.
    fn size(&self, bytes: u64) -> Result<(), EngineError> {
        self.file
            .set_len(bytes)
            .map_err(|s| EngineError::io(self.name, s))
    }

    /// Write `bytes` at byte `offset`.
    fn place(&self, offset: u64, bytes: &[u8]) -> Result<(), EngineError> {
        self.file
            .write_all_at(bytes, offset)
            .map_err(|s| EngineError::io(self.name, s))
    }

    /// The whole image as a stream, from its first byte.
    fn reader(&self) -> Result<(Region<'a>, u64), EngineError> {
        let meta = self
            .file
            .metadata()
            .map_err(|s| EngineError::io(self.name, s))?;
        Ok((Region::new(self.file, 0, meta.len()), meta.len()))
    }

    /// The image's length and sha256.
    fn digest(&self) -> Result<DiskDigest, EngineError> {
        let (reader, _) = self.reader()?;
        let (bytes, sha256) = crate::blobs::hash_reader::<Sha256>(reader)
            .map_err(|s| EngineError::io(self.name, s))?;
        Ok(DiskDigest { bytes, sha256 })
    }
}

/// Inputs for one pressed re-assembly — see [`press_image`].
pub struct PressOptions<'a> {
    /// The build's kept rootfs tarball (`<stem>-rootfs.tar`), exactly as the
    /// image node consumed it.
    pub rootfs_tar: &'a Path,
    /// The boot payload, required for a [`Combined`](ArtifactRole::Combined)
    /// press and absent for a split rootfs image (whose boot half is a separate
    /// file `press` streams unchanged).
    pub boot: Option<&'a BootPayload>,
    /// Which artifact this output derives from: `Combined` or `Rootfs`. A
    /// [`Boot`](ArtifactRole::Boot) image contains no filesystem, so it is never
    /// re-assembled.
    pub role: ArtifactRole,
    /// The empty file to write the image into, and the name it will have. The caller opens
    /// it, so the caller decides who can read it and when it takes that name.
    pub output: ImageFile<'a>,
    /// ext4 volume label and GPT partition name, e.g. `rootfs`
    /// ([`check_rootfs_label`] says what it can be).
    pub rootfs_label: &'a str,
    /// The identifiers the pressed image has: the build's, or ones drawn for this
    /// medium alone. A fresh identity rewrites the tree's references to the build's
    /// root PARTUUID and re-signs a depthcharge kernel to match.
    pub identity: PressIdentity,
    /// What this press adds to the tree. It is empty only when the press draws a fresh
    /// identity, which re-assembles with nothing added. A press with neither streams the
    /// existing artifact instead.
    pub additions: &'a TreeAdditions,
}

/// What [`press_image`] produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PressedImage {
    /// The pressed image's own first-boot password, fresh for this file, since
    /// re-assembly runs the same per-image credential step a build does. The caller
    /// writes it to the pressed image's private credential document
    /// ([`boot2deb_core::credential`]). The recipe's provenance manifest still
    /// describes the build's artifact, not this derivative. `None` when the config
    /// supplies the password's hash, which the press splices as the build does.
    pub password: Option<String>,
    /// The whole-disk size this press laid out, in bytes. Under a fitted
    /// `image_size` it grows with the additions.
    pub image_bytes: u64,
    /// The pressed rootfs's file manifest, which the caller publishes beside the image. A
    /// press formats a new filesystem, so it lists that one and not the build's.
    pub files_manifest: FileManifest,
}

/// Re-assemble one pressed image from a build's kept artifacts, with
/// [`TreeAdditions`] merged into the rootfs and the `[pressed]` marker stamped
/// into its `/etc/boot2deb/image.toml`.
///
/// The same assembly a build runs, pointed at one output file: geometry,
/// ext4-from-tar, seed template, GPT, splice. There is no compression, no artifact
/// directory, and the recipe's artifacts are untouched. Under a `fit`-sized recipe the
/// filesystem grows to hold whatever was added. Under a fixed `image_size` a press
/// that does not fit fails in the format, naming the size. The rootfs is verified
/// exactly as a build's is (the in-process scan, plus `e2fsck -fn` where present)
/// before the disk is laid out.
///
/// Under [`PressIdentity::Fresh`] the disk has the press's own identifiers. The
/// tree's references to the build's root PARTUUID are rewritten, and a depthcharge
/// kernel is re-signed for the new root before it is placed. See
/// [`press::identity`](crate::press::identity) for what changes and what is refused.
///
/// # Errors
///
/// [`EngineError::StageNotApplicable`] for a role that has no rootfs, or a
/// combined press without its boot payload. [`EngineError::PressAddition`] when
/// an addition cannot be placed. Under a fresh identity, [`EngineError::KpartResign`]
/// when the kernel cannot be re-signed, and [`EngineError::IdentityRewrite`] when the
/// tree contains the build's identifiers somewhere the press cannot rewrite. Otherwise
/// the image node's own geometry, format, and I/O errors.
pub fn press_image(
    ib: ImageBuild,
    opts: &PressOptions,
    sink: &dyn EventSink,
) -> Result<PressedImage, EngineError> {
    let step = Step::start(sink, "press");
    let refuse = |why| EngineError::StageNotApplicable {
        stage: "press (re-assembly)",
        why,
    };
    let boot = match opts.role {
        ArtifactRole::Combined => Some(
            opts.boot
                .ok_or_else(|| refuse("a combined image needs its boot payload"))?,
        ),
        ArtifactRole::Rootfs => None,
        ArtifactRole::Boot => {
            return Err(refuse("a boot image contains no rootfs to add anything to"))
        }
    };
    let assembled = assemble(
        ib,
        &Assembly {
            rootfs_tar: opts.rootfs_tar,
            boot,
            rootfs_label: opts.rootfs_label,
            identity: opts.identity,
            additions: Some(opts.additions),
            output: opts.output,
        },
        &step,
    )?;
    step.log(format!(
        "pressed {} ({} bytes)",
        opts.output.name.display(),
        assembled.bytes
    ));
    step.finish();
    Ok(PressedImage {
        password: assembled.password,
        image_bytes: assembled.bytes,
        files_manifest: assembled.files,
    })
}

/// What one image with a rootfs is assembled from: all a build's image and a pressed one
/// differ in.
struct Assembly<'a> {
    /// The rootfs tarball.
    rootfs_tar: &'a Path,
    /// The boot payload to place, or `None` for a rootfs image with no bootloader on it.
    boot: Option<&'a BootPayload>,
    /// The ext4 volume label and GPT partition name.
    rootfs_label: &'a str,
    /// The identifiers the image has, and the build's where a press replaces them.
    identity: PressIdentity,
    /// What a press adds to the tree. `None` for a build, whose image contains exactly the
    /// tarball.
    additions: Option<&'a TreeAdditions>,
    /// The empty file the image is written into.
    output: ImageFile<'a>,
}

/// What [`assemble`] wrote.
struct Assembled {
    /// The disk's size in bytes.
    bytes: u64,
    /// The generated first-boot password, unless the config supplies its hash.
    password: Option<String>,
    /// The rootfs's on-disk contract, and the checks it passed.
    rootfs: ext4::RootfsFilesystem,
    /// Every file in the rootfs, read back from it.
    files: FileManifest,
}

/// Assemble one disk image with a rootfs: resolve and validate the layout, read the tree,
/// then write the partition table, the filesystems and the boot payload into `a.output`.
///
/// Each filesystem is formatted at its own place in the image, and verified there. The
/// sizes of the boot payload and of a stated `image_size` are checked before anything is
/// written.
fn assemble(ib: ImageBuild, a: &Assembly<'_>, step: &Step) -> Result<Assembled, EngineError> {
    let ImageBuild { build, image } = ib;
    check_rootfs_label(a.rootfs_label)?;
    let size = parse_image_size(&image.image_size)?;
    // The head of the disk resolves first and on its own, because under a fitted size the
    // rest of the layout follows from the filesystem rather than the other way round: the
    // format decides how large the rootfs is, and the disk is then sized to contain it. The
    // boot region is the half that is the same either way, and it is the half the payload
    // check below asks about. The boot volume is in it: its size is the loader's or the
    // boot method's, not the filesystem's.
    let volume = bootvol::volume(ib)?;
    let region = geometry::BootRegion::resolve(&build.boot, volume)?;
    let identity = a.identity.pressed();
    let ids = table::part_uuids(&region, &identity);

    let mut tree = ext4::read_tree(a.rootfs_tar)?;
    let kernel = match a.boot {
        Some(BootPayload::Depthcharge) => Some(signed_kernel(&tree, &a.identity, step)?),
        _ => None,
    };
    // Checked before the expensive format, so an oversized payload fails first.
    let payloads = match a.boot {
        Some(boot) => boot_payloads(&region, boot, kernel.as_ref().map(|(_, bytes)| &bytes[..]))?,
        None => Vec::new(),
    };

    // The tree's changes come before anything is split off it: an addition under the boot
    // volume's mount point goes on that partition, and the check has seen every file the
    // firmware will read. The identity rewrite runs on the build's own files, so a file the
    // operator adds wins over the build's. Its check runs over the merged tree, so an added
    // file that contains the build's identity is caught too.
    let rekey = match a.identity {
        PressIdentity::Built(_) => None,
        PressIdentity::Fresh { built, fresh } => {
            let rekey = TreeRekey::new(
                ib,
                (built, table::part_uuids(&region, &built)),
                (fresh, ids),
            );
            // The tree's copy of the signed kernel becomes the re-signed one the slot
            // contains, so the two stay identical, as a build leaves them.
            Some(match &kernel {
                Some((path, bytes)) => rekey.with_kpart(path.clone(), bytes.clone()),
                None => rekey,
            })
        }
    };
    if let Some(rekey) = &rekey {
        for line in rekey.apply(&mut tree)? {
            step.log(line);
        }
    }
    if let Some(additions) = a.additions {
        additions.apply(&mut tree, &ids)?;
        step.log(format!(
            "merged {} tree addition(s) and stamped the pressed marker",
            additions.file_count()
        ));
    }
    if let Some(rekey) = &rekey {
        rekey.check(&tree)?;
        step.log("checked /etc and /boot: no file names the build's identifiers");
    }

    // The first-boot password: decided here so the shared, cacheable rootfs tarball
    // stays password-free (the account is locked in it) and each image gets its own
    // generated credential, or the operator's supplied hash.
    let secret = crate::secret::first_boot_secret(&image.first_boot_password)?;

    // Where the image has a boot volume its subtree comes off the tree, so the rootfs keeps
    // only the empty mount point.
    let volume_tree = match &region.volume {
        Some(partition) => Some(bootvol::split_tree(&mut tree, ib, partition.kind, step)?),
        None => None,
    };

    // An authored size lays out the disk first and plans the filesystem into the partition
    // it leaves; a fitted one plans first and lays out the disk around the size the search
    // returned. Both end with a geometry whose partition is exactly the filesystem written
    // into it, which is the invariant a mount depends on.
    let plan = |tree, size| {
        ext4::RootfsPlan::new(
            tree,
            size,
            a.rootfs_label,
            identity.ext4_uuid,
            ext4::FirstBoot {
                user: &image.user,
                password_hash: &secret.hash,
                expire: image.first_boot_password.expire,
            },
            step,
        )
    };
    let (geom, rootfs) = match size {
        ImageSize::Fixed(total) => {
            let geom = Geometry::resolve(&build.boot, volume, total)?;
            let rootfs = plan(tree, ext4::RootfsSize::Exact(geom.rootfs_bytes))?;
            (geom, rootfs)
        }
        ImageSize::Fit(slack) => {
            let slack = geometry::fit_slack(&image.image_size, slack)?;
            let rootfs = plan(tree, ext4::RootfsSize::Fit(slack))?;
            let geom = Geometry::around_rootfs(&build.boot, volume, rootfs.size_bytes())?;
            step.log(format!(
                "sized the image to its contents: {} bytes on disk",
                geom.total_size
            ));
            (geom, rootfs)
        }
    };

    let out = a.output;
    let time_secs = rootfs.time_secs();
    out.size(geom.total_size)?;
    table::write(out, &geom, a.rootfs_label, &identity)?;
    for payload in &payloads {
        out.place(payload.offset, &payload.bytes)?;
    }
    // The built-in seed: an empty template an operator (or `press --hostname`)
    // later replaces. Deterministic — the volume serial comes off the derived
    // identity and the timestamp is the rootfs's own — so the image stays a
    // function of the lock.
    let seed = crate::press::seed::partition_image(
        &crate::press::seed::SeedKeys::default(),
        ids.seed.volume_id(),
        time_secs,
        u32::try_from(geom.region.seed_off / geometry::SECTOR).unwrap_or(0),
    )?;
    out.place(geom.region.seed_off, &seed)?;
    if let Some((partition, tree)) = geom.region.volume.as_ref().zip(volume_tree) {
        let id = ids.boot_volume.ok_or_else(|| EngineError::ImageGeometry {
            detail: "the geometry placed a boot volume the image's PARTUUIDs do not name".into(),
        })?;
        bootvol::format(out, partition, tree, id.volume_id(), time_secs, step)?;
    }
    let rootfs = rootfs.write(out, geom.region.rootfs_off, step)?;
    let files = files::manifest_of(
        Region::new(out.file, geom.region.rootfs_off, geom.rootfs_bytes),
        out.name,
    )?;
    step.log(format!(
        "laid {} + {}rootfs partition{} into {}",
        geom.region.table,
        match geom.region.volume {
            Some(v) => format!("{} + ", v.kind.describe()),
            None => String::new(),
        },
        if a.boot.is_some() {
            " + boot payload"
        } else {
            ""
        },
        out.name.display()
    ));
    Ok(Assembled {
        bytes: geom.total_size,
        password: secret.password,
        rootfs,
        files,
    })
}

/// The signed kernel of the image, with its path in the tree: the one `depthchargectl`
/// built inside the rootfs, held to the root PARTUUID the image will have.
///
/// The build signed it for the build's root, so a fresh identity re-signs it first. The
/// check cannot wait: the command line is inside the signature, so nothing later can
/// repair it.
fn signed_kernel(
    tree: &[ferrosys::SourceEntry],
    identity: &PressIdentity,
    step: &Step,
) -> Result<(Vec<u8>, Vec<u8>), EngineError> {
    let mut kernel = depthcharge::SignedKernel::of_tree(tree)?;
    if let PressIdentity::Fresh { built, fresh } = identity {
        kernel.resign(tree, built.rootfs_partuuid, fresh.rootfs_partuuid, step)?;
    }
    let root = identity.pressed().rootfs_partuuid;
    kernel.verify(root)?;
    let path = kernel.path.clone();
    let bytes = kernel.into_bytes();
    step.log(format!(
        "verified the signed kernel partition ({} bytes) roots on PARTUUID={root}",
        bytes.len()
    ));
    Ok((path, bytes))
}

/// One boot payload, and where the boot method puts it.
struct Payload<'a> {
    /// What the geometry's messages call it.
    name: &'static str,
    /// Its byte offset on the medium.
    offset: u64,
    /// Its bytes.
    bytes: Cow<'a, [u8]>,
}

/// The payloads `boot` places in `region`, in the order the boot method writes them, once
/// each is known to fit the space the geometry gives it.
///
/// `kernel` is the signed kernel under `depthcharge`.
fn boot_payloads<'a>(
    region: &geometry::BootRegion,
    boot: &BootPayload,
    kernel: Option<&'a [u8]>,
) -> Result<Vec<Payload<'a>>, EngineError> {
    let read = |name, offset, path: &Path| {
        Ok::<_, EngineError>(Payload {
            name,
            offset,
            bytes: std::fs::read(path)
                .map_err(|s| EngineError::io(path, s))?
                .into(),
        })
    };
    let payloads = match (&region.boot, boot, kernel) {
        (
            BootGeometry::RawGap {
                idbloader_off,
                uboot_itb_off,
            },
            BootPayload::RockchipRkbin {
                idbloader,
                uboot_itb,
            },
            _,
        ) => vec![
            read("idbloader.img", *idbloader_off, idbloader)?,
            read("u-boot.itb", *uboot_itb_off, uboot_itb)?,
        ],
        // Only the first slot. The spares are left as the zeroes the sparse image file
        // already contains — an empty slot at priority 0, which the firmware will not boot
        // and the first on-device kernel upgrade will fill. Writing a copy of the payload
        // into them instead would give the upgrade nothing to fall back *to*: both slots
        // would then hold the same kernel, and a bad upgrade would have overwritten the
        // only other copy of the one that worked.
        (BootGeometry::Kpart { slots }, BootPayload::Depthcharge, Some(kernel)) => {
            let slot = slots.first().ok_or(EngineError::StageNotApplicable {
                stage: "image",
                why: "the depthcharge geometry resolved to no kernel slots",
            })?;
            vec![Payload {
                name: "the signed kernel partition",
                offset: slot.offset,
                bytes: kernel.into(),
            }]
        }
        // Everything the firmware reads is on the boot volume.
        (BootGeometry::Volume, BootPayload::RpiFirmware, _) => Vec::new(),
        // The geometry and the payload both come from the same resolved boot method, so
        // they cannot disagree — but they are separate values, and a mismatch would write
        // a bootloader into a kernel partition.
        _ => {
            return Err(EngineError::StageNotApplicable {
                stage: "image",
                why: "the boot payload does not match the resolved boot geometry",
            })
        }
    };
    let sizes: Vec<(&str, u64)> = payloads
        .iter()
        .map(|p| (p.name, p.bytes.len() as u64))
        .collect();
    region.check_payload_fit(&sizes)?;
    Ok(payloads)
}

/// Write a bootloader-only image: a raw medium sized to the gap, holding just the
/// two payloads at their offsets (no GPT — this medium contains only the
/// bootloader). Shared by the split layout and [`build_bootloader_image`].
///
/// # Errors
///
/// [`EngineError::StageNotApplicable`] for a boot method that writes no bootloader into a
/// raw gap, and so has no separate medium to emit.
fn write_bootloader(
    image: ImageFile<'_>,
    region: &geometry::BootRegion,
    boot: &BootPayload,
    step: &Step,
) -> Result<(), EngineError> {
    let BootGeometry::RawGap { .. } = region.boot else {
        return Err(EngineError::StageNotApplicable {
            stage: "bootloader-image",
            why: "this boot method writes no bootloader into a raw gap",
        });
    };
    let payloads = boot_payloads(region, boot, None)?;
    image.size(region.partition_off())?;
    for payload in &payloads {
        image.place(payload.offset, &payload.bytes)?;
    }
    step.log(format!(
        "laid bootloader payloads into {}",
        image.name.display()
    ));
    Ok(())
}

/// What one compression wrote, and what it read.
struct Compressed {
    /// The container's length in bytes.
    bytes: u64,
    /// The container's sha256.
    sha256: String,
    /// The disk that went into it, hashed on the way, so a build reads its image once per
    /// container and not once more for its digest.
    disk: DiskDigest,
}

/// Compress the whole of `image` into `container` as `format`.
///
/// The step's progress over an `.xz` covers `share`; `jobs` bounds its workers.
fn compress(
    image: ImageFile<'_>,
    format: ImageCompression,
    container: &OutputFile,
    jobs: Option<usize>,
    step: &Step,
    share: ProgressShare,
) -> Result<Compressed, EngineError> {
    let (input, total) = image.reader()?;
    let output = HashWriter::<Sha256, _>::new(container.file());
    let started = |how: String| {
        step.log(format!(
            "compressing {} -> {} ({how})",
            image.name.display(),
            container.dest().display()
        ));
    };
    let (output, (bytes, sha256)) = match format {
        ImageCompression::Xz => {
            let workers = xz_workers(jobs);
            started(format!("xz preset {XZ_PRESET}, {workers} worker(s)"));
            compress_xz(input, total, output, workers, step, share)
        }
        ImageCompression::Gz => {
            started(format!("gzip level {GZ_LEVEL}"));
            compress_gz(input, output)
        }
    }
    .map_err(|e| e.at(image.name, container.dest()))?;
    let disk = DiskDigest { bytes, sha256 };
    let (_, (bytes, sha256)) = output.finish();
    Ok(Compressed {
        bytes,
        sha256,
        disk,
    })
}

/// `.xz`-compress `input` into `output` with the pure-Rust multithreaded encoder. Returns
/// `output`, with the length and sha256 of what was read.
///
/// Image-sized inputs make single-threaded LZMA impractical, so this fans the
/// encode across `workers` ([`XzWriterMt`], one block per worker); a small input
/// degenerates to a single block. The container is standard `.xz` either way.
///
/// The encoder counts the bytes its workers have compressed, and the step reports them,
/// out of `total`, as progress over `share`. The encode runs on a thread of its own for
/// that: `finish` is one blocking call that compresses everything still queued, which is a
/// block per worker and more, so a report made between writes would go quiet for it.
fn compress_xz<W: Write + Send>(
    input: impl Read + Send,
    total: u64,
    output: W,
    workers: u32,
    step: &Step,
    share: ProgressShare,
) -> Result<(W, (u64, String)), CopyError> {
    let mut opts = XzOptions::with_preset(XZ_PRESET);
    // MT requires an explicit block size — it is the work-unit boundary.
    opts.set_block_size(Some(
        NonZeroU64::new(XZ_BLOCK_SIZE).expect("block size is non-zero"),
    ));
    let mut writer = XzWriterMt::new(output, opts, workers).map_err(CopyError::Write)?;
    let done = Arc::new(AtomicU64::new(0));
    writer
        .set_progress(Arc::clone(&done))
        .map_err(CopyError::Write)?;
    let encode = move || {
        let read = copy_hashed::<Sha256>(input, &mut writer)?;
        Ok((writer.finish().map_err(CopyError::Write)?, read))
    };
    std::thread::scope(|scope| {
        // The sender drops when the encode ends, however it ends, which wakes this side
        // at once rather than at its next look.
        let (ended, wait) = std::sync::mpsc::channel::<()>();
        let encoder = scope.spawn(move || {
            let _ended = ended;
            encode()
        });
        let mut reported = share.from;
        while wait.recv_timeout(PROGRESS_POLL) == Err(RecvTimeoutError::Timeout) {
            let pct = share.at(done.load(Ordering::Relaxed), total);
            if pct >= reported.saturating_add(PROGRESS_STRIDE) {
                step.progress(pct);
                reported = pct;
            }
        }
        encoder
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

/// The `.xz` worker count for a build's [`jobs`](crate::build::BuildEnv::jobs) cap:
/// the cap where one is set, else the host's available parallelism, and never zero
/// (the encoder needs at least one worker, and `--jobs 0` is not a request for none).
///
/// Pure, so the bound is testable without compressing anything.
fn xz_workers(jobs: Option<usize>) -> u32 {
    let n = jobs.unwrap_or_else(|| {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
    });
    n.clamp(1, u32::MAX as usize) as u32
}

/// `.gz`-compress `input` into `output` with the pure-Rust `miniz_oxide` backend. Returns
/// `output`, with the length and sha256 of what was read.
///
/// Single-threaded: gzip is one deflate stream with no block index to fan out
/// across, so unlike [`compress_xz`] there is no worker count to size. The header's
/// mtime is pinned to zero so the container is a function of the image bytes alone
/// — a build that replays to the same image replays to the same `.gz`.
fn compress_gz<W: Write>(input: impl Read, output: W) -> Result<(W, (u64, String)), CopyError> {
    let mut writer = flate2::GzBuilder::new()
        .mtime(0)
        .write(output, flate2::Compression::new(GZ_LEVEL));
    let read = copy_hashed::<Sha256>(input, &mut writer)?;
    Ok((writer.finish().map_err(CopyError::Write)?, read))
}

/// `foo.img` + `xz` → `foo.img.xz`. Appends rather than replaces, so the raw
/// image's own extension stays visible in the compressed name.
fn append_ext(path: &Path, ext: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".");
    s.push(ext);
    PathBuf::from(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hosttool::require;
    use boot2deb_core::testsupport::{pair_of, repo_root};
    use boot2deb_core::{resolve_recipe, Overrides};
    use std::process::Command;

    /// Resolve `recipe` with an image size a test can build quickly.
    fn sized(recipe: &str, overrides: &Overrides, image_size: &str) -> ResolvedBuild {
        let mut build = resolve_recipe(&repo_root(), recipe, overrides).unwrap();
        build.image.as_mut().unwrap().image_size = image_size.to_string();
        build
    }

    /// The RK1 build at `image_size`.
    fn small_rk1_build(image_size: &str) -> ResolvedBuild {
        sized("turing-rk1/forky", &Overrides::default(), image_size)
    }

    fn quiet(_: crate::event::Event) {}

    const IDBLOADER: &[u8] = b"IDBLOADER-PAYLOAD";
    const UBOOT_ITB: &[u8] = b"UBOOT-ITB-PAYLOAD";

    /// The recipe reference and device of the build every RK1 fixture stands for.
    const STEM: &str = "turing-rk1-forky";

    /// What an image is assembled from: a rootfs tarball, and the payloads the u-boot
    /// stage publishes.
    struct Inputs {
        tmp: tempfile::TempDir,
        rootfs_tar: PathBuf,
        boot: BootPayload,
    }

    impl Inputs {
        /// A tiny rootfs with `extra` files (tree path, content) in it. `None` on a host
        /// with no `tar` to make the archive with; the rest is pure Rust.
        fn new(extra: &[(&str, &[u8])]) -> Option<Self> {
            if !require(&["tar"]) {
                return None;
            }
            let tmp = tempfile::tempdir().unwrap();
            let rootfs_tar = tmp.path().join("rootfs.tar");
            make_rootfs_tar(tmp.path(), &rootfs_tar, extra);
            let boot = payloads_in(tmp.path());
            Some(Inputs {
                tmp,
                rootfs_tar,
                boot,
            })
        }

        /// The options of a build into `out_dir`: its raw image, with no container.
        fn options<'a>(&'a self, out_dir: &'a Path) -> ImageOptions<'a> {
            ImageOptions {
                rootfs_tar: &self.rootfs_tar,
                boot: &self.boot,
                out_dir,
                stem: STEM,
                rootfs_label: "rootfs",
                identity: ImageIdentity::derive("test-seed", "turing-rk1"),
                compress: &[],
                keep_raw: false,
                jobs: None,
            }
        }

        /// Press a combined image to `card`.
        fn press(
            &self,
            build: &ResolvedBuild,
            identity: PressIdentity,
            additions: &TreeAdditions,
            card: &Path,
        ) -> PressedImage {
            press_image(
                pair_of(build),
                &PressOptions {
                    rootfs_tar: &self.rootfs_tar,
                    boot: Some(&self.boot),
                    role: ArtifactRole::Combined,
                    output: ImageFile {
                        file: &File::create_new(card).unwrap(),
                        name: card,
                    },
                    rootfs_label: "rootfs",
                    identity,
                    additions,
                },
                &quiet,
            )
            .unwrap()
        }
    }

    /// The two u-boot payloads, written into `dir`.
    fn payloads_in(dir: &Path) -> BootPayload {
        let (idbloader, uboot_itb) = (dir.join("idbloader.img"), dir.join("u-boot.itb"));
        std::fs::write(&idbloader, IDBLOADER).unwrap();
        std::fs::write(&uboot_itb, UBOOT_ITB).unwrap();
        BootPayload::RockchipRkbin {
            idbloader,
            uboot_itb,
        }
    }

    /// Whether `bytes` contains both payloads at the RK1's raw-gap offsets.
    fn has_bootloader(bytes: &[u8]) -> bool {
        bytes[32 << 10..].starts_with(IDBLOADER) && bytes[8 << 20..].starts_with(UBOOT_ITB)
    }

    /// The one image of a combined build.
    fn combined(arts: &ImageArtifacts) -> &Path {
        match &arts.output {
            ImageOutput::Combined { image } => image,
            other => panic!("expected combined, got {other:?}"),
        }
    }

    /// Make a rootfs tarball at `path` out of a few files and `extra`, staged under `dir`.
    ///
    /// Every mode is one root would leave, so a tree a FAT volume is formatted from loses
    /// nothing there.
    fn make_rootfs_tar(dir: &Path, path: &Path, extra: &[(&str, &[u8])]) {
        let root = dir.join("rootfs");
        std::fs::create_dir_all(root.join("etc/boot2deb")).unwrap();
        std::fs::create_dir_all(root.join("usr/bin")).unwrap();
        std::fs::write(root.join("etc/hostname"), b"turing-rk1\n").unwrap();
        std::fs::write(root.join("etc/os-release"), b"ID=debian\n").unwrap();
        std::fs::write(root.join("etc/fstab"), b"").unwrap();
        std::fs::write(root.join("usr/bin/true"), b"#!/bin/true\n").unwrap();
        // The identity document every rootfs contains — what the pressed marker is
        // written into.
        std::fs::write(
            root.join("etc/boot2deb/image.toml"),
            "version = 1\n\
             [image]\n\
             device = \"turing-rk1\"\n\
             description = \"fixture\"\n\
             arch = \"arm64\"\n\
             soc = \"rk3588\"\n\
             boot_method = \"rockchip-rkbin\"\n\
             distro = \"debian\"\n\
             suite = \"forky\"\n\
             features = []\n\
             layout = \"combined\"\n\
             hostname = \"turing-rk1\"\n\
             [kernel]\n\
             id = \"fixture\"\n\
             flavor = \"mainline\"\n",
        )
        .unwrap();
        // The default account is locked in the tarball; the image stage splices the
        // per-image first-boot hash into it before formatting.
        std::fs::write(
            root.join("etc/shadow"),
            b"root:*:19000:0:99999:7:::\ndebian:!:19000:0:99999:7:::\n",
        )
        .unwrap();
        for (tree_path, content) in extra {
            let dest = root.join(tree_path.trim_start_matches('/'));
            std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
            std::fs::write(dest, content).unwrap();
        }
        // Record root ownership like the real rootfs tar (which emits uid 0); the
        // formatter reads each entry's ownership straight from the tar headers.
        let status = Command::new("tar")
            .args(["--owner=0", "--group=0", "--numeric-owner"])
            .args(["--mode=u=rwX,go=rX", "-C"])
            .arg(&root)
            .arg("-cf")
            .arg(path)
            .arg(".")
            .status()
            .unwrap();
        assert!(status.success(), "tar failed");
    }

    #[test]
    fn append_ext_adds_the_containers_suffix() {
        // Appended, not substituted: the raw `.img` stays visible in the name.
        assert_eq!(
            append_ext(
                Path::new("/o/turing-rk1.img"),
                ImageCompression::Xz.extension()
            ),
            Path::new("/o/turing-rk1.img.xz")
        );
        assert_eq!(
            append_ext(
                Path::new("/o/turing-rk1.img"),
                ImageCompression::Gz.extension()
            ),
            Path::new("/o/turing-rk1.img.gz")
        );
    }

    #[test]
    fn every_container_parses_from_its_own_names_and_pairs_with_a_decompressor() {
        // The `next:` hint pipes the artifact through `decompressor()`, so a wrong
        // pairing here hands an operator a command that cannot read their image.
        use std::str::FromStr;
        for (spelling, want) in [
            ("xz", ImageCompression::Xz),
            ("gz", ImageCompression::Gz),
            ("gzip", ImageCompression::Gz),
        ] {
            assert_eq!(ImageCompression::from_str(spelling), Ok(want), "{spelling}");
        }
        assert!(ImageCompression::from_str("bz2").is_err());
        assert!(ImageCompression::from_str("zst").is_err());
        assert_eq!(ImageCompression::Xz.decompressor(), "xzcat");
        assert_eq!(ImageCompression::Gz.decompressor(), "zcat");
    }

    #[test]
    fn derive_uuid_is_deterministic_distinct_and_well_formed() {
        // Same inputs → same UUID (the reproducibility contract).
        let a = derive_uuid("commitsha", "turing-rk1", "ext4-rootfs");
        let b = derive_uuid("commitsha", "turing-rk1", "ext4-rootfs");
        assert_eq!(a, b);

        // The three per-purpose domains must not collapse to one value under a
        // shared seed, and a different seed or device must move the result.
        let disk = derive_uuid("commitsha", "turing-rk1", "gpt-disk");
        let part = derive_uuid("commitsha", "turing-rk1", "gpt-partition");
        assert_ne!(a, disk);
        assert_ne!(a, part);
        assert_ne!(disk, part);
        assert_ne!(a, derive_uuid("othersha", "turing-rk1", "ext4-rootfs"));
        assert_ne!(a, derive_uuid("commitsha", "other-board", "ext4-rootfs"));

        // NUL framing: ("ab","c",..) and ("a","bc",..) must not collide.
        assert_ne!(
            derive_uuid("ab", "c", "ext4-rootfs"),
            derive_uuid("a", "bc", "ext4-rootfs")
        );

        // Well-formed version-4 / RFC-4122 UUID, so any tool accepts it.
        assert_eq!(a.get_version_num(), 4);
        assert_eq!(a.get_variant(), uuid::Variant::RFC4122);
    }

    /// 64 KiB that do not compress away.
    fn payload() -> Vec<u8> {
        (0..64u32 * 1024)
            .map(|i| i.wrapping_mul(2654435761) as u8)
            .collect()
    }

    /// [`compress_xz`] of `input` with one worker.
    fn xz<W: Write + Send>(
        input: impl Read + Send,
        output: W,
    ) -> Result<(W, (u64, String)), CopyError> {
        let step = Step::start(&quiet, "image");
        let share = ProgressShare::of_compression(0, 1);
        compress_xz(input, 1, output, 1, &step, share)
    }

    /// Each container is one the format's own tool reads, which for `.gz` is the reason it
    /// is here: u-boot's `gzwrite` is the consumer and cannot read `.xz`. What comes back
    /// with it is the digest of the bytes that went in.
    #[test]
    fn a_container_is_one_its_own_tool_reads() {
        let payload = payload();
        let tmp = tempfile::tempdir().unwrap();
        for (tool, encoded) in [
            ("xz", xz(&payload[..], Vec::new())),
            ("gzip", compress_gz(&payload[..], Vec::new())),
        ] {
            let (container, read) = encoded.unwrap();
            assert_eq!(
                read,
                (payload.len() as u64, crate::blobs::sha256_hex(&payload))
            );
            if !require(&[tool]) {
                continue;
            }
            let path = tmp.path().join(tool);
            std::fs::write(&path, container).unwrap();
            let out = Command::new(tool)
                .arg("-dc")
                .stdin(File::open(&path).unwrap())
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{tool} -d failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(out.stdout, payload);
        }
    }

    /// The containers of one build divide the step's compression range between them, in
    /// order and without a gap, and a share ends where its last byte is compressed.
    #[test]
    fn the_containers_divide_the_compression_range() {
        let whole = ProgressShare::of_compression(0, 1);
        assert_eq!((whole.from, whole.to), (COMPRESS_FROM, COMPRESS_TO));
        for count in 1..=4 {
            let shares: Vec<_> = (0..count)
                .map(|i| ProgressShare::of_compression(i, count))
                .collect();
            assert_eq!(shares[0].from, COMPRESS_FROM);
            assert_eq!(shares[count - 1].to, COMPRESS_TO);
            assert!(shares.windows(2).all(|w| w[0].to == w[1].from));
        }
        let gib = 1u64 << 30;
        assert_eq!(whole.at(0, 4 * gib), COMPRESS_FROM);
        assert_eq!(whole.at(2 * gib, 4 * gib), 59);
        assert_eq!(whole.at(4 * gib, 4 * gib), COMPRESS_TO);
        // An empty input has nothing left to do, and a source that grew stays in range.
        assert_eq!(whole.at(0, 0), COMPRESS_TO);
        assert_eq!(whole.at(9 * gib, 4 * gib), COMPRESS_TO);
    }

    /// A full disk is the container's failure, by either encoder, and a source that cannot
    /// be read is the source's. Neither is lost with the encoder's thread.
    #[test]
    fn a_failed_compression_names_the_side_that_failed() {
        let noise = vec![0xa5; 1 << 20];
        let full = || File::options().write(true).open("/dev/full").unwrap();
        // A directory opens and then refuses to be read.
        let unreadable = || File::open("/").unwrap();
        assert!(matches!(xz(&noise[..], full()), Err(CopyError::Write(_))));
        assert!(matches!(
            compress_gz(&noise[..], full()),
            Err(CopyError::Write(_))
        ));
        assert!(matches!(
            xz(unreadable(), Vec::new()),
            Err(CopyError::Read(_))
        ));
        assert!(matches!(
            compress_gz(unreadable(), Vec::new()),
            Err(CopyError::Read(_))
        ));
    }

    #[test]
    fn compress_gz_is_a_function_of_the_input_bytes_alone() {
        // The gzip header contains an mtime field, which the encoder pins to zero.
        // Without that a rebuild would produce a different `.gz` for an identical
        // image, and the reproducibility claim is about artifact bytes.
        let (container, _) = compress_gz(&b"the same bytes"[..], Vec::new()).unwrap();
        assert_eq!(container[4..8], [0; 4]);
    }

    #[test]
    fn jobs_bounds_the_xz_worker_pool() {
        // The flag means "for this build", not "for `make`": an unbounded compressor
        // on a shared machine would fan across every core no matter what `--jobs` said.
        assert_eq!(xz_workers(Some(4)), 4);
        assert_eq!(xz_workers(Some(1)), 1);
        // `--jobs 0` is not a request for no workers; the encoder needs at least one.
        assert_eq!(xz_workers(Some(0)), 1);
        // Unset falls back to the host, which is whatever this machine has — assert the
        // property, not the number.
        let host = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1) as u32;
        assert_eq!(xz_workers(None), host);
        assert!(xz_workers(None) >= 1);
    }

    /// The payloads an image takes follow its boot method alone.
    #[test]
    fn an_image_takes_its_boot_methods_payloads() {
        let inputs_of = |recipe: &str| {
            let build = resolve_recipe(&repo_root(), recipe, &Overrides::default()).unwrap();
            image_inputs(&build.boot, |stage, role| {
                Ok::<_, std::convert::Infallible>(PathBuf::from(format!(
                    "{}/{role}",
                    stage.as_str()
                )))
            })
            .unwrap()
        };
        assert_eq!(
            inputs_of("turing-rk1/forky"),
            BootPayload::RockchipRkbin {
                idbloader: "uboot/idbloader".into(),
                uboot_itb: "uboot/uboot-itb".into(),
            }
        );
        assert_eq!(inputs_of("asus-c201/forky"), BootPayload::Depthcharge);
        assert_eq!(
            inputs_of("raspberrypi-zero-w/forky"),
            BootPayload::RpiFirmware
        );
    }

    #[test]
    fn bootloader_image_is_gap_sized_with_payloads_and_no_gpt() {
        // No rootfs here — pure geometry and placement — so this runs on any host.
        let tmp = tempfile::tempdir().unwrap();
        let BootPayload::RockchipRkbin {
            idbloader,
            uboot_itb,
        } = payloads_in(tmp.path())
        else {
            unreachable!("the fixture's payloads are a raw gap's")
        };
        let build = small_rk1_build("192MiB");
        let out = tmp.path().join("out");
        let image =
            build_bootloader_image(&build, STEM, &idbloader, &uboot_itb, &out, &quiet).unwrap();

        // Named after the build point, and sized to the raw gap (rootfs offset =
        // 16 MiB), NOT the image size — this medium contains only the bootloader.
        assert_eq!(image, out.join("turing-rk1-forky-boot.img"));
        let bytes = std::fs::read(&image).unwrap();
        assert_eq!(bytes.len(), 16 << 20);
        assert!(has_bootloader(&bytes));
        // No GPT: the protective-MBR signature slot stays zero (the combined and
        // rootfs images write 0x55AA there; this one must not).
        assert_eq!(&bytes[510..512], &[0x00, 0x00]);
    }

    /// A press with additions re-assembles from the kept tar: the added files land
    /// with their modes and synthesized parents, the pressed marker is stamped —
    /// and every other file in the rootfs is identical to what a plain build of
    /// the same inputs contains. `/etc/shadow` is the one deliberate exception:
    /// each press draws its own first-boot password.
    #[test]
    fn a_pressed_image_adds_files_and_changes_nothing_else() {
        use ferrosys::ext::{OpenOptions as ExtOpen, Reader as ExtReader};
        use std::collections::BTreeMap;

        let Some(inputs) = Inputs::new(&[]) else {
            return;
        };
        let tmp = &inputs.tmp;
        let build = small_rk1_build("fit+20%");

        // The baseline: the build's own combined image, raw.
        let out = tmp.path().join("out");
        let opts = inputs.options(&out);
        let identity = opts.identity;
        let arts = build_image(pair_of(&build), &opts, &quiet).unwrap();
        let baseline = combined(&arts);

        // The press: one config copied over a shipped file, one new file with
        // missing parents, one first-boot deb, one embedded artifact.
        let site = tmp.path().join("site.conf");
        std::fs::write(&site, b"site\n").unwrap();
        let hostname = tmp.path().join("hostname");
        std::fs::write(&hostname, b"rk1-site\n").unwrap();
        let deb = tmp.path().join("app_1.0_arm64.deb");
        std::fs::write(&deb, b"DEB-BYTES").unwrap();
        let embedded = tmp.path().join("turing-rk1-forky.img.xz");
        std::fs::write(&embedded, b"EMBEDDED-ARTIFACT").unwrap();
        let mut additions = TreeAdditions::new(
            "turing-rk1-forky",
            "turing-rk1/forky",
            &PressIdentity::Built(identity),
        );
        additions.copy(&site, "/opt/site/site.conf").unwrap();
        additions.copy(&hostname, "/etc/hostname").unwrap();
        additions.deb(&deb).unwrap();
        additions
            .embed_image(
                &embedded,
                &"e".repeat(64),
                &DiskDigest {
                    bytes: 4096,
                    sha256: "d".repeat(64),
                },
            )
            .unwrap();

        let pressed_path = tmp.path().join("card.img");
        let pressed = inputs.press(
            &build,
            PressIdentity::Built(identity),
            &additions,
            &pressed_path,
        );
        assert!(pressed.password.as_deref().is_some_and(|p| !p.is_empty()));
        assert_eq!(
            std::fs::metadata(&pressed_path).unwrap().len(),
            pressed.image_bytes
        );

        // The boot payload is placed exactly as a build places it.
        assert!(has_bootloader(&std::fs::read(&pressed_path).unwrap()));

        // Walk both filesystems into path -> (mode, uid, content) maps, each read
        // from its own GPT entry and limited to that partition's extent.
        type Snapshot = BTreeMap<Vec<u8>, (u16, u32, Option<Vec<u8>>)>;
        let walk = |path: &Path| -> Snapshot {
            let raw = inspect::RawImage::open(path, tmp.path()).unwrap();
            let part = inspect::read_table(&raw)
                .unwrap()
                .by_partuuid(&raw, &PartUuid::Gpt(identity.rootfs_partuuid))
                .unwrap();
            let file = std::fs::File::open(path).unwrap();
            let mut reader =
                ExtReader::open_with(file, &ExtOpen::new().base(part.start).len(part.bytes))
                    .unwrap();
            let entries = reader.walk().unwrap();
            entries
                .into_iter()
                .map(|e| {
                    // Regular files compare by content; everything else by shape.
                    let body = (e.inode.mode & 0xF000 == 0x8000)
                        .then(|| reader.read_data(&e.inode).unwrap());
                    (e.path, (e.inode.mode, e.inode.uid, body))
                })
                .collect()
        };
        let base_map = walk(baseline);
        let press_map = walk(&pressed_path);

        // The additions are in place: contents, modes, synthesized parents.
        let added = &press_map[b"/opt/site/site.conf".as_slice()];
        assert_eq!(added.2.as_deref(), Some(b"site\n".as_slice()));
        assert_eq!(added.0 & 0o7777, 0o644);
        assert_eq!(added.1, 0, "additions are root-owned");
        assert!(press_map[b"/opt/site".as_slice()].0 & 0xF000 == 0x4000);
        assert_eq!(
            press_map[b"/etc/hostname".as_slice()].2.as_deref(),
            Some(b"rk1-site\n".as_slice()),
            "a copy replaces the shipped file"
        );
        assert_eq!(
            press_map[b"/var/lib/boot2deb/firstboot-debs/app_1.0_arm64.deb".as_slice()]
                .2
                .as_deref(),
            Some(b"DEB-BYTES".as_slice())
        );
        assert_eq!(
            press_map[b"/var/lib/boot2deb/install/turing-rk1-forky.img.xz".as_slice()]
                .2
                .as_deref(),
            Some(b"EMBEDDED-ARTIFACT".as_slice())
        );
        // Beside it, the record the installer checks the payload and the disk against.
        let info = press_map[b"/var/lib/boot2deb/install/turing-rk1-forky.img.xz.info".as_slice()]
            .2
            .clone()
            .unwrap();
        let info = String::from_utf8(info).unwrap();
        for line in [
            "file=turing-rk1-forky.img.xz",
            &format!("sha256={}", "e".repeat(64)),
            "image_bytes=4096",
            &format!("image_sha256={}", "d".repeat(64)),
        ] {
            assert!(info.lines().any(|l| l == line), "{line} missing:\n{info}");
        }

        // The marker lists the source and everything added, by kind.
        let marker = press_map[b"/etc/boot2deb/image.toml".as_slice()]
            .2
            .clone()
            .unwrap();
        let identity_doc = boot2deb_core::provenance::SystemIdentity::from_toml_str(
            std::str::from_utf8(&marker).unwrap(),
            "image.toml",
        )
        .unwrap();
        let pressed_table = identity_doc.pressed.expect("pressed table present");
        assert_eq!(pressed_table.source, "turing-rk1-forky");
        assert_eq!(
            pressed_table.copies,
            ["/etc/hostname", "/opt/site/site.conf"]
        );
        assert_eq!(pressed_table.debs, ["app_1.0_arm64.deb"]);
        assert_eq!(
            pressed_table.embedded_image.as_deref(),
            Some("turing-rk1-forky.img.xz")
        );
        assert!(
            base_map[b"/etc/boot2deb/image.toml".as_slice()]
                .2
                .as_deref()
                .is_some_and(|body| !body.windows(9).any(|w| w == b"[pressed]")),
            "the build's own image contains no pressed table"
        );

        // Everything the press did not touch is identical to the baseline —
        // content, mode, and ownership alike.
        let touched: &[&[u8]] = &[
            b"/etc/hostname",
            b"/etc/boot2deb/image.toml",
            b"/etc/shadow",
        ];
        for (path, entry) in &base_map {
            if touched.contains(&path.as_slice()) || !press_map.contains_key(path) {
                assert!(
                    touched.contains(&path.as_slice()),
                    "baseline path {} missing from the pressed image",
                    String::from_utf8_lossy(path)
                );
                continue;
            }
            assert_eq!(
                entry,
                &press_map[path],
                "untouched path {} differs",
                String::from_utf8_lossy(path)
            );
        }
        // The password entry differs by design: each press draws its own.
        assert_ne!(
            base_map[b"/etc/shadow".as_slice()].2,
            press_map[b"/etc/shadow".as_slice()].2
        );
    }

    /// A supplied hash is spliced as given, with aging off when the config says the
    /// password stands, and nothing is drawn: two images of one point hold the same
    /// `/etc/shadow`, and no plaintext comes back for a credential document.
    #[test]
    fn a_supplied_hash_is_spliced_as_given_and_is_the_same_in_every_image() {
        use boot2deb_core::crypthash::CryptHash;
        use boot2deb_core::model::{FirstBootPassword, PasswordSource};
        const HASH: &str =
            "$y$j9T$gvKlIol.znHQIkCtXFT1S0$.30Z0ypfuSvsVWCFep4UYIalkRvfBr.AlJ7HbK6P8a3";

        let Some(inputs) = Inputs::new(&[]) else {
            return;
        };
        let mut build = small_rk1_build("fit+20%");
        build.image.as_mut().unwrap().first_boot_password = FirstBootPassword {
            source: PasswordSource::Supplied {
                hash: CryptHash::parse(HASH).unwrap(),
            },
            expire: false,
        };
        let mut shadows = Vec::new();
        for run in ["first", "second"] {
            let out = inputs.tmp.path().join(run);
            let arts = build_image(pair_of(&build), &inputs.options(&out), &quiet).unwrap();
            assert!(arts.password.is_none(), "a supplied build drew a password");
            shadows.push(read_back_rootfs(combined(&arts), b"/etc/shadow").1);
        }
        assert_eq!(shadows[0], shadows[1]);
        let shadow = String::from_utf8(shadows.remove(0)).unwrap();
        let line = format!("debian:{HASH}::0:99999:7:::");
        assert!(shadow.lines().any(|l| l == line), "{shadow}");
        assert!(shadow.contains("root:*:19000:0:99999:7:::"), "{shadow}");
    }

    #[test]
    fn a_fresh_identity_is_drawn_per_call_and_keeps_its_slots_distinct() {
        let a = ImageIdentity::fresh("asus-c201").unwrap();
        let b = ImageIdentity::fresh("asus-c201").unwrap();
        assert_ne!(a, b, "two draws share an identity");
        assert_ne!(a, ImageIdentity::derive("asus-c201/forky", "asus-c201"));
        for (i, slot) in a.kpart_guids.iter().enumerate() {
            assert!(
                !a.kpart_guids[i + 1..].contains(slot),
                "two kernel slots share a GUID"
            );
        }
        for uuid in [a.ext4_uuid, a.disk_guid, a.rootfs_partuuid, a.seed_partuuid] {
            assert_eq!(uuid.get_version_num(), 4);
        }
    }

    /// The block count of the ext4 filesystem that starts at byte `base` of the image at
    /// `path`. Panics where none does.
    fn blocks_of_ext4_at(path: &Path, base: u64) -> u64 {
        ferrosys::ext::Reader::open_with(
            std::fs::File::open(path).unwrap(),
            &ferrosys::ext::OpenOptions::new().base(base),
        )
        .unwrap()
        .superblock()
        .blocks_count
    }

    /// The ext4 superblock UUID and a file's content, read from the image at `path`.
    fn read_back_rootfs(path: &Path, file: &[u8]) -> (Uuid, Vec<u8>) {
        use ferrosys::ext::{OpenOptions as ExtOpen, Reader as ExtReader};
        let table = crate::press::verify::read_back_table(path).unwrap();
        let rootfs = table.iter().find(|e| e.name == "rootfs").unwrap();
        let base = rootfs.first_lba * geometry::SECTOR;
        // The GPT's last LBA is inclusive.
        let len = (rootfs.last_lba - rootfs.first_lba + 1) * geometry::SECTOR;
        let mut reader = ExtReader::open_with(
            std::fs::File::open(path).unwrap(),
            &ExtOpen::new().base(base).len(len),
        )
        .unwrap();
        let uuid = Uuid::from_bytes(reader.superblock().uuid);
        let entry = reader
            .walk()
            .unwrap()
            .into_iter()
            .find(|e| e.path == file)
            .unwrap_or_else(|| panic!("{} missing", String::from_utf8_lossy(file)));
        (uuid, reader.read_data(&entry.inode).unwrap())
    }

    /// The build's `/etc/fstab` for a u-boot board whose image has `id`.
    fn fstab_of(id: &ImageIdentity) -> String {
        format!("PARTUUID={}\t/\text4\tdefaults\t0 1\n", id.rootfs_partuuid)
    }

    /// The check of a finished image refuses a filesystem that is not its table's: another
    /// identity's superblock, or an `/etc/fstab` that roots on another disk.
    #[test]
    fn a_rootfs_from_another_image_is_refused() {
        let identity = ImageIdentity::derive("turing-rk1/forky", "turing-rk1");
        let other = ImageIdentity::derive("another", "turing-rk1");
        let build = small_rk1_build("fit+20%");
        if !require(&["tar"]) {
            return;
        }
        let check = |fstab: &str, identity: &ImageIdentity, expect: &ImageIdentity| {
            let inputs = Inputs::new(&[("/etc/fstab", fstab.as_bytes())]).unwrap();
            let out = inputs.tmp.path().join("out");
            let opts = ImageOptions {
                identity: *identity,
                ..inputs.options(&out)
            };
            let arts = build_image(pair_of(&build), &opts, &quiet).unwrap();
            let raw = inspect::RawImage::open(combined(&arts), &out).unwrap();
            inspect::rooted_image(&raw, pair_of(&build), expect).map_err(|e| e.to_string())
        };
        assert!(check(&fstab_of(&identity), &identity, &identity).is_ok());
        // A source that states no identifier has nothing to disagree with.
        assert!(check("LABEL=rootfs / ext4 defaults 0 1\n", &identity, &identity).is_ok());

        let err = check(&fstab_of(&other), &identity, &identity).unwrap_err();
        assert!(err.contains("/etc/fstab mounts /"), "{err}");
        let mut other_fs = identity;
        other_fs.ext4_uuid = other.ext4_uuid;
        let err = check(&fstab_of(&identity), &other_fs, &identity).unwrap_err();
        assert!(err.contains("contains the filesystem"), "{err}");
    }

    /// A u-boot board pressed with a fresh identity: every identifier on disk is the
    /// fresh one, the two files that name the root follow it, and the marker says so.
    #[test]
    fn a_fresh_identity_press_rewrites_an_rkbin_image_end_to_end() {
        let built = ImageIdentity::derive("turing-rk1/forky", "turing-rk1");
        let fresh = ImageIdentity::derive("a fresh seed", "turing-rk1");
        let root = |id: &ImageIdentity| id.rootfs_partuuid.hyphenated().to_string();
        let extlinux =
            |id: &ImageIdentity| format!("label l0\n\tappend root=PARTUUID={} rw\n", root(id));
        let Some(inputs) = Inputs::new(&[
            ("/etc/fstab", fstab_of(&built).as_bytes()),
            ("/boot/extlinux/extlinux.conf", extlinux(&built).as_bytes()),
        ]) else {
            return;
        };
        let build = small_rk1_build("fit+20%");
        let identity = PressIdentity::Fresh { built, fresh };
        // Nothing added: the fresh identity alone is what this press changes.
        let additions = TreeAdditions::new("turing-rk1-forky", "turing-rk1/forky", &identity);
        let card = inputs.tmp.path().join("card.img");
        inputs.press(&build, identity, &additions, &card);

        let table = crate::press::verify::read_back_table(&card).unwrap();
        let guid = |name: &str| table.iter().find(|e| e.name == name).unwrap().partuuid;
        assert_eq!(guid("rootfs"), PartUuid::Gpt(fresh.rootfs_partuuid));
        assert_eq!(
            guid(boot2deb_core::press::SEED_PARTLABEL),
            PartUuid::Gpt(fresh.seed_partuuid)
        );
        let (ext4_uuid, fstab_now) = read_back_rootfs(&card, b"/etc/fstab");
        assert_eq!(ext4_uuid, fresh.ext4_uuid);
        assert_eq!(String::from_utf8(fstab_now).unwrap(), fstab_of(&fresh));
        let (_, menu) = read_back_rootfs(&card, b"/boot/extlinux/extlinux.conf");
        assert_eq!(String::from_utf8(menu).unwrap(), extlinux(&fresh));
        let (_, marker) = read_back_rootfs(&card, b"/etc/boot2deb/image.toml");
        let marker = boot2deb_core::provenance::SystemIdentity::from_toml_str(
            std::str::from_utf8(&marker).unwrap(),
            "image.toml",
        )
        .unwrap();
        assert!(
            marker
                .pressed
                .expect("a re-assembly is marked")
                .fresh_identity
        );
    }

    /// A depthcharge board pressed with a fresh identity: the kernel slot contains a kernel
    /// re-signed for the fresh root, with the image's own key, and the tree's copy of it
    /// is the same bytes.
    #[test]
    fn a_fresh_identity_press_re_signs_a_depthcharge_kernel_end_to_end() {
        const SIGNED: &[u8] = include_bytes!("../../../cros-kpart/testdata/signed.kpart");
        const DATA_KEY: &[u8] =
            include_bytes!("../../../cros-kpart/testdata/kernel_data_key.vbprivk");
        // The fixture kernel was signed for this root, so the build's identity records it.
        let mut built = ImageIdentity::derive("asus-c201/forky", "asus-c201");
        built.rootfs_partuuid = Uuid::parse_str("0a6f3e5c-2b1d-4c8e-9f70-1a2b3c4d5e6f").unwrap();
        let fresh = ImageIdentity::derive("a fresh seed", "asus-c201");
        let fstab = format!(
            "PARTUUID={}\t/\text4\terrors=remount-ro\t0 1\n",
            built.rootfs_partuuid.hyphenated()
        );
        let Some(mut inputs) = Inputs::new(&[
            ("/etc/fstab", fstab.as_bytes()),
            ("/boot/depthcharge/7.2.9-1-armv7.img", SIGNED),
            ("/usr/share/vboot/devkeys/kernel_data_key.vbprivk", DATA_KEY),
        ]) else {
            return;
        };
        inputs.boot = BootPayload::Depthcharge;
        let build = sized("asus-c201/forky", &Overrides::default(), "fit+20%");
        let identity = PressIdentity::Fresh { built, fresh };
        let additions = TreeAdditions::new("asus-c201-forky", "asus-c201/forky", &identity);
        let tmp = &inputs.tmp;
        let card = tmp.path().join("card.img");
        inputs.press(&build, identity, &additions, &card);

        let table = crate::press::verify::read_back_table(&card).unwrap();
        let slot = table.iter().find(|e| e.name == "KERN-A").unwrap();
        // The acceptance check of the same slots: the spare is empty and the first one's
        // kernel roots here.
        let raw = inspect::RawImage::open(&card, tmp.path()).unwrap();
        let checked = inspect::read_table(&raw).unwrap();
        let slots = |identity: &ImageIdentity| {
            inspect::check_kernel_slots(&raw, &checked, pair_of(&build), identity)
                .map_err(|e| e.to_string())
        };
        assert!(slots(&fresh).unwrap().unwrap().contains("slot 1 of 2"));
        let mut elsewhere = fresh;
        elsewhere.rootfs_partuuid = built.rootfs_partuuid;
        let err = slots(&elsewhere).unwrap_err();
        assert!(err.contains("root=PARTUUID"), "{err}");
        let spare = table.iter().find(|e| e.name == "KERN-B").unwrap();
        let poke = |offset: u64, byte: u8| {
            use std::os::unix::fs::FileExt;
            let file = std::fs::File::options().write(true).open(&card).unwrap();
            file.write_all_at(&[byte], offset).unwrap();
        };
        poke(spare.first_lba * geometry::SECTOR, 1);
        let err = slots(&fresh).unwrap_err();
        assert!(err.contains("not empty"), "{err}");
        poke(spare.first_lba * geometry::SECTOR, 0);
        // One byte of the kernel's body, which only the signature covers.
        let body = (slot.first_lba * geometry::SECTOR) + SIGNED.len() as u64 - 1;
        poke(body, !SIGNED[SIGNED.len() - 1]);
        let err = slots(&fresh).unwrap_err();
        assert!(err.contains("does not verify"), "{err}");
        poke(body, SIGNED[SIGNED.len() - 1]);

        let bytes = std::fs::read(&card).unwrap();
        let start = usize::try_from(slot.first_lba * geometry::SECTOR).unwrap();
        let in_slot = bytes[start..start + SIGNED.len()].to_vec();
        let kernel = cros_kpart::KernelPartition::parse(in_slot.clone()).unwrap();
        assert_eq!(
            kernel.cmdline().unwrap(),
            format!(
                "kern_guid=%U console=tty1 rootwait ro loglevel=4 root=PARTUUID={}",
                fresh.rootfs_partuuid.hyphenated()
            )
        );
        let (_, in_tree) = read_back_rootfs(&card, b"/boot/depthcharge/7.2.9-1-armv7.img");
        assert!(
            in_tree == in_slot,
            "the tree's kernel and the slot's differ"
        );
        let (_, fstab_now) = read_back_rootfs(&card, b"/etc/fstab");
        assert!(String::from_utf8(fstab_now)
            .unwrap()
            .contains(&fresh.rootfs_partuuid.hyphenated().to_string()));
    }

    /// A fitted image is the whole orchestration in the other direction: the format
    /// decides the filesystem's size, and every later step — the GPT, the splices, the
    /// disk itself — is laid out around what it decided. Nothing else covers that path;
    /// the fixed-size test above cannot, because there the size is known before the
    /// rootfs exists.
    #[test]
    fn a_fitted_image_sizes_the_disk_to_what_the_format_chose() {
        let Some(inputs) = Inputs::new(&[]) else {
            return;
        };
        let build = small_rk1_build("fit+20%");
        let out = inputs.tmp.path().join("out");
        let arts = build_image(pair_of(&build), &inputs.options(&out), &quiet).unwrap();
        let image = combined(&arts);

        let len = std::fs::metadata(image).unwrap().len();
        let bytes = std::fs::read(image).unwrap();
        // The boot region is untouched by the inversion.
        assert!(has_bootloader(&bytes));
        assert_eq!(&bytes[510..512], &[0x55, 0xAA], "protective MBR");

        // The disk is the head, the filesystem, and the backup table — nothing more.
        let blocks = blocks_of_ext4_at(image, 16 * 1024 * 1024);
        assert_eq!(
            len,
            16 * 1024 * 1024 + blocks * 4096 + 33 * 512,
            "a fitted disk is exactly its contents plus the backup GPT"
        );
        // And it really is smaller than the authored fixture size, which is the point.
        assert!(
            len < 192 * 1024 * 1024,
            "a few-kilobyte rootfs must fit well under the fixed fixture size, got {len}"
        );
    }

    #[test]
    fn combined_image_has_gpt_rootfs_and_bootloader_at_offsets() {
        let Some(inputs) = Inputs::new(&[]) else {
            return;
        };
        // 192 MiB total: rootfs at 16 MiB leaves ~176 MiB — above the geometry's
        // 128 MiB rootfs minimum, small enough to format quickly.
        let build = small_rk1_build("192MiB");
        let out = inputs.tmp.path().join("out");
        let arts = build_image(pair_of(&build), &inputs.options(&out), &quiet).unwrap();
        let image = combined(&arts);
        assert!(arts.compressed.is_empty());
        // The digest a consumer checks a container against is this file's.
        let (bytes, sha256) = crate::blobs::sha256_file(image).unwrap();
        assert_eq!(
            arts.disks,
            [(image.to_path_buf(), DiskDigest { bytes, sha256 })]
        );

        // Whole-disk image is exactly the resolved size.
        assert_eq!(std::fs::metadata(image).unwrap().len(), 192 * 1024 * 1024);

        // Payloads land at their raw-gap byte offsets.
        let bytes = std::fs::read(image).unwrap();
        assert!(has_bootloader(&bytes));
        // Protective MBR signature at 0x1FE.
        assert_eq!(&bytes[510..512], &[0x55, 0xAA]);

        // The formatted filesystem must not claim more blocks than its GPT
        // partition has — a filesystem larger than its device is "bad geometry:
        // block count N exceeds size of device" and will not mount. The geometry
        // sizes the filesystem to exactly the partition; assert the on-disk
        // superblock agrees.
        let ImageSize::Fixed(total) = parse_image_size(&pair_of(&build).image.image_size).unwrap()
        else {
            unreachable!("the fixture names an explicit size")
        };
        let geom = Geometry::resolve(&build.boot, None, total).unwrap();
        let blocks_count = blocks_of_ext4_at(image, 16 * 1024 * 1024);
        assert_eq!(
            blocks_count,
            geom.rootfs_bytes / 4096,
            "fs block count matches geometry"
        );
        assert!(
            blocks_count * 4096 <= geom.rootfs_length_lba * 512,
            "filesystem ({blocks_count} blocks) must fit its partition ({} sectors)",
            geom.rootfs_length_lba,
        );

        // If `sfdisk` is around, the GPT must be parseable and name the partition —
        // an sfdisk *failure* means a corrupt table and fails the test.
        if require(&["sfdisk"]) {
            let o = Command::new("sfdisk")
                .arg("-d")
                .arg(image)
                .output()
                .unwrap();
            assert!(
                o.status.success(),
                "sfdisk -d failed on the image (corrupt GPT?): {}",
                String::from_utf8_lossy(&o.stderr)
            );
            let dump = String::from_utf8_lossy(&o.stdout);
            assert!(dump.contains("label: gpt"), "sfdisk dump: {dump}");
        }
    }

    /// The efi loader end to end: the ESP at the partition offset contains the tree's
    /// `/boot/efi/` as FAT32, the rootfs behind it keeps only the empty mount point,
    /// and the table marks the ESP, not the rootfs, bootable.
    #[test]
    fn an_efi_image_lays_the_esp_ahead_of_the_rootfs() {
        let esp_files: [(&str, &[u8]); 3] = [
            ("/boot/efi/EFI/BOOT/BOOTAA64.EFI", b"MZ-REMOVABLE"),
            ("/boot/efi/EFI/debian/grubaa64.efi", b"MZ-REMOVABLE"),
            (
                "/boot/efi/dtb/rockchip/rk3588-turing-rk1.dtb",
                b"\xd0\x0d\xfe\xed",
            ),
        ];
        let Some(inputs) = Inputs::new(&esp_files) else {
            return;
        };
        let tmp = &inputs.tmp;
        let efi = Overrides {
            loader: Some(boot2deb_core::model::Loader::Efi),
            ..Overrides::default()
        };
        // 16 MiB of raw gap, the 128 MiB ESP, and the 128 MiB rootfs minimum.
        let mut build = sized("turing-rk1/forky", &efi, "320MiB");
        let out = tmp.path().join("out");
        let opts = inputs.options(&out);
        let arts = build_image(pair_of(&build), &opts, &quiet).unwrap();
        let image = combined(&arts);

        let table = crate::press::verify::read_back_table(image).unwrap();
        let names: Vec<&str> = table.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["b2d-seed", bootvol::ESP_PARTLABEL, "rootfs"]);
        let esp_entry = &table[1];
        assert_eq!(esp_entry.first_lba, 16 * 1024 * 1024 / 512);
        assert_eq!(esp_entry.flags, 1 << 2, "the ESP is the bootable partition");
        let esp_id = part_uuids(pair_of(&build), &opts.identity)
            .unwrap()
            .boot_volume
            .expect("the efi loader gives the ESP a PARTUUID");
        assert_eq!(esp_id, PartUuid::Gpt(opts.identity.boot_volume_partuuid));
        assert_eq!(esp_entry.partuuid, esp_id);
        assert_eq!(table[2].first_lba, 144 * 1024 * 1024 / 512);
        assert_eq!(table[2].flags, 0);

        // The ESP contains the tree's /boot/efi, read back through the FAT reader.
        let bytes = std::fs::read(image).unwrap();
        let esp_bytes = &bytes[16 << 20..144 << 20];
        let mut fat = ferrosys::fat::Reader::open(std::io::Cursor::new(esp_bytes)).unwrap();
        for (path, content) in esp_files {
            let node = fat
                .lookup(path.trim_start_matches("/boot/efi").as_bytes())
                .unwrap();
            assert_eq!(fat.read_data(&node).unwrap(), content, "{path}");
        }

        // The rootfs keeps the mount point and nothing under it.
        let (_, hostname) = read_back_rootfs(image, b"/etc/hostname");
        assert_eq!(hostname, b"turing-rk1\n");
        let table_rootfs = &table[2];
        let mut reader = ferrosys::ext::Reader::open_with(
            std::fs::File::open(image).unwrap(),
            &ferrosys::ext::OpenOptions::new()
                .base(table_rootfs.first_lba * 512)
                .len((table_rootfs.last_lba - table_rootfs.first_lba + 1) * 512),
        )
        .unwrap();
        let paths: Vec<Vec<u8>> = reader.walk().unwrap().into_iter().map(|e| e.path).collect();
        assert!(
            paths.contains(&b"/boot/efi".to_vec()),
            "the mount point stays"
        );
        assert!(!paths.iter().any(|p| p.starts_with(b"/boot/efi/")));

        // The gate's read-back agrees, and reports what a volume lacks.
        let raw = inspect::RawImage::open(image, tmp.path()).unwrap();
        let read = inspect::read_table(&raw).unwrap();
        assert_eq!(read.kind, boot2deb_core::model::PartitionTable::Gpt);
        assert_eq!(
            read.backup,
            Some(Ok(())),
            "the backup table agrees with the primary"
        );
        let part = read.by_partuuid(&raw, &esp_id).unwrap();
        let report = inspect::boot_volume(
            &raw,
            &part,
            pair_of(&build),
            boot2deb_core::model::BootVolume::Esp,
        )
        .unwrap();
        assert!(
            report.typed && report.bootable && report.fat32,
            "{report:?}"
        );
        assert_eq!(report.findings, None);
        assert_eq!(
            report.required,
            [
                "/EFI/BOOT/BOOTAA64.EFI",
                "/dtb/rockchip/rk3588-turing-rk1.dtb"
            ]
        );
        assert!(report.missing.is_empty(), "{report:?}");
        // A build that asks for a DTB the volume does not contain is told which.
        let Some(boot2deb_core::model::ResolvedLoader::Efi(efi)) =
            build.image.as_mut().unwrap().loader.as_mut()
        else {
            panic!("the efi loader was selected");
        };
        efi.dtb = "rockchip/absent.dtb".into();
        let report = inspect::boot_volume(
            &raw,
            &part,
            pair_of(&build),
            boot2deb_core::model::BootVolume::Esp,
        )
        .unwrap();
        assert_eq!(report.missing, ["/dtb/rockchip/absent.dtb"]);
    }

    /// A run removes the image node's earlier outputs it did not write again (another
    /// container, the other layout's images), and nothing else: not what it wrote, not
    /// the raw boot image `--stage uboot` also publishes, not another point's files, and
    /// not another stage's.
    #[test]
    fn a_run_retires_the_image_outputs_it_did_not_write_and_only_those() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path();
        for name in [
            "p.img.xz",
            "p.img.gz",
            "p-rootfs.img",
            "p-rootfs.img.xz",
            "p-boot.img",
            "p-boot.img.xz",
            "p-rootfs.tar",
            "q.img.xz",
        ] {
            std::fs::write(out.join(name), b"x").unwrap();
        }
        let gz = out.join("p.img.gz");
        let mut retired = retire_stale_outputs(out, "p", std::slice::from_ref(&gz)).unwrap();
        retired.sort();
        assert_eq!(
            retired,
            [
                "p-boot.img.xz",
                "p-rootfs.img",
                "p-rootfs.img.xz",
                "p.img.xz"
            ]
            .map(|n| out.join(n))
        );
        for kept in ["p.img.gz", "p-boot.img", "p-rootfs.tar", "q.img.xz"] {
            assert!(out.join(kept).exists(), "{kept} was removed");
        }
    }

    /// `--compress xz,gz`: one raw image and two containers, in the order they were asked
    /// for, each recording the raw image it came from and its own digest. The raw image is
    /// derivable from either, so it is not published, and an earlier run's is removed.
    #[test]
    fn a_compressed_build_publishes_its_containers_and_no_raw_image() {
        let Some(inputs) = Inputs::new(&[]) else {
            return;
        };
        let out = inputs.tmp.path().join("out");
        let raw = out.join("turing-rk1-forky.img");
        std::fs::create_dir(&out).unwrap();
        std::fs::write(&raw, b"an earlier image").unwrap();
        let opts = ImageOptions {
            compress: &[ImageCompression::Xz, ImageCompression::Gz],
            ..inputs.options(&out)
        };
        let arts = build_image(pair_of(&small_rk1_build("fit+20%")), &opts, &quiet).unwrap();

        assert!(arts.raw_removed && !raw.exists());
        let formats: Vec<_> = arts.compressed.iter().map(|c| c.format).collect();
        assert_eq!(formats, opts.compress);
        let [(path, disk)] = arts.disks.as_slice() else {
            panic!("one image, got {:?}", arts.disks)
        };
        assert_eq!(path, &raw);
        for c in &arts.compressed {
            assert_eq!(c.source, raw);
            assert_eq!(c.path, append_ext(&raw, c.format.extension()));
            assert_eq!(
                crate::blobs::sha256_file(&c.path).unwrap(),
                (c.bytes, c.sha256.clone())
            );
            let decoded = crate::press::write::open_decoded_whole(&c.path).unwrap();
            let (bytes, sha256) = crate::blobs::hash_reader::<Sha256>(decoded).unwrap();
            assert_eq!(&DiskDigest { bytes, sha256 }, disk);
        }
        // The containers and the file manifest, and no temporary.
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 3);
    }

    #[test]
    fn split_layout_emits_bootloader_and_rootfs_images() {
        let Some(inputs) = Inputs::new(&[]) else {
            return;
        };
        let mut build = small_rk1_build("192MiB");
        build.layout = Layout::Split;
        let out = inputs.tmp.path().join("out");
        // Kept beside its container, which only the flag does.
        let opts = ImageOptions {
            compress: &[ImageCompression::Gz],
            keep_raw: true,
            ..inputs.options(&out)
        };
        let arts = build_image(pair_of(&build), &opts, &quiet).unwrap();
        assert!(!arts.raw_removed);
        let ImageOutput::Split { bootloader, rootfs } = &arts.output else {
            panic!("expected split, got {:?}", arts.output)
        };
        let sources: Vec<_> = arts.compressed.iter().map(|c| &c.source).collect();
        assert_eq!(sources, [bootloader, rootfs]);
        // Bootloader image is gap-sized with the payloads at their offsets.
        let boot = std::fs::read(bootloader).unwrap();
        assert_eq!(boot.len(), 16 << 20);
        assert!(has_bootloader(&boot));
        // Rootfs image is full-size with the ext4 magic, no bootloader in the gap.
        let rf = std::fs::read(rootfs).unwrap();
        assert_eq!(rf.len(), 192 << 20);
        assert_eq!(&rf[32 << 10..(32 << 10) + 3], b"\0\0\0"); // gap empty
        assert!(blocks_of_ext4_at(rootfs, 16 << 20) > 0);
    }
}
