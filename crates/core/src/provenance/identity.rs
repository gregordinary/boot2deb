//! The image's account of itself, written into the rootfs it describes.

use crate::lock::Lock;
use crate::model::ImageBuild;
use serde::{Deserialize, Serialize};

/// Banner prepended to a serialized [`SystemIdentity`].
const IDENTITY_BANNER: &str = "\
# boot2deb image identity. Written at build time, and read by tools that operate on
# this system from outside it — including when it cannot be booted or mounted.
#
# Contains no secret. The build's provenance manifest holds the full pin list and stays
# with the build; the first-boot password is in a private file beside it. Neither ships
# inside the image.
";

/// Schema version of [`SystemIdentity`]. Bumped when a field changes meaning or is
/// removed; adding an optional field does not bump it.
const IDENTITY_VERSION: u32 = 1;

/// The image's account of itself, written into the rootfs at
/// `/etc/boot2deb/image.toml`.
///
/// This is what an image tells a tool that operates on it **from outside**. That is a
/// rescue tool reading the disk from other media, quite possibly without mounting it,
/// and on a machine that is not this board. It ships *inside* the image because the
/// image is all such a tool has.
///
/// It is deliberately a **subset** of
/// [`ProvenanceManifest`](super::ProvenanceManifest) rather than the same
/// document. The manifest records who can reach the image's account and with which
/// keys. That is the build's record to keep, not the image's to publish to every reader of
/// its disk.
///
/// The manifest also contains the solved-manifest digest, which *cannot* be here. That
/// digest is an output of the rootfs bootstrap. It is therefore not yet known when the
/// file being described is written into the rootfs it describes.
///
/// Most fields below are recoverable from the disk by other means. They exist so a
/// reader can cross-check what it inferred against what the image claims.
///
/// [`board`](IdentityImage::board) is the exception, and the reason the file exists at
/// all. The depthcharge board profile is not derivable from the image.
/// `depthchargectl` normally recovers it by reading the *running* board's HWID and
/// device-tree compatibles, which is exactly what a tool running somewhere else cannot
/// do.
///
/// [`version`](Self::version) makes this a stable wire format. It is parsed by programs
/// versioned independently of boot2deb. A reader must therefore be able to tell which
/// schema it is looking at, and must tolerate fields it does not know.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemIdentity {
    /// Schema version of this document. Declared first so it serializes ahead of every
    /// `[table]`, which TOML requires of a top-level scalar.
    pub version: u32,
    /// What this system is.
    pub image: IdentityImage,
    /// The kernel it boots, and how a new one is put in place.
    pub kernel: IdentityKernel,
    /// Present only on an image `press` re-assembled, with tree additions or a fresh
    /// identity: how it differs from the recipe's canonical artifact. Absent on every
    /// image a build emits, so its absence says "this file is the artifact".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pressed: Option<IdentityPressed>,
}

/// The `[pressed]` table: a re-assembled image's account of how it differs from the
/// recipe's canonical artifact.
///
/// A pressed image is **derived, not canonical**. `reproduce` reproduces builds, and
/// the recipe's artifacts and provenance stay untouched. This table is therefore
/// the derived file's only record of its own ancestry. It lists what was added
/// *by kind and destination*, never by content: no file bodies, no seed values.
/// (The seed partition is deliberately not summarized here either. It is
/// self-describing and `boot2deb seed` can rewrite it later without touching the
/// filesystem, so a copy here would go stale.)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityPressed {
    /// The artifact stem this image derives from (e.g. `turing-rk1-forky`), which
    /// says whose artifacts were re-assembled.
    pub source: String,
    /// Whether the press drew this image's identifiers for it alone instead of keeping
    /// the ones every build of the recipe derives.
    ///
    /// When true, the GPT disk GUID, the root PARTUUID, the ext4 UUID, the seed serial and
    /// the kernel-slot GUIDs all differ from the recipe's. A reader holding the disk to
    /// the identifiers the recipe derives takes this as the reason they do not match.
    /// Written only when true.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fresh_identity: bool,
    /// Destination paths of `--copy` additions, in the tree's own absolute form.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub copies: Vec<String>,
    /// File names of `--deb` packages staged for first-boot installation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub debs: Vec<String>,
    /// File name of the `--embed-image` artifact included for a later
    /// install-to-internal-storage, when one was embedded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedded_image: Option<String>,
}

