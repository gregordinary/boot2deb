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
//! - The boot payload is placed by seek+write.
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
mod geometry;
mod gpt;
pub(crate) mod gptread;
pub mod inspect;
mod mbr;
mod scratch;
pub(crate) mod table;

pub(crate) use bootvol::fat_time;
pub use ext4::{check_rootfs_label, ROOTFS_FS_KIND};
pub use table::{PartUuid, PartUuids};

use crate::error::EngineError;
use crate::event::{EventSink, Step};
use crate::press::additions::TreeAdditions;
use crate::press::identity::{PressIdentity, TreeRekey};
use boot2deb_core::files::FileManifest;
use boot2deb_core::inventory::DiskDigest;
use boot2deb_core::model::{Layout, ResolvedBoot, MAX_KPART_SLOTS};
use boot2deb_core::press::ArtifactRole;
use boot2deb_core::provenance::FilesystemProvenance;
use boot2deb_core::size::{parse_image_size, ImageSize};
use boot2deb_core::{ImageBuild, ResolvedBuild};
use geometry::{BootGeometry, Geometry, VolumeRegion};
use lzma_rust2::{XzOptions, XzWriterMt};
use scratch::Scratch;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::num::NonZeroU64;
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
#[derive(Debug, Clone, Copy)]
pub enum BootPayload<'a> {
    /// `rockchip-rkbin`: the two raw-gap payloads the u-boot stage compiled
    /// ([`UbootArtifacts`](crate::build::uboot::UbootArtifacts)).
    RockchipRkbin {
        /// `idbloader.img`.
        idbloader: &'a Path,
        /// `u-boot.itb`.
        uboot_itb: &'a Path,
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

/// Filesystem inputs for the image node.
pub struct ImageOptions<'a> {
    /// Rootfs as a `tar` archive — the artifact of the rootfs backend, staged
    /// and formatted by the `ext4` submodule. It contains `./dev/` and nothing under
    /// it. The export filters the tree's `/dev` contents out, because the kernel
    /// mounts devtmpfs over the mount point at boot. Under `depthcharge` it also
    /// contains the signed kernel partition image.
    pub rootfs_tar: &'a Path,
    /// The boot payload to place, per the resolved boot method.
    pub boot: BootPayload<'a>,
    /// Directory the finished image(s) are written to.
    pub out_dir: &'a Path,
    /// The build point's
    /// [artifact stem](boot2deb_core::buildpoint::BuildPoint::artifact_stem) — the
    /// finished images are `<stem>.img`, `<stem>-boot.img`, `<stem>-rootfs.img`. It is
    /// named for the point rather than the board. A board has several recipes, and
    /// only one of their images can have a given file name.
    pub stem: &'a str,
    /// Directory this run makes a scratch directory of its own in, for the filesystems and
    /// the kernel it places. Nothing it writes there outlives the run.
    pub work_dir: &'a Path,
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
    /// Keep the raw `.img` after compressing it. The default is `false`. With
    /// compression on, the raw image is derivable from any of its containers. It is
    /// therefore deleted once every requested one is written, to save disk on the
    /// largest artifact. Ignored when [`compress`](Self::compress) is empty.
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
        let seed: String = seed.iter().map(|b| format!("{b:02x}")).collect();
        Ok(Self::derive(&seed, device))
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
    /// true these paths no longer exist on disk (compressed, then deleted).
    pub output: ImageOutput,
    /// The compressed artifacts — one per (raw image × requested container),
    /// grouped by image in [`ImageOutput::images`] order and, within an image, in
    /// the order the containers were requested. Empty when compression was off.
    pub compressed: Vec<CompressedImage>,
    /// Whether the raw image files were deleted after compression, so a
    /// consumer knows only the compressed forms remain.
    pub raw_removed: bool,
    /// Each raw image's own length and sha256, in [`ImageOutput::images`] order, taken
    /// before anything was compressed from it. A consumer that decompresses a container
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
    let mut hasher = Sha256::new();
    // NUL separators keep the fields unambiguous — no concatenation collision
    // between e.g. ("ab", "c") and ("a", "bc").
    hasher.update(domain.as_bytes());
    hasher.update([0u8]);
    hasher.update(device.as_bytes());
    hasher.update([0u8]);
    hasher.update(seed.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    // `from_random_bytes` sets the version-4 + RFC-4122 variant nibbles; the input
    // is our hash, not randomness, so the UUID stays fully determined by the seed.
    uuid::Builder::from_random_bytes(bytes).into_uuid()
}

/// Assemble the disk image(s) for `build`, emitting the image step's
/// [`Event`](crate::event::Event)s to `sink`.
///
/// Resolves and validates the geometry, formats the rootfs ext4 partition once
/// (shared by both layouts), then writes the layout the device resolved to.
/// The boot payload's size is checked against the space the geometry gave it
/// before any bytes are placed.
pub fn build_image(
    ib: ImageBuild,
    opts: &ImageOptions,
    sink: &dyn EventSink,
) -> Result<ImageArtifacts, EngineError> {
    let ImageBuild { build, image } = ib;
    let step = Step::start(sink, "image");
    check_rootfs_label(opts.rootfs_label)?;
    let size = parse_image_size(&image.image_size)?;
    // The head of the disk resolves first and on its own, because under a fitted size the
    // rest of the layout follows from the filesystem rather than the other way round: the
    // format decides how large the rootfs is, and the disk is then sized to contain it. The
    // boot region is the half that is the same either way, and it is the half the payload
    // check below asks about. The boot volume is in it: its size is the loader's or the
    // boot method's, not the filesystem's.
    let volume = bootvol::volume(ib)?;
    let region = geometry::BootRegion::resolve(&build.boot, volume)?;
    let ids = table::part_uuids(&region, &opts.identity);
    std::fs::create_dir_all(opts.out_dir).map_err(|s| EngineError::io(opts.out_dir, s))?;
    let scratch = Scratch::new(opts.work_dir)?;

    // Resolve the boot payload to concrete bytes. Under depthcharge that means
    // taking the signed kernel out of the rootfs tarball, and checking it is one
    // *this* image can boot — its cmdline must root on the partition this image is
    // about to write, and that cannot be repaired later because it is signed.
    let kpart = match opts.boot {
        BootPayload::Depthcharge => {
            let kpart = depthcharge::extract_kpart(opts.rootfs_tar, scratch.path(), &step)?;
            depthcharge::verify_kpart(&kpart, opts.identity.rootfs_partuuid)?;
            step.log(format!(
                "verified the signed kernel partition ({} bytes) roots on PARTUUID={}",
                file_len(&kpart)?,
                opts.identity.rootfs_partuuid
            ));
            Some(kpart)
        }
        BootPayload::RockchipRkbin { .. } | BootPayload::RpiFirmware => None,
    };

    // The payload must fit the space it was given — checked before the expensive
    // ext4 build, so an oversized boot payload fails fast rather than after
    // formatting the whole rootfs.
    let payloads = boot_payloads(&opts.boot, kpart.as_deref())?;
    region.check_payload_fit(&payloads)?;

    // The first-boot password: decided here so the shared, cacheable rootfs tarball
    // stays password-free (the account is locked in it) and each built image gets its
    // own generated credential, or the operator's supplied hash. It is spliced into the
    // staged `/etc/shadow` before formatting, not surgically into the tar.
    let secret = crate::secret::first_boot_secret(&image.first_boot_password)?;

    // The tree both filesystems are formatted from. Where the image has a boot volume its
    // subtree comes off it first, so the rootfs keeps only the empty mount point.
    let mut tree = ext4::read_tree(opts.rootfs_tar, None, &step)?;
    let volume_tree = split_volume(ib, &mut tree, &region, &step)?;

    // The ext4 rootfs partition is identical across layouts — build it once. An authored
    // size lays out the disk first and formats into the partition it leaves; a fitted one
    // formats first and lays out the disk around the size the search returned. Both end
    // holding a geometry whose partition is exactly the filesystem written into it, which
    // is the invariant a mount depends on.
    let ext4 = scratch.path().join("rootfs.ext4");
    let (geom, rootfs_size) = match size {
        ImageSize::Fixed(total) => {
            let geom = Geometry::resolve(&build.boot, volume, total)?;
            let rootfs_size = ext4::RootfsSize::Exact(geom.rootfs_bytes);
            (Some(geom), rootfs_size)
        }
        ImageSize::Fit(slack) => (
            None,
            ext4::RootfsSize::Fit(geometry::fit_slack(&image.image_size, slack)?),
        ),
    };
    let rootfs_fs = ext4::build_rootfs_ext4(
        &ext4,
        rootfs_size,
        tree,
        opts.rootfs_label,
        opts.identity.ext4_uuid,
        ext4::FirstBoot {
            user: &image.user,
            password_hash: &secret.hash,
            expire: image.first_boot_password.expire,
        },
        &step,
    )?;
    let volume_image = format_volume(
        volume_tree,
        &scratch.path().join("boot-volume.fat"),
        &ids,
        rootfs_fs.time_secs,
        &step,
    )?;
    // The listing of what the formatted filesystem contains, read back from it once the scan
    // has passed it: the partition's own account of its files, beside the image.
    let files_manifest = opts.out_dir.join(files::manifest_name(opts.stem));
    files::write_manifest(&ext4, &files_manifest, &step)?;
    let geom = match geom {
        Some(geom) => geom,
        None => {
            let geom = Geometry::around_rootfs(&build.boot, volume, rootfs_fs.size_bytes)?;
            step.log(format!(
                "sized the image to its contents: {} bytes on disk",
                geom.total_size
            ));
            geom
        }
    };
    step.progress(10);

    // The built-in seed: an empty template an operator (or `press --hostname`)
    // later replaces. Deterministic — the volume serial comes off the derived
    // identity and the timestamp is the rootfs's own — so the image stays a
    // function of the lock.
    let seed_image = crate::press::seed::partition_image(
        &crate::press::seed::SeedKeys::default(),
        ids.seed.volume_id(),
        rootfs_fs.time_secs,
        u32::try_from(geom.region.seed_off / geometry::SECTOR).unwrap_or(0),
    )?;

    let output = match build.layout {
        Layout::Combined => {
            let image = opts.out_dir.join(format!("{}.img", opts.stem));
            assemble_disk(
                ImageFile {
                    file: &create_image_file(&image)?,
                    name: &image,
                },
                &geom,
                &DiskContents {
                    ext4: &ext4,
                    seed_image: &seed_image,
                    volume: volume_image.as_deref(),
                    kpart: kpart.as_deref(),
                },
                Some(&opts.boot),
                opts.rootfs_label,
                &opts.identity,
                &step,
            )?;
            step.log(format!("wrote combined image {}", image.display()));
            ImageOutput::Combined { image }
        }
        Layout::Split => {
            // Only a method with a bootloader of its own can be split off onto a
            // separate medium; resolution rejects the combination for any other.
            let ResolvedBoot::RockchipRkbin(_) = &build.boot else {
                return Err(EngineError::StageNotApplicable {
                    stage: "image (split layout)",
                    why: "this boot method has no separate bootloader medium to emit",
                });
            };
            let BootPayload::RockchipRkbin {
                idbloader,
                uboot_itb,
            } = opts.boot
            else {
                return Err(EngineError::StageNotApplicable {
                    stage: "image (split layout)",
                    why: "no bootloader payloads were supplied",
                });
            };
            // Rootfs image: GPT + rootfs partition, empty raw gap (bootloader-agnostic).
            // The seed belongs with the rootfs — it is the OS that reads it — and so does
            // the ESP, which the firmware finds on whichever medium it is on.
            let rootfs = opts.out_dir.join(format!("{}-rootfs.img", opts.stem));
            assemble_disk(
                ImageFile {
                    file: &create_image_file(&rootfs)?,
                    name: &rootfs,
                },
                &geom,
                &DiskContents {
                    ext4: &ext4,
                    seed_image: &seed_image,
                    volume: volume_image.as_deref(),
                    kpart: None,
                },
                None,
                opts.rootfs_label,
                &opts.identity,
                &step,
            )?;
            // Bootloader image: just the raw-gap payloads on a gap-sized medium.
            let bootloader = opts.out_dir.join(format!("{}-boot.img", opts.stem));
            assemble_bootloader(&bootloader, &region, idbloader, uboot_itb, &step)?;
            step.log(format!(
                "wrote split images {} + {}",
                bootloader.display(),
                rootfs.display()
            ));
            ImageOutput::Split { bootloader, rootfs }
        }
    };
    step.progress(COMPRESS_FROM);

    // The disks' own digests, taken while the raw images exist: a container is a
    // record of these bytes, and the raw images may not outlive compression.
    let mut disks = Vec::new();
    for image in output.images() {
        let (bytes, sha256) = crate::blobs::sha256_file(image)?;
        disks.push((image.to_path_buf(), DiskDigest { bytes, sha256 }));
    }

    let mut compressed = Vec::new();
    let mut raw_removed = false;
    if !opts.compress.is_empty() {
        let containers = output.images().len() * opts.compress.len();
        for image in output.images() {
            for &format in opts.compress {
                let dst = append_ext(image, format.extension());
                let share = ProgressShare::of_compression(compressed.len(), containers);
                match format {
                    ImageCompression::Xz => {
                        compress_xz(image, &dst, opts.jobs, &step, share)?;
                    }
                    ImageCompression::Gz => compress_gz(image, &dst, &step)?,
                }
                step.log(format!("compressed {}", dst.display()));
                step.progress(share.to);
                compressed.push(CompressedImage {
                    source: image.to_path_buf(),
                    path: dst,
                    format,
                });
            }
        }
        // The raw image is derivable from any of its containers, so drop it unless
        // asked to keep it — it is the largest artifact.
        if !opts.keep_raw {
            for image in output.images() {
                std::fs::remove_file(image).map_err(|s| EngineError::io(image, s))?;
            }
            raw_removed = true;
            let kept = opts
                .compress
                .iter()
                .map(|f| format!(".{f}"))
                .collect::<Vec<_>>()
                .join(" + ");
            step.log(format!("removed raw image(s); keeping {kept} only"));
        }
    }

    let written: Vec<&Path> = compressed
        .iter()
        .map(|c| c.path.as_path())
        .chain(output.images().into_iter().filter(|_| !raw_removed))
        .collect();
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
        password: secret.password,
        rootfs_verified_with: rootfs_fs.verified_with,
        rootfs_filesystem: rootfs_fs.provenance,
        files_manifest,
        image_bytes: geom.total_size,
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
    written: &[&Path],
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
            if written.contains(&path.as_path()) || std::fs::symlink_metadata(&path).is_err() {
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
    // The same fail-fast fit check the full image node runs before placing bytes.
    region.check_payload_fit(&[
        ("idbloader.img", file_len(idbloader)?),
        ("u-boot.itb", file_len(uboot_itb)?),
    ])?;
    std::fs::create_dir_all(out_dir).map_err(|s| EngineError::io(out_dir, s))?;
    let image = out_dir.join(format!("{stem}-boot.img"));
    assemble_bootloader(&image, &region, idbloader, uboot_itb, &step)?;
    step.log(format!("wrote bootloader image {}", image.display()));
    step.finish();
    Ok(image)
}

/// A disk image being written: the open file, and the name to call it in messages.
///
/// The two are separate because a press writes a file that has no name yet
/// ([`OutputFile`](crate::press::output::OutputFile)).
#[derive(Debug, Clone, Copy)]
pub struct ImageFile<'a> {
    /// The image, open for reading and writing.
    pub file: &'a File,
    /// What an error or a log line calls it.
    pub name: &'a Path,
}

/// Inputs for one pressed re-assembly — see [`press_image`].
pub struct PressOptions<'a> {
    /// The build's kept rootfs tarball (`<stem>-rootfs.tar`), exactly as the
    /// image node consumed it.
    pub rootfs_tar: &'a Path,
    /// The boot payload, required for a [`Combined`](ArtifactRole::Combined)
    /// press and absent for a split rootfs image (whose boot half is a separate
    /// file `press` streams unchanged).
    pub boot: Option<BootPayload<'a>>,
    /// Which artifact this output derives from: `Combined` or `Rootfs`. A
    /// [`Boot`](ArtifactRole::Boot) image contains no filesystem, so it is never
    /// re-assembled.
    pub role: ArtifactRole,
    /// The empty file to write the image into, and the name it will have. The caller opens
    /// it, so the caller decides who can read it and when it takes that name.
    pub output: ImageFile<'a>,
    /// Directory this press makes a scratch directory of its own in, for the filesystems
    /// and the kernel it places. Nothing it writes there outlives the press.
    pub work_dir: &'a Path,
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
    let ImageBuild { build, image } = ib;
    let step = Step::start(sink, "press");
    check_rootfs_label(opts.rootfs_label)?;
    let with_boot = match opts.role {
        ArtifactRole::Combined => true,
        ArtifactRole::Rootfs => false,
        ArtifactRole::Boot => {
            return Err(EngineError::StageNotApplicable {
                stage: "press (re-assembly)",
                why: "a boot image contains no rootfs to add anything to",
            })
        }
    };
    let size = parse_image_size(&image.image_size)?;
    let volume = bootvol::volume(ib)?;
    let region = geometry::BootRegion::resolve(&build.boot, volume)?;
    let scratch = Scratch::new(opts.work_dir)?;

    let identity = opts.identity.pressed();
    let ids = table::part_uuids(&region, &identity);
    // The boot payload, exactly as the image node resolves it: a combined press
    // places it, and under depthcharge that means taking the signed kernel out
    // of the rootfs tarball and holding it to this identity's root PARTUUID. The
    // build signed it for the build's root, so a fresh identity re-signs it first.
    let kpart = match (with_boot, &opts.boot) {
        (true, Some(BootPayload::Depthcharge)) => {
            let kpart = depthcharge::extract_kpart(opts.rootfs_tar, scratch.path(), &step)?;
            if let PressIdentity::Fresh { built, fresh } = opts.identity {
                depthcharge::resign_kpart(
                    &kpart,
                    opts.rootfs_tar,
                    scratch.path(),
                    built.rootfs_partuuid,
                    fresh.rootfs_partuuid,
                    &step,
                )?;
            }
            depthcharge::verify_kpart(&kpart, identity.rootfs_partuuid)?;
            Some(kpart)
        }
        (true, Some(BootPayload::RockchipRkbin { .. } | BootPayload::RpiFirmware)) => None,
        (true, None) => {
            return Err(EngineError::StageNotApplicable {
                stage: "press (re-assembly)",
                why: "a combined image needs its boot payload",
            })
        }
        (false, _) => None,
    };
    if with_boot {
        let boot = opts.boot.as_ref().expect("checked above");
        let payloads = boot_payloads(boot, kpart.as_deref())?;
        region.check_payload_fit(&payloads)?;
    }

    // A fresh identity rewrites the tree's own references to the build's root. The
    // tree's copy of the signed kernel becomes the re-signed one the slot contains, so
    // the two stay identical, as a build leaves them.
    let rekey = match opts.identity {
        PressIdentity::Built(_) => None,
        PressIdentity::Fresh { built, fresh } => {
            let rekey = TreeRekey::new(
                ib,
                (built, table::part_uuids(&region, &built)),
                (fresh, ids),
            );
            Some(match &kpart {
                Some(kpart) => rekey.with_kpart(depthcharge::tree_path(kpart), kpart.clone()),
                None => rekey,
            })
        }
    };

    // A per-unit credential: the kept rootfs tar has the account locked (the build's
    // password was spliced into the build's image, not the tar), so a pressed image
    // gets its own generated password, surfaced by the caller, or the supplied hash the
    // recipe resolves to now.
    let secret = crate::secret::first_boot_secret(&image.first_boot_password)?;

    // The pressed tree, rekeyed and with the additions merged, before anything is split
    // off it: an addition under the boot volume's mount point goes on the partition, and
    // the rekey's check has seen every file the firmware will read.
    let mut tree = ext4::read_tree(
        opts.rootfs_tar,
        Some(ext4::PressTree {
            additions: opts.additions,
            partitions: ids,
            rekey: rekey.as_ref(),
        }),
        &step,
    )?;
    let volume_tree = split_volume(ib, &mut tree, &region, &step)?;

    let ext4 = scratch.path().join("rootfs.ext4");
    let (geom, rootfs_size) = match size {
        ImageSize::Fixed(total) => {
            let geom = Geometry::resolve(&build.boot, volume, total)?;
            let rootfs_size = ext4::RootfsSize::Exact(geom.rootfs_bytes);
            (Some(geom), rootfs_size)
        }
        ImageSize::Fit(slack) => (
            None,
            ext4::RootfsSize::Fit(geometry::fit_slack(&image.image_size, slack)?),
        ),
    };
    let rootfs_fs = ext4::build_rootfs_ext4(
        &ext4,
        rootfs_size,
        tree,
        opts.rootfs_label,
        identity.ext4_uuid,
        ext4::FirstBoot {
            user: &image.user,
            password_hash: &secret.hash,
            expire: image.first_boot_password.expire,
        },
        &step,
    )?;
    let volume_image = format_volume(
        volume_tree,
        &scratch.path().join("boot-volume.fat"),
        &ids,
        rootfs_fs.time_secs,
        &step,
    )?;
    let files_manifest = files::manifest_of(&ext4)?;
    let geom = match geom {
        Some(geom) => geom,
        None => {
            let geom = Geometry::around_rootfs(&build.boot, volume, rootfs_fs.size_bytes)?;
            step.log(format!(
                "sized the pressed image to its contents: {} bytes on disk",
                geom.total_size
            ));
            geom
        }
    };

    // The built-in empty seed template, exactly as a build splices it; the
    // caller personalizes it afterwards where keys were named.
    let seed_image = crate::press::seed::partition_image(
        &crate::press::seed::SeedKeys::default(),
        ids.seed.volume_id(),
        rootfs_fs.time_secs,
        u32::try_from(geom.region.seed_off / geometry::SECTOR).unwrap_or(0),
    )?;
    assemble_disk(
        opts.output,
        &geom,
        &DiskContents {
            ext4: &ext4,
            seed_image: &seed_image,
            volume: volume_image.as_deref(),
            kpart: kpart.as_deref(),
        },
        opts.boot.as_ref().filter(|_| with_boot),
        opts.rootfs_label,
        &identity,
        &step,
    )?;
    step.log(format!(
        "pressed {} ({} bytes)",
        opts.output.name.display(),
        geom.total_size
    ));
    step.finish();
    Ok(PressedImage {
        password: secret.password,
        image_bytes: geom.total_size,
        files_manifest,
    })
}