/// What the system is. It is the resolved build point, minus every value that is either
/// meaningless on a device or must not leave the build host.
///
/// Four things are omitted deliberately, each for its own reason:
///
/// - The first-boot credential, which is a secret.
/// - The toolchain identity, which is a property of the build host rather than the
///   board.
/// - `image_size`, which the first-boot resize supersedes.
/// - The locale, timezone and keymap, which are already queryable from the system
///   itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityImage {
    /// Device name.
    pub device: String,
    /// Human-readable board description.
    pub description: String,
    /// Target architecture.
    pub arch: String,
    /// Target SoC.
    pub soc: String,
    /// Selected boot method. A reader detects this from the disk, so the value here is
    /// a cross-check. A disagreement is itself worth reporting.
    pub boot_method: String,
    /// The depthcharge board profile the kernel partition was signed for. **The one
    /// field here that is not recoverable from the disk**, and what an off-board
    /// `depthchargectl --board` needs. Absent under a boot method with no board profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board: Option<String>,
    /// The [`Bl31Provider`](crate::model::Bl31Provider) of the bootloader built with
    /// this image (`rkbin` or `tfa`). A reader cannot tell the two apart from the
    /// rootfs, and on `split` the bootloader is not even on the same medium. Absent
    /// under a boot method that builds no u-boot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bl31: Option<String>,
    /// The [distro layer](crate::distro::DistroLayer) the image was built from, such
    /// as `debian`. `/etc/os-release` says the same thing on the disk itself. This is
    /// the build's account of it, and a disagreement is worth reporting.
    pub distro: String,
    /// The suite, as the distribution's archive writes it.
    pub suite: String,
    /// Selected rootfs features (empty for a plain base image).
    pub features: Vec<String>,
    /// Image layout (`combined` / `split`). On `split` the boot payload and the root
    /// filesystem live on *different media*. A reader that finds no bootloader beside
    /// this rootfs is therefore looking at an expected state, not a fault.
    pub layout: String,
    /// What starts the kernel (`extlinux` / `efi`). It tells a reader where the boot
    /// configuration lives: an extlinux menu on the rootfs, or GRUB on an EFI system
    /// partition beside it. Absent under a boot method whose firmware loads the kernel
    /// itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader: Option<String>,
    /// Image hostname.
    pub hostname: String,
}

impl IdentityImage {
    /// What the image of `ib` is. The provenance manifest records the same values.
    pub(super) fn of(ib: ImageBuild) -> Self {
        IdentityImage {
            device: ib.build.device.clone(),
            description: ib.build.description.clone(),
            arch: ib.build.arch.to_string(),
            soc: ib.build.soc.to_string(),
            boot_method: ib.build.boot_method.to_string(),
            board: ib.build.depthcharge_boot().map(|b| b.board.clone()),
            bl31: ib.build.rkbin_boot().map(|b| b.bl31.provider().to_string()),
            distro: ib.build.distro.name.clone(),
            suite: ib.image.suite.clone(),
            features: ib.image.features.clone(),
            layout: ib.build.layout.to_string(),
            loader: ib.image.loader.as_ref().map(|l| l.loader().to_string()),
            hostname: ib.image.hostname.clone(),
        }
    }
}

/// The kernel the image boots, and the fact that decides how a new one is put in place.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityKernel {
    /// Kernel definition id.
    pub id: String,
    /// `mainline`, `vendor`, or `distro-package`. This is the reason the section exists.
    /// It is what tells an outside tool how a kernel upgrade gets here. A distro kernel
    /// arrives through `apt`. A compiled one is a `.deb` that somebody has to hand it.
    pub flavor: String,
    /// The kernel package a distro-package build installs. Absent for a compiled kernel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    /// The pinned kernel ref. Absent for a distro-package kernel, which is not fetched
    /// from git at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    /// The exact kernel commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// The patch series applied to that kernel, in order. They are the difference
    /// between two boards running the same kernel version and having different hardware
    /// working. They therefore belong on the device, rather than only in the build's
    /// records. Empty when the kernel applied no series.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub patch_series: Vec<String>,
}

/// Assemble the image's on-device [`SystemIdentity`] from the resolved build and its
/// lock. Pure, with no I/O.
///
/// Unlike [`assemble`](super::assemble) this takes no [`BuildFacts`](super::BuildFacts).
/// That is what makes the document possible at all. Every value here is known *before* the rootfs is bootstrapped, so it
/// can be staged into the rootfs it describes.
///
/// The provenance manifest cannot be. Its solved-manifest digest is produced by the
/// bootstrap it would have to be written into.
pub fn system_identity(ib: ImageBuild, lock: &Lock) -> SystemIdentity {
    let kernel = &ib.image.kernel;
    SystemIdentity {
        version: IDENTITY_VERSION,
        image: IdentityImage::of(ib),
        kernel: IdentityKernel {
            // From the resolved build, so they are recorded even for a kernel the lock
            // pins no commit for.
            id: kernel.id().to_string(),
            flavor: kernel.flavor().to_string(),
            package: kernel.package().map(str::to_string),
            reference: lock.kernel.as_ref().map(|k| k.reference.clone()),
            commit: lock.kernel.as_ref().map(|k| k.commit.clone()),
            patch_series: lock
                .kernel
                .as_ref()
                .and_then(|k| k.patches.as_ref())
                .map(|p| p.series.clone())
                .unwrap_or_default(),
        },
        // Every image a build emits is the canonical artifact; only a `press`
        // re-assembly sets this.
        pressed: None,
    }
}

impl SystemIdentity {
    /// Serialize to the canonical form: the banner followed by the TOML body.
    pub fn to_toml_string(&self) -> Result<String, crate::ConfigError> {
        crate::error::render_toml("image identity", self, IDENTITY_BANNER)
    }

    /// Read an image identity back from its serialized form. The banner is a TOML
    /// comment, so the canonical document parses as-is.
    ///
    /// Unknown keys are ignored, which is the tolerance
    /// [`version`](Self::version) exists to make safe. A reader of an older schema
    /// accepts a document a newer boot2deb wrote, and decides from `version` whether
    /// it understands it.
    ///
    /// # Errors
    ///
    /// [`ConfigError::Parse`](crate::ConfigError::Parse) when the text is not an
    /// identity document. `path` is the file to report in that error, and is not read
    /// from.
    pub fn from_toml_str(text: &str, path: &str) -> Result<Self, crate::ConfigError> {
        crate::error::parse_toml(text, path)
    }
}