/// The boot payloads to place, as `(name, length)` pairs in the order the boot
/// method writes them: the input to
/// [`check_payload_fit`](geometry::BootRegion::check_payload_fit).
fn boot_payloads<'a>(
    boot: &BootPayload<'a>,
    kpart: Option<&'a Path>,
) -> Result<Vec<(&'a str, u64)>, EngineError> {
    match (boot, kpart) {
        (
            BootPayload::RockchipRkbin {
                idbloader,
                uboot_itb,
            },
            _,
        ) => Ok(vec![
            ("idbloader.img", file_len(idbloader)?),
            ("u-boot.itb", file_len(uboot_itb)?),
        ]),
        (BootPayload::Depthcharge, Some(kpart)) => {
            Ok(vec![("the signed kernel partition", file_len(kpart)?)])
        }
        (BootPayload::Depthcharge, None) => Err(EngineError::StageNotApplicable {
            stage: "image",
            why: "the signed kernel partition was not extracted from the rootfs",
        }),
        (BootPayload::RpiFirmware, _) => Ok(Vec::new()),
    }
}

/// Split the boot volume's subtree off `tree`, with the partition the geometry placed it
/// in. `None` when the image has no boot volume.
fn split_volume(
    ib: ImageBuild,
    tree: &mut Vec<ferrosys::SourceEntry>,
    region: &geometry::BootRegion,
    step: &Step,
) -> Result<Option<(Vec<ferrosys::SourceEntry>, VolumeRegion)>, EngineError> {
    let Some(partition) = region.volume else {
        return Ok(None);
    };
    let volume_tree = bootvol::split_tree(tree, ib, partition.kind, step)?;
    Ok(Some((volume_tree, partition)))
}

/// Format the boot volume's tree [`split_volume`] returned into `dest`, returning the
/// file the disk assembly splices, or `None` when the image has no boot volume. The
/// serial comes off the partition's PARTUUID in `ids` and the label time is the rootfs's
/// own, so the volume is a function of the lock as the rootfs is.
fn format_volume(
    split: Option<(Vec<ferrosys::SourceEntry>, VolumeRegion)>,
    dest: &Path,
    ids: &PartUuids,
    time_secs: i64,
    step: &Step,
) -> Result<Option<PathBuf>, EngineError> {
    let Some((tree, partition)) = split else {
        return Ok(None);
    };
    let id = ids.boot_volume.ok_or_else(|| EngineError::ImageGeometry {
        detail: "the geometry placed a boot volume the image's PARTUUIDs do not name".into(),
    })?;
    bootvol::format(
        dest,
        tree,
        partition.kind,
        partition.bytes,
        id.volume_id(),
        time_secs,
        partition.first_lba(),
        step,
    )?;
    Ok(Some(dest.to_path_buf()))
}

/// What goes onto a disk beyond its table: the filesystems, and (for a combined
/// image) the signed kernel partition. One value because they travel together
/// through both `assemble_disk` calls.
struct DiskContents<'a> {
    /// The rootfs ext4 partition image, spliced at the rootfs offset.
    ext4: &'a Path,
    /// The seed partition's whole content, spliced at the seed offset.
    seed_image: &'a [u8],
    /// The boot volume's FAT image, where the image has one, spliced at the partition
    /// offset.
    volume: Option<&'a Path>,
    /// The signed kernel partition, under `depthcharge` with a boot payload.
    kpart: Option<&'a Path>,
}

/// Write a whole-disk image: a full-size file, the partition table, the rootfs ext4
/// filesystem, the seed partition and any boot volume spliced at their offsets, and —
/// when `boot` is given — the boot method's payload. Shared by combined (with the boot
/// payload), the split rootfs image (without), and a press re-assembly (either).
fn assemble_disk(
    image: ImageFile<'_>,
    geom: &Geometry,
    contents: &DiskContents<'_>,
    boot: Option<&BootPayload<'_>>,
    rootfs_label: &str,
    identity: &ImageIdentity,
    step: &Step,
) -> Result<(), EngineError> {
    let kpart = contents.kpart;
    size_image(image, geom.total_size)?;
    table::write(image, geom, rootfs_label, identity)?;
    splice_bytes(image, geom.region.seed_off, contents.seed_image)?;
    match (geom.region.volume, contents.volume) {
        (Some(partition), Some(volume)) => splice_file(image, partition.offset, volume)?,
        (None, None) => {}
        // Both come from the same resolved boot, so they cannot disagree — but a table
        // with a partition and nothing in it is a board that finds nothing to boot.
        _ => {
            return Err(EngineError::StageNotApplicable {
                stage: "image",
                why: "the boot volume's table entry and its filesystem disagree",
            })
        }
    }
    splice_file(image, geom.region.rootfs_off, contents.ext4)?;
    if let Some(boot) = boot {
        match (&geom.region.boot, boot) {
            (
                BootGeometry::RawGap {
                    idbloader_off,
                    uboot_itb_off,
                },
                BootPayload::RockchipRkbin {
                    idbloader,
                    uboot_itb,
                },
            ) => {
                splice_file(image, *idbloader_off, idbloader)?;
                splice_file(image, *uboot_itb_off, uboot_itb)?;
            }
            (BootGeometry::Kpart { slots }, BootPayload::Depthcharge) => {
                let kpart = kpart.ok_or(EngineError::StageNotApplicable {
                    stage: "image",
                    why: "the signed kernel partition was not extracted from the rootfs",
                })?;
                // Only the first slot. The spares are left as the zeroes the sparse
                // image file already contains — an empty slot at priority 0, which the
                // firmware will not boot and the first on-device kernel upgrade will
                // fill. Writing a copy of the payload into them instead would give the
                // upgrade nothing to fall back *to*: both slots would then hold the
                // same kernel, and a bad upgrade would have overwritten the only other
                // copy of the one that worked.
                let payload = slots.first().ok_or(EngineError::StageNotApplicable {
                    stage: "image",
                    why: "the depthcharge geometry resolved to no kernel slots",
                })?;
                splice_file(image, payload.offset, kpart)?;
            }
            // Everything the firmware reads is on the boot volume, already spliced.
            (BootGeometry::Volume, BootPayload::RpiFirmware) => {}
            // The geometry and the payload both come from the same resolved boot
            // method, so they cannot disagree — but they are separate values, and a
            // mismatch would write a bootloader into a kernel partition.
            _ => {
                return Err(EngineError::StageNotApplicable {
                    stage: "image",
                    why: "the boot payload does not match the resolved boot geometry",
                })
            }
        }
    }
    step.log(format!(
        "laid {} + {}rootfs partition{} into {}",
        geom.region.table,
        match geom.region.volume {
            Some(v) => format!("{} + ", v.kind.describe()),
            None => String::new(),
        },
        if boot.is_some() {
            " + boot payload"
        } else {
            ""
        },
        image.name.display()
    ));
    Ok(())
}

/// Write a bootloader-only image: a raw medium sized to the gap, holding just the
/// two payloads at their offsets (no GPT — this medium contains only the
/// bootloader). Shared by the split layout and [`build_bootloader_image`].
fn assemble_bootloader(
    image: &Path,
    region: &geometry::BootRegion,
    idbloader: &Path,
    uboot_itb: &Path,
    step: &Step,
) -> Result<(), EngineError> {
    let BootGeometry::RawGap {
        idbloader_off,
        uboot_itb_off,
    } = region.boot
    else {
        return Err(EngineError::StageNotApplicable {
            stage: "bootloader-image",
            why: "this boot method writes no bootloader into a raw gap",
        });
    };
    let file = create_image_file(image)?;
    let out = ImageFile {
        file: &file,
        name: image,
    };
    size_image(out, region.partition_off())?;
    splice_file(out, idbloader_off, idbloader)?;
    splice_file(out, uboot_itb_off, uboot_itb)?;
    step.log(format!("laid bootloader payloads into {}", image.display()));
    Ok(())
}

/// Create (truncate) the image file at `path`, for [`size_image`] to give its length.
fn create_image_file(path: &Path) -> Result<File, EngineError> {
    std::fs::OpenOptions::new()
        .write(true)
        .read(true)
        .create(true)
        .truncate(true)
        .open(path)
        .map_err(|s| EngineError::io(path, s))
}

/// Set the empty `image` to exactly `size` bytes (sparse). The GPT writer places the
/// backup table relative to the file's length, so the file must be full-size first.
fn size_image(image: ImageFile<'_>, size: u64) -> Result<(), EngineError> {
    image
        .file
        .set_len(size)
        .map_err(|s| EngineError::io(image.name, s))
}

/// Write `bytes` into the image at `offset` — the seed partition, whose whole
/// content is built in memory. Zero runs are written as-is rather than
/// hole-punched: the partition is 1 MiB, so sparseness saves nothing.
fn splice_bytes(image: ImageFile<'_>, offset: u64, bytes: &[u8]) -> Result<(), EngineError> {
    let mut dst = image.file;
    dst.seek(SeekFrom::Start(offset))
        .and_then(|_| dst.write_all(bytes))
        .map_err(|s| EngineError::io(image.name, s))
}

/// Copy the whole of `src` into `image` starting at byte `offset`, without
/// truncating `image` (the surrounding partitions/tables are already written).
///
/// A **sparse** copy: runs of zero bytes in the source are skipped by seeking the
/// destination forward rather than writing them, so the output keeps the ~2 GB
/// ext4's holes instead of materializing every zero block — halving write I/O on
/// the largest artifact. Correct only because the caller pre-sizes `image`
/// (via [`size_image`]) to cover `offset + len(src)`, so seeking over a
/// trailing hole never shortens the file; the skipped bytes were already zero from
/// the sparse `set_len`.
fn splice_file(image: ImageFile<'_>, offset: u64, src: &Path) -> Result<(), EngineError> {
    /// Sparse-copy block size; also the zero-run granularity.
    const CHUNK: usize = 1 << 20; // 1 MiB
    let mut dst = image.file;
    dst.seek(SeekFrom::Start(offset))
        .map_err(|s| EngineError::io(image.name, s))?;
    let mut source = std::fs::File::open(src).map_err(|s| EngineError::io(src, s))?;
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = read_chunk(&mut source, &mut buf).map_err(|s| EngineError::io(src, s))?;
        if n == 0 {
            break;
        }
        let chunk = &buf[..n];
        if chunk.iter().all(|&b| b == 0) {
            // Leave the destination's existing zeros (from set_len) as a hole.
            dst.seek(SeekFrom::Current(n as i64))
                .map_err(|s| EngineError::io(image.name, s))?;
        } else {
            dst.write_all(chunk)
                .map_err(|s| EngineError::io(image.name, s))?;
        }
    }
    Ok(())
}

/// Write the whole of `input` to `output`, a chunk at a time.
///
/// A failure is reported against the file that had it: `src` when `input` cannot be read,
/// `dst` when `output` cannot be written. A full disk is then never blamed on the source.
fn copy_stream(
    input: &mut impl Read,
    src: &Path,
    output: &mut impl Write,
    dst: &Path,
) -> Result<(), EngineError> {
    let mut buf = [0u8; 8 << 10];
    loop {
        let n = read_chunk(input, &mut buf).map_err(|s| EngineError::io(src, s))?;
        if n == 0 {
            return Ok(());
        }
        output
            .write_all(&buf[..n])
            .map_err(|s| EngineError::io(dst, s))?;
    }
}

/// Read up to `buf.len()` bytes, looping over short reads until the buffer is full
/// or EOF; returns the number of bytes read (0 at EOF). Lets [`splice_file`] test
/// whole `CHUNK`-sized blocks for zero-ness rather than whatever a single `read`
/// returned.
fn read_chunk<R: Read>(reader: &mut R, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// `.xz`-compress `src` to `dst` with the pure-Rust multithreaded encoder.
///
/// Image-sized inputs make single-threaded LZMA impractical, so this fans the
/// encode across `jobs` workers ([`XzWriterMt`], one block per worker), defaulting to
/// the host's available parallelism when the build set no cap; a small input
/// degenerates to a single block. The container is standard `.xz` either way.
///
/// The encoder counts the bytes its workers have compressed, and the step reports them
/// as progress over `share`. The encode runs on a thread of its own for that: `finish`
/// is one blocking call that compresses everything still queued, which is a block per
/// worker and more, so a report made between writes would go quiet for it.
fn compress_xz(
    src: &Path,
    dst: &Path,
    jobs: Option<usize>,
    step: &Step,
    share: ProgressShare,
) -> Result<(), EngineError> {
    let workers = xz_workers(jobs);
    step.log(format!(
        "compressing {} -> {} (xz preset {XZ_PRESET}, {workers} worker(s))",
        src.display(),
        dst.display()
    ));
    let mut input = std::fs::File::open(src).map_err(|s| EngineError::io(src, s))?;
    let total = input.metadata().map_err(|s| EngineError::io(src, s))?.len();
    let output = std::fs::File::create(dst).map_err(|s| EngineError::io(dst, s))?;
    let mut opts = XzOptions::with_preset(XZ_PRESET);
    // MT requires an explicit block size — it is the work-unit boundary.
    opts.set_block_size(Some(
        NonZeroU64::new(XZ_BLOCK_SIZE).expect("block size is non-zero"),
    ));
    let mut writer = XzWriterMt::new(output, opts, workers).map_err(|s| EngineError::io(dst, s))?;
    let done = Arc::new(AtomicU64::new(0));
    writer
        .set_progress(Arc::clone(&done))
        .map_err(|s| EngineError::io(dst, s))?;
    let encode = move || {
        copy_stream(&mut input, src, &mut writer, dst)?;
        writer.finish().map_err(|s| EngineError::io(dst, s))?;
        Ok(())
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

/// `.gz`-compress `src` to `dst` with the pure-Rust `miniz_oxide` backend.
///
/// Single-threaded: gzip is one deflate stream with no block index to fan out
/// across, so unlike [`compress_xz`] there is no worker count to size. The header's
/// mtime is pinned to zero so the container is a function of the image bytes alone
/// — a build that replays to the same image replays to the same `.gz`.
fn compress_gz(src: &Path, dst: &Path, step: &Step) -> Result<(), EngineError> {
    step.log(format!(
        "compressing {} -> {} (gzip level {GZ_LEVEL})",
        src.display(),
        dst.display()
    ));
    let mut input = std::fs::File::open(src).map_err(|s| EngineError::io(src, s))?;
    let output = std::fs::File::create(dst).map_err(|s| EngineError::io(dst, s))?;
    let mut writer = flate2::GzBuilder::new()
        .mtime(0)
        .write(output, flate2::Compression::new(GZ_LEVEL));
    copy_stream(&mut input, src, &mut writer, dst)?;
    writer.finish().map_err(|s| EngineError::io(dst, s))?;
    Ok(())
}

/// The byte length of `path`.
fn file_len(path: &Path) -> Result<u64, EngineError> {
    Ok(std::fs::metadata(path)
        .map_err(|s| EngineError::io(path, s))?
        .len())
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

    /// The image half of a fixture build. Every fixture here resolves a shipped image
    /// recipe, so the axis is there; the unwrap states that rather than threading an
    /// `Option` through every assertion.
    fn image_of(build: &boot2deb_core::ResolvedBuild) -> &boot2deb_core::ResolvedImage {
        pair_of(build).image
    }

    /// The same fixture build as an [`ImageBuild`] pair, for the stages that take one.
    fn pair_of(build: &boot2deb_core::ResolvedBuild) -> boot2deb_core::ImageBuild<'_> {
        build.as_image().expect("the fixture recipes build images")
    }
    use super::*;
    use boot2deb_core::{resolve_recipe, ConfigRoot, Overrides};
    use std::process::Command;

    /// Repo root two levels up from this crate.
    fn repo_root() -> ConfigRoot {
        ConfigRoot::new(
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .ancestors()
                .nth(2)
                .unwrap()
                .to_path_buf(),
        )
    }

    /// Resolve the RK1 build, overriding the image size so tests build a small
    /// (but geometry-valid) image quickly.
    fn small_rk1_build(image_size: &str) -> ResolvedBuild {
        let mut b =
            resolve_recipe(&repo_root(), "turing-rk1/forky", &Overrides::default()).unwrap();
        b.image.as_mut().unwrap().image_size = image_size.to_string();
        b
    }

    /// Whether the end-to-end image path can run: every tool in `tools` is runnable.
    /// The ext4 format itself is pure Rust and needs no host tool; `tools` covers only
    /// the fixture helper the test drives (`tar`).
    fn require_host_tools(tools: &[&str]) -> bool {
        crate::hosttool::require(tools)
    }

    /// Build a tiny rootfs tarball (a few dirs + files) at `path`.
    fn make_rootfs_tar(dir: &Path, path: &Path) {
        make_rootfs_tar_with(dir, path, &[]);
    }

    /// [`make_rootfs_tar`] with `extra` files (tree path, content) laid in as well.
    fn make_rootfs_tar_with(dir: &Path, path: &Path, extra: &[(&str, &[u8])]) {
        let root = dir.join("rootfs");
        for (tree_path, content) in extra {
            let dest = root.join(tree_path.trim_start_matches('/'));
            std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
            std::fs::write(dest, content).unwrap();
        }
        std::fs::create_dir_all(root.join("etc/boot2deb")).unwrap();
        std::fs::create_dir_all(root.join("usr/bin")).unwrap();
        std::fs::write(root.join("etc/hostname"), b"turing-rk1\n").unwrap();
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
        let out = std::fs::File::create(path).unwrap();
        // Record root ownership like the real rootfs tar (which emits uid 0); the
        // formatter reads each entry's ownership straight from the tar headers.
        let status = Command::new("tar")
            .args(["--owner=0", "--group=0", "--numeric-owner", "-C"])
            .arg(&root)
            .arg("-cf")
            .arg(path)
            .arg(".")
            .status()
            .unwrap();
        assert!(status.success(), "tar failed");
        drop(out);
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

    #[test]
    fn compress_xz_roundtrips_via_xz_container() {
        // Pure-Rust encode; decode with host `xz -d` to prove the container is valid.
        if !require_host_tools(&["xz"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("data.bin");
        let payload: Vec<u8> = (0..64u32 * 1024)
            .map(|i| i.wrapping_mul(2654435761) as u8)
            .collect();
        std::fs::write(&src, &payload).unwrap();
        let xz = tmp.path().join("data.bin.xz");
        let sink = |_: crate::event::Event| {};
        let step = Step::start(&sink, "image");
        compress_xz(&src, &xz, None, &step, ProgressShare::of_compression(0, 1)).unwrap();

        let out = Command::new("xz").args(["-dc"]).arg(&xz).output().unwrap();
        assert!(
            out.status.success(),
            "xz -d failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.stdout, payload);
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

    /// A full disk is reported against the container being written, by either encoder, and
    /// a source that cannot be read against the source.
    #[test]
    fn a_failed_compression_names_the_file_that_failed() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("disk.img");
        std::fs::write(&src, vec![0xa5; 1 << 20]).unwrap();
        let full = Path::new("/dev/full");
        let sink = |_: crate::event::Event| {};
        let step = Step::start(&sink, "image");
        let share = ProgressShare::of_compression(0, 1);
        for written in [
            compress_xz(&src, full, Some(1), &step, share),
            compress_gz(&src, full, &step),
        ] {
            let err = written.unwrap_err().to_string();
            assert!(
                err.contains("/dev/full") && !err.contains("disk.img"),
                "{err}"
            );
        }
        // A directory opens and then refuses to be read.
        let err = compress_gz(tmp.path(), &tmp.path().join("out.gz"), &step)
            .unwrap_err()
            .to_string();
        assert!(!err.contains("out.gz"), "{err}");
    }

    /// A failing encode is reported as its own error, not lost with its thread.
    #[test]
    fn a_failed_xz_encode_is_the_callers_error() {
        let tmp = tempfile::tempdir().unwrap();
        // A directory opens and then refuses to be read.
        let src = tmp.path().join("src");
        std::fs::create_dir(&src).unwrap();
        let sink = |_: crate::event::Event| {};
        let step = Step::start(&sink, "image");
        let share = ProgressShare::of_compression(0, 1);
        let err = compress_xz(&src, &tmp.path().join("out.xz"), Some(1), &step, share).unwrap_err();
        assert!(matches!(err, EngineError::Io { .. }), "{err:?}");
    }

    #[test]
    fn compress_gz_roundtrips_via_gzip_container() {
        // Pure-Rust encode; decode with host `gzip` to prove the container is one a
        // gzip reader accepts — which is the whole reason this format exists here,
        // since u-boot's `gzwrite` is the consumer and cannot read `.xz`.
        if !require_host_tools(&["gzip"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("data.bin");
        let payload: Vec<u8> = (0..64u32 * 1024)
            .map(|i| i.wrapping_mul(2654435761) as u8)
            .collect();
        std::fs::write(&src, &payload).unwrap();
        let gz = tmp.path().join("data.bin.gz");
        let sink = |_: crate::event::Event| {};
        let step = Step::start(&sink, "image");
        compress_gz(&src, &gz, &step).unwrap();

        let out = Command::new("gzip")
            .args(["-dc"])
            .arg(&gz)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "gzip -d failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.stdout, payload);
    }

    #[test]
    fn compress_gz_is_a_function_of_the_input_bytes_alone() {
        // The gzip header contains an mtime field, which the encoder pins to zero.
        // Without that a rebuild would produce a different `.gz` for an identical
        // image, and the reproducibility claim is about artifact bytes.
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("data.bin");
        std::fs::write(&src, b"the same bytes both times").unwrap();
        let sink = |_: crate::event::Event| {};
        let step = Step::start(&sink, "image");
        let (a, b) = (tmp.path().join("a.gz"), tmp.path().join("b.gz"));
        compress_gz(&src, &a, &step).unwrap();
        compress_gz(&src, &b, &step).unwrap();
        assert_eq!(std::fs::read(&a).unwrap(), std::fs::read(&b).unwrap());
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

    #[test]
    fn bootloader_image_is_gap_sized_with_payloads_and_no_gpt() {
        // No ext4/rootfs here — pure geometry + splice — so this runs on any host
        // (no host-tool gate), unlike the whole-disk tests below.
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("out");
        let idb = tmp.path().join("idbloader.img");
        let itb = tmp.path().join("u-boot.itb");
        std::fs::write(&idb, b"IDBLOADER-PAYLOAD").unwrap();
        std::fs::write(&itb, b"UBOOT-ITB-PAYLOAD").unwrap();

        let build = small_rk1_build("192MiB");
        let sink = |_: crate::event::Event| {};
        let image =
            build_bootloader_image(&build, "turing-rk1-forky", &idb, &itb, &out, &sink).unwrap();

        // Named after the build point, and sized to the raw gap (rootfs offset =
        // 16 MiB), NOT the 48 MiB image size — this medium contains only the bootloader.
        assert_eq!(image.file_name().unwrap(), "turing-rk1-forky-boot.img");
        assert_eq!(std::fs::metadata(&image).unwrap().len(), 16 * 1024 * 1024);

        let bytes = std::fs::read(&image).unwrap();
        let at = |off: usize, tag: &[u8]| assert_eq!(&bytes[off..off + tag.len()], tag);
        at(32 * 1024, b"IDBLOADER-PAYLOAD");
        at(8 * 1024 * 1024, b"UBOOT-ITB-PAYLOAD");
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

        if !require_host_tools(&["tar"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let rootfs_tar = tmp.path().join("rootfs.tar");
        make_rootfs_tar(tmp.path(), &rootfs_tar);
        let idb = tmp.path().join("idbloader.img");
        let itb = tmp.path().join("u-boot.itb");
        std::fs::write(&idb, b"IDBLOADER-PAYLOAD").unwrap();
        std::fs::write(&itb, b"UBOOT-ITB-PAYLOAD").unwrap();
        let build = small_rk1_build("fit+20%");
        let identity = ImageIdentity::derive("test-seed", "turing-rk1");
        let sink = |_: crate::event::Event| {};

        // The baseline: the build's own combined image, raw.
        let out = tmp.path().join("out");
        let arts = build_image(
            pair_of(&build),
            &ImageOptions {
                rootfs_tar: &rootfs_tar,
                boot: BootPayload::RockchipRkbin {
                    idbloader: &idb,
                    uboot_itb: &itb,
                },
                out_dir: &out,
                stem: "turing-rk1-forky",
                work_dir: &tmp.path().join("work-build"),
                rootfs_label: "rootfs",
                identity,
                compress: &[],
                keep_raw: false,
                jobs: None,
            },
            &sink,
        )
        .unwrap();
        let ImageOutput::Combined { image: baseline } = &arts.output else {
            panic!("expected combined, got {:?}", arts.output)
        };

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
        let pressed = press_image(
            pair_of(&build),
            &PressOptions {
                rootfs_tar: &rootfs_tar,
                boot: Some(BootPayload::RockchipRkbin {
                    idbloader: &idb,
                    uboot_itb: &itb,
                }),
                role: ArtifactRole::Combined,
                output: ImageFile {
                    file: &create_image_file(&pressed_path).unwrap(),
                    name: &pressed_path,
                },
                work_dir: &tmp.path().join("work-press"),
                rootfs_label: "rootfs",
                identity: PressIdentity::Built(identity),
                additions: &additions,
            },
            &sink,
        )
        .unwrap();
        assert!(pressed.password.as_deref().is_some_and(|p| !p.is_empty()));
        assert_eq!(
            std::fs::metadata(&pressed_path).unwrap().len(),
            pressed.image_bytes
        );

        // The boot payload is placed exactly as a build places it.
        let bytes = std::fs::read(&pressed_path).unwrap();
        assert_eq!(&bytes[32 * 1024..32 * 1024 + 17], b"IDBLOADER-PAYLOAD");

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

        if !require_host_tools(&["tar"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let rootfs_tar = tmp.path().join("rootfs.tar");
        make_rootfs_tar(tmp.path(), &rootfs_tar);
        let idb = tmp.path().join("idbloader.img");
        let itb = tmp.path().join("u-boot.itb");
        std::fs::write(&idb, b"IDBLOADER-PAYLOAD").unwrap();
        std::fs::write(&itb, b"UBOOT-ITB-PAYLOAD").unwrap();
        let mut build = small_rk1_build("fit+20%");
        build.image.as_mut().unwrap().first_boot_password = FirstBootPassword {
            source: PasswordSource::Supplied {
                hash: CryptHash::parse(HASH).unwrap(),
            },
            expire: false,
        };
        let sink = |_: crate::event::Event| {};

        let mut shadows = Vec::new();
        for run in ["first", "second"] {
            let arts = build_image(
                pair_of(&build),
                &ImageOptions {
                    rootfs_tar: &rootfs_tar,
                    boot: BootPayload::RockchipRkbin {
                        idbloader: &idb,
                        uboot_itb: &itb,
                    },
                    out_dir: &tmp.path().join(run),
                    stem: "turing-rk1-forky",
                    work_dir: &tmp.path().join(format!("work-{run}")),
                    rootfs_label: "rootfs",
                    identity: ImageIdentity::derive("test-seed", "turing-rk1"),
                    compress: &[],
                    keep_raw: false,
                    jobs: None,
                },
                &sink,
            )
            .unwrap();
            assert!(arts.password.is_none(), "a supplied build drew a password");
            let ImageOutput::Combined { image } = &arts.output else {
                panic!("expected combined, got {:?}", arts.output)
            };
            shadows.push(read_back_rootfs(image, b"/etc/shadow").1);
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

    /// Whether no run left its scratch directory in `work_dir`.
    fn no_scratch_in(work_dir: &Path) -> bool {
        std::fs::read_dir(work_dir)
            .unwrap()
            .all(|e| !e.unwrap().path().is_dir())
    }

    /// The build's `/etc/fstab` for a u-boot board whose image has `id`.
    fn fstab_of(id: &ImageIdentity) -> String {
        format!("PARTUUID={}\t/\text4\tdefaults\t0 1\n", id.rootfs_partuuid)
    }

    /// Presses of one recipe that run at once, each with an identity of its own, give
    /// images that are each whole: the table, the filesystem and the `/etc/fstab` in it
    /// all have one identity. Builds of one point in one work directory do too.
    #[test]
    fn assemblies_that_run_at_once_do_not_mix_their_filesystems() {
        if !require_host_tools(&["tar"]) {
            return;
        }
        const RUNS: usize = 4;
        let built = ImageIdentity::derive("turing-rk1/forky", "turing-rk1");
        let tmp = tempfile::tempdir().unwrap();
        let rootfs_tar = tmp.path().join("rootfs.tar");
        let menu = format!(
            "label l0\n\tappend root=PARTUUID={} rw\n",
            built.rootfs_partuuid
        );
        make_rootfs_tar_with(
            tmp.path(),
            &rootfs_tar,
            &[
                ("/etc/fstab", fstab_of(&built).as_bytes()),
                ("/boot/extlinux/extlinux.conf", menu.as_bytes()),
                // Large enough that the runs overlap while they format and splice.
                ("/usr/lib/big", &vec![0x5a; 24 << 20]),
            ],
        );
        let idb = tmp.path().join("idbloader.img");
        let itb = tmp.path().join("u-boot.itb");
        std::fs::write(&idb, b"IDBLOADER-PAYLOAD").unwrap();
        std::fs::write(&itb, b"UBOOT-ITB-PAYLOAD").unwrap();
        let boot = BootPayload::RockchipRkbin {
            idbloader: &idb,
            uboot_itb: &itb,
        };
        let build = small_rk1_build("fit+20%");
        let work = tmp.path().join("work");
        let start = std::sync::Barrier::new(RUNS * 2);
        let holds = |path: &Path, identity: &ImageIdentity| {
            let raw = inspect::RawImage::open(path, tmp.path()).unwrap();
            let rooted = inspect::rooted_image(&raw, pair_of(&build), identity).unwrap();
            files::manifest_of_image(&raw, &rooted.rootfs).unwrap()
        };
        std::thread::scope(|scope| {
            for run in 0..RUNS {
                let (rootfs_tar, build, work, start, holds, tmp) =
                    (&rootfs_tar, &build, &work, &start, &holds, &tmp);
                scope.spawn(move || {
                    let fresh = ImageIdentity::derive(&format!("press {run}"), "turing-rk1");
                    let identity = PressIdentity::Fresh { built, fresh };
                    let additions =
                        TreeAdditions::new("turing-rk1-forky", "turing-rk1/forky", &identity);
                    let card = tmp.path().join(format!("card-{run}.img"));
                    let file = create_image_file(&card).unwrap();
                    start.wait();
                    let pressed = press_image(
                        pair_of(build),
                        &PressOptions {
                            rootfs_tar,
                            boot: Some(boot),
                            role: ArtifactRole::Combined,
                            output: ImageFile {
                                file: &file,
                                name: &card,
                            },
                            work_dir: work,
                            rootfs_label: "rootfs",
                            identity,
                            additions: &additions,
                        },
                        &|_: crate::event::Event| {},
                    )
                    .unwrap();
                    assert_eq!(holds(&card, &fresh), pressed.files_manifest);
                });
                scope.spawn(move || {
                    let out_dir = tmp.path().join(format!("out-{run}"));
                    start.wait();
                    build_image(
                        pair_of(build),
                        &ImageOptions {
                            rootfs_tar,
                            boot,
                            out_dir: &out_dir,
                            stem: "p",
                            work_dir: work,
                            rootfs_label: "rootfs",
                            identity: built,
                            compress: &[],
                            keep_raw: false,
                            jobs: None,
                        },
                        &|_: crate::event::Event| {},
                    )
                    .unwrap();
                    holds(&out_dir.join("p.img"), &built);
                });
            }
        });
        assert!(no_scratch_in(&work));
    }

    /// The check of a finished image refuses a filesystem that is not its table's: another
    /// identity's superblock, or an `/etc/fstab` that roots on another disk.
    #[test]
    fn a_rootfs_from_another_image_is_refused() {
        if !require_host_tools(&["tar"]) {
            return;
        }
        let identity = ImageIdentity::derive("turing-rk1/forky", "turing-rk1");
        let other = ImageIdentity::derive("another", "turing-rk1");
        let build = small_rk1_build("fit+20%");
        let check = |fstab: &str, identity: &ImageIdentity, expect: &ImageIdentity| {
            let tmp = tempfile::tempdir().unwrap();
            let rootfs_tar = tmp.path().join("rootfs.tar");
            make_rootfs_tar_with(tmp.path(), &rootfs_tar, &[("/etc/fstab", fstab.as_bytes())]);
            let blob = tmp.path().join("blob");
            std::fs::write(&blob, b"PAYLOAD").unwrap();
            build_image(
                pair_of(&build),
                &ImageOptions {
                    rootfs_tar: &rootfs_tar,
                    boot: BootPayload::RockchipRkbin {
                        idbloader: &blob,
                        uboot_itb: &blob,
                    },
                    out_dir: tmp.path(),
                    stem: "p",
                    work_dir: &tmp.path().join("work"),
                    rootfs_label: "rootfs",
                    identity: *identity,
                    compress: &[],
                    keep_raw: false,
                    jobs: None,
                },
                &|_: crate::event::Event| {},
            )
            .unwrap();
            let raw = inspect::RawImage::open(&tmp.path().join("p.img"), tmp.path()).unwrap();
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
        if !require_host_tools(&["tar"]) {
            return;
        }
        let built = ImageIdentity::derive("turing-rk1/forky", "turing-rk1");
        let fresh = ImageIdentity::derive("a fresh seed", "turing-rk1");
        let root = |id: &ImageIdentity| id.rootfs_partuuid.hyphenated().to_string();
        let extlinux =
            |id: &ImageIdentity| format!("label l0\n\tappend root=PARTUUID={} rw\n", root(id));
        let tmp = tempfile::tempdir().unwrap();
        let rootfs_tar = tmp.path().join("rootfs.tar");
        make_rootfs_tar_with(
            tmp.path(),
            &rootfs_tar,
            &[
                ("/etc/fstab", fstab_of(&built).as_bytes()),
                ("/boot/extlinux/extlinux.conf", extlinux(&built).as_bytes()),
            ],
        );
        let idb = tmp.path().join("idbloader.img");
        let itb = tmp.path().join("u-boot.itb");
        std::fs::write(&idb, b"IDBLOADER-PAYLOAD").unwrap();
        std::fs::write(&itb, b"UBOOT-ITB-PAYLOAD").unwrap();
        let build = small_rk1_build("fit+20%");
        let identity = PressIdentity::Fresh { built, fresh };
        // Nothing added: the fresh identity alone is what this press changes.
        let additions = TreeAdditions::new("turing-rk1-forky", "turing-rk1/forky", &identity);
        let card = tmp.path().join("card.img");
        press_image(
            pair_of(&build),
            &PressOptions {
                rootfs_tar: &rootfs_tar,
                boot: Some(BootPayload::RockchipRkbin {
                    idbloader: &idb,
                    uboot_itb: &itb,
                }),
                role: ArtifactRole::Combined,
                output: ImageFile {
                    file: &create_image_file(&card).unwrap(),
                    name: &card,
                },
                work_dir: &tmp.path().join("work-press"),
                rootfs_label: "rootfs",
                identity,
                additions: &additions,
            },
            &|_: crate::event::Event| {},
        )
        .unwrap();

        let table = crate::press::verify::read_back_table(&card).unwrap();
        let guid = |name: &str| {
            table
                .iter()
                .find(|e| e.name == name)
                .unwrap()
                .partuuid
                .clone()
        };
        assert_eq!(guid("rootfs"), root(&fresh));
        assert_eq!(
            guid(boot2deb_core::press::SEED_PARTLABEL),
            fresh.seed_partuuid.hyphenated().to_string()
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
        if !require_host_tools(&["tar"]) {
            return;
        }
        const SIGNED: &[u8] = include_bytes!("../../../cros-kpart/testdata/signed.kpart");
        const DATA_KEY: &[u8] =
            include_bytes!("../../../cros-kpart/testdata/kernel_data_key.vbprivk");
        // The fixture kernel was signed for this root, so the build's identity records it.
        let mut built = ImageIdentity::derive("asus-c201/forky", "asus-c201");
        built.rootfs_partuuid = Uuid::parse_str("0a6f3e5c-2b1d-4c8e-9f70-1a2b3c4d5e6f").unwrap();
        let fresh = ImageIdentity::derive("a fresh seed", "asus-c201");
        let tmp = tempfile::tempdir().unwrap();
        let rootfs_tar = tmp.path().join("rootfs.tar");
        let fstab = format!(
            "PARTUUID={}\t/\text4\terrors=remount-ro\t0 1\n",
            built.rootfs_partuuid.hyphenated()
        );
        make_rootfs_tar_with(
            tmp.path(),
            &rootfs_tar,
            &[
                ("/etc/fstab", fstab.as_bytes()),
                ("/boot/depthcharge/7.2.9-1-armv7.img", SIGNED),
                ("/usr/share/vboot/devkeys/kernel_data_key.vbprivk", DATA_KEY),
            ],
        );
        let mut build =
            resolve_recipe(&repo_root(), "asus-c201/forky", &Overrides::default()).unwrap();
        build.image.as_mut().unwrap().image_size = "fit+20%".into();
        let identity = PressIdentity::Fresh { built, fresh };
        let additions = TreeAdditions::new("asus-c201-forky", "asus-c201/forky", &identity);
        let card = tmp.path().join("card.img");
        press_image(
            pair_of(&build),
            &PressOptions {
                rootfs_tar: &rootfs_tar,
                boot: Some(BootPayload::Depthcharge),
                role: ArtifactRole::Combined,
                output: ImageFile {
                    file: &create_image_file(&card).unwrap(),
                    name: &card,
                },
                work_dir: &tmp.path().join("work-press"),
                rootfs_label: "rootfs",
                identity,
                additions: &additions,
            },
            &|_: crate::event::Event| {},
        )
        .unwrap();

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
        // The press leaves no copy of the key behind, nor anything else it extracted.
        assert!(no_scratch_in(&tmp.path().join("work-press")));
    }

    /// A fitted image is the whole orchestration in the other direction: the format
    /// decides the filesystem's size, and every later step — the GPT, the splices, the
    /// disk itself — is laid out around what it decided. Nothing else covers that path;
    /// the fixed-size test above cannot, because there the size is known before the
    /// rootfs exists.
    #[test]
    fn a_fitted_image_sizes_the_disk_to_what_the_format_chose() {
        if !require_host_tools(&["tar"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        let out = tmp.path().join("out");
        let rootfs_tar = tmp.path().join("rootfs.tar");
        make_rootfs_tar(tmp.path(), &rootfs_tar);
        let idb = tmp.path().join("idbloader.img");
        let itb = tmp.path().join("u-boot.itb");
        std::fs::write(&idb, b"IDBLOADER-PAYLOAD").unwrap();
        std::fs::write(&itb, b"UBOOT-ITB-PAYLOAD").unwrap();

        let build = small_rk1_build("fit+20%");
        let opts = ImageOptions {
            rootfs_tar: &rootfs_tar,
            boot: BootPayload::RockchipRkbin {
                idbloader: &idb,
                uboot_itb: &itb,
            },
            out_dir: &out,
            stem: "turing-rk1-forky",
            work_dir: &work,
            rootfs_label: "rootfs",
            identity: ImageIdentity::derive("test-seed", "turing-rk1"),
            compress: &[],
            keep_raw: false,
            jobs: None,
        };
        let sink = |_: crate::event::Event| {};
        let arts = build_image(pair_of(&build), &opts, &sink).unwrap();
        let ImageOutput::Combined { image } = &arts.output else {
            panic!("expected combined, got {:?}", arts.output)
        };

        let len = std::fs::metadata(image).unwrap().len();
        let bytes = std::fs::read(image).unwrap();
        // The boot region is untouched by the inversion.
        let at = |off: usize, tag: &[u8]| assert_eq!(&bytes[off..off + tag.len()], tag);
        at(32 * 1024, b"IDBLOADER-PAYLOAD");
        at(8 * 1024 * 1024, b"UBOOT-ITB-PAYLOAD");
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
        // End-to-end (Linux only): ferrosys ext4 format + GPT + splices.
        if !require_host_tools(&["tar"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        let out = tmp.path().join("out");
        let rootfs_tar = tmp.path().join("rootfs.tar");
        make_rootfs_tar(tmp.path(), &rootfs_tar);
        // Distinctive payloads to find at their offsets.
        let idb = tmp.path().join("idbloader.img");
        let itb = tmp.path().join("u-boot.itb");
        std::fs::write(&idb, b"IDBLOADER-PAYLOAD").unwrap();
        std::fs::write(&itb, b"UBOOT-ITB-PAYLOAD").unwrap();

        // 192 MiB total: rootfs at 16 MiB leaves ~176 MiB — above the geometry's
        // 128 MiB rootfs minimum, small enough to format quickly.
        let build = small_rk1_build("192MiB");
        let opts = ImageOptions {
            rootfs_tar: &rootfs_tar,
            boot: BootPayload::RockchipRkbin {
                idbloader: &idb,
                uboot_itb: &itb,
            },
            out_dir: &out,
            stem: "turing-rk1-forky",
            work_dir: &work,
            rootfs_label: "rootfs",
            identity: ImageIdentity::derive("test-seed", "turing-rk1"),
            compress: &[],
            keep_raw: false,
            jobs: None,
        };
        let sink = |_: crate::event::Event| {};
        let arts = build_image(pair_of(&build), &opts, &sink).unwrap();
        let image = match &arts.output {
            ImageOutput::Combined { image } => image.clone(),
            other => panic!("expected combined, got {other:?}"),
        };
        assert!(arts.compressed.is_empty());

        // Whole-disk image is exactly the resolved size.
        assert_eq!(std::fs::metadata(&image).unwrap().len(), 192 * 1024 * 1024);

        // Payloads land at their raw-gap byte offsets.
        let bytes = std::fs::read(&image).unwrap();
        let at = |off: usize, tag: &[u8]| assert_eq!(&bytes[off..off + tag.len()], tag);
        at(32 * 1024, b"IDBLOADER-PAYLOAD");
        at(8 * 1024 * 1024, b"UBOOT-ITB-PAYLOAD");
        // Protective MBR signature at 0x1FE.
        assert_eq!(&bytes[510..512], &[0x55, 0xAA]);

        // The formatted filesystem must not claim more blocks than its GPT
        // partition has — a filesystem larger than its device is "bad geometry:
        // block count N exceeds size of device" and will not mount. The geometry
        // sizes the filesystem to exactly the partition; assert the on-disk
        // superblock agrees.
        let ImageSize::Fixed(total) = parse_image_size(&image_of(&build).image_size).unwrap()
        else {
            unreachable!("the fixture names an explicit size")
        };
        let geom = Geometry::resolve(&build.boot, None, total).unwrap();
        let blocks_count = blocks_of_ext4_at(&image, 16 * 1024 * 1024);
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
        if crate::hosttool::have("sfdisk") {
            let o = Command::new("sfdisk")
                .arg("-d")
                .arg(&image)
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
        use std::os::unix::fs::PermissionsExt;
        if !require_host_tools(&["tar"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let rootfs_tar = tmp.path().join("rootfs.tar");
        let esp_files: [(&str, &[u8]); 3] = [
            ("/boot/efi/EFI/BOOT/BOOTAA64.EFI", b"MZ-REMOVABLE"),
            ("/boot/efi/EFI/debian/grubaa64.efi", b"MZ-REMOVABLE"),
            (
                "/boot/efi/dtb/rockchip/rk3588-turing-rk1.dtb",
                b"\xd0\x0d\xfe\xed",
            ),
        ];
        make_rootfs_tar_with(tmp.path(), &rootfs_tar, &[]);
        // Root's modes, as the customize step leaves them: the only ones FAT records.
        let root = tmp.path().join("rootfs");
        for (path, content) in esp_files {
            let dest = root.join(path.trim_start_matches('/'));
            std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
            std::fs::write(&dest, content).unwrap();
        }
        for dir in [
            "boot",
            "boot/efi",
            "boot/efi/EFI",
            "boot/efi/EFI/BOOT",
            "boot/efi/EFI/debian",
            "boot/efi/dtb",
            "boot/efi/dtb/rockchip",
        ] {
            std::fs::set_permissions(root.join(dir), std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }
        for (path, _) in esp_files {
            std::fs::set_permissions(
                root.join(path.trim_start_matches('/')),
                std::fs::Permissions::from_mode(0o644),
            )
            .unwrap();
        }
        let status = Command::new("tar")
            .args(["--owner=0", "--group=0", "--numeric-owner", "-C"])
            .arg(&root)
            .arg("-cf")
            .arg(&rootfs_tar)
            .arg(".")
            .status()
            .unwrap();
        assert!(status.success());
        let idb = tmp.path().join("idbloader.img");
        let itb = tmp.path().join("u-boot.itb");
        std::fs::write(&idb, b"IDBLOADER-PAYLOAD").unwrap();
        std::fs::write(&itb, b"UBOOT-ITB-PAYLOAD").unwrap();

        let mut build = resolve_recipe(
            &repo_root(),
            "turing-rk1/forky",
            &Overrides {
                loader: Some(boot2deb_core::model::Loader::Efi),
                ..Overrides::default()
            },
        )
        .unwrap();
        // 16 MiB of raw gap, the 128 MiB ESP, and the 128 MiB rootfs minimum.
        build.image.as_mut().unwrap().image_size = "320MiB".into();
        let out = tmp.path().join("out");
        let opts = ImageOptions {
            rootfs_tar: &rootfs_tar,
            boot: BootPayload::RockchipRkbin {
                idbloader: &idb,
                uboot_itb: &itb,
            },
            out_dir: &out,
            stem: "turing-rk1-efi",
            work_dir: &tmp.path().join("work"),
            rootfs_label: "rootfs",
            identity: ImageIdentity::derive("test-seed", "turing-rk1"),
            compress: &[],
            keep_raw: false,
            jobs: None,
        };
        let sink = |_: crate::event::Event| {};
        let arts = build_image(pair_of(&build), &opts, &sink).unwrap();
        let ImageOutput::Combined { image } = &arts.output else {
            panic!("expected a combined image");
        };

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
        assert_eq!(esp_entry.partuuid, esp_id.to_string());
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
        let mut retired = retire_stale_outputs(out, "p", &[gz.as_path()]).unwrap();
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

    #[test]
    fn compression_deletes_the_raw_image_unless_kept() {
        // End-to-end (Linux only): compress, then confirm the raw is dropped and
        // only the .xz remains, and that --keep-raw retains it.
        if !require_host_tools(&["tar"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let rootfs_tar = tmp.path().join("rootfs.tar");
        make_rootfs_tar(tmp.path(), &rootfs_tar);
        let idb = tmp.path().join("idbloader.img");
        let itb = tmp.path().join("u-boot.itb");
        std::fs::write(&idb, b"IDB").unwrap();
        std::fs::write(&itb, b"ITB").unwrap();
        let sink = |_: crate::event::Event| {};

        let run = |out: &Path, keep_raw: bool| {
            let opts = ImageOptions {
                rootfs_tar: &rootfs_tar,
                boot: BootPayload::RockchipRkbin {
                    idbloader: &idb,
                    uboot_itb: &itb,
                },
                out_dir: out,
                stem: "turing-rk1-forky",
                work_dir: &out.join("work"),
                rootfs_label: "rootfs",
                identity: ImageIdentity::derive("test-seed", "turing-rk1"),
                compress: &[ImageCompression::Xz],
                keep_raw,
                jobs: None,
            };
            {
                let b = small_rk1_build("192MiB");
                build_image(pair_of(&b), &opts, &sink).unwrap()
            }
        };

        // Default: raw deleted, only .xz remains.
        let out = tmp.path().join("out-default");
        let arts = run(&out, false);
        assert!(arts.raw_removed);
        assert_eq!(arts.compressed.len(), 1);
        assert!(arts.compressed[0].path.exists());
        match &arts.output {
            ImageOutput::Combined { image } => assert!(!image.exists(), "raw should be gone"),
            other => panic!("expected combined, got {other:?}"),
        }

        // --keep-raw: both the raw and the .xz survive.
        let out = tmp.path().join("out-keep");
        let arts = run(&out, true);
        assert!(!arts.raw_removed);
        assert!(arts.compressed[0].path.exists());
        match &arts.output {
            ImageOutput::Combined { image } => assert!(image.exists(), "raw should be kept"),
            other => panic!("expected combined, got {other:?}"),
        }
    }

    #[test]
    fn two_containers_both_land_and_name_the_same_source() {
        // `--compress xz,gz`: one raw image, two artifacts, each recording the raw
        // image it came from so a consumer can group them without counting.
        if !require_host_tools(&["tar"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let rootfs_tar = tmp.path().join("rootfs.tar");
        make_rootfs_tar(tmp.path(), &rootfs_tar);
        let idb = tmp.path().join("idbloader.img");
        let itb = tmp.path().join("u-boot.itb");
        std::fs::write(&idb, b"IDB").unwrap();
        std::fs::write(&itb, b"ITB").unwrap();
        let out = tmp.path().join("out");
        let opts = ImageOptions {
            rootfs_tar: &rootfs_tar,
            boot: BootPayload::RockchipRkbin {
                idbloader: &idb,
                uboot_itb: &itb,
            },
            out_dir: &out,
            stem: "turing-rk1-forky",
            work_dir: &out.join("work"),
            rootfs_label: "rootfs",
            identity: ImageIdentity::derive("test-seed", "turing-rk1"),
            compress: &[ImageCompression::Xz, ImageCompression::Gz],
            keep_raw: false,
            jobs: None,
        };
        let sink = |_: crate::event::Event| {};
        let b = small_rk1_build("192MiB");
        let arts = build_image(pair_of(&b), &opts, &sink).unwrap();

        assert_eq!(arts.compressed.len(), 2);
        // Request order is preserved, so the first entry is the preferred container.
        assert_eq!(arts.compressed[0].format, ImageCompression::Xz);
        assert_eq!(arts.compressed[1].format, ImageCompression::Gz);
        assert_eq!(arts.compressed[0].source, arts.compressed[1].source);
        for c in &arts.compressed {
            assert!(c.path.exists(), "{} missing", c.path.display());
            assert!(c.path.to_string_lossy().ends_with(c.format.extension()));
        }
        // The raw is still dropped: it is derivable from either container.
        assert!(arts.raw_removed);
    }

    #[test]
    fn split_layout_emits_bootloader_and_rootfs_images() {
        if !require_host_tools(&["tar"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let rootfs_tar = tmp.path().join("rootfs.tar");
        make_rootfs_tar(tmp.path(), &rootfs_tar);
        let idb = tmp.path().join("idbloader.img");
        let itb = tmp.path().join("u-boot.itb");
        std::fs::write(&idb, b"IDB").unwrap();
        std::fs::write(&itb, b"ITB").unwrap();

        let mut build = small_rk1_build("192MiB");
        build.layout = Layout::Split;
        let opts = ImageOptions {
            rootfs_tar: &rootfs_tar,
            boot: BootPayload::RockchipRkbin {
                idbloader: &idb,
                uboot_itb: &itb,
            },
            out_dir: &tmp.path().join("out"),
            stem: "turing-rk1-forky",
            work_dir: &tmp.path().join("work"),
            rootfs_label: "rootfs",
            identity: ImageIdentity::derive("test-seed", "turing-rk1"),
            compress: &[],
            keep_raw: false,
            jobs: None,
        };
        let sink = |_: crate::event::Event| {};
        let arts = build_image(pair_of(&build), &opts, &sink).unwrap();
        match &arts.output {
            ImageOutput::Split { bootloader, rootfs } => {
                // Bootloader image is gap-sized with the payloads at their offsets.
                let boot = std::fs::read(bootloader).unwrap();
                assert_eq!(boot.len() as u64, 16 * 1024 * 1024);
                assert_eq!(&boot[32 * 1024..32 * 1024 + 3], b"IDB");
                assert_eq!(&boot[8 * 1024 * 1024..8 * 1024 * 1024 + 3], b"ITB");
                // Rootfs image is full-size with the ext4 magic, no bootloader in the gap.
                let rf = std::fs::metadata(rootfs).unwrap().len();
                assert_eq!(rf, 192 * 1024 * 1024);
                let rfbytes = std::fs::read(rootfs).unwrap();
                assert_eq!(&rfbytes[32 * 1024..32 * 1024 + 3], b"\0\0\0"); // gap empty
                assert!(blocks_of_ext4_at(rootfs, 16 * 1024 * 1024) > 0);
            }
            other => panic!("expected split, got {other:?}"),
        }
    }
}
