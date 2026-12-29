//! Provenance manifest: the resolved build point plus every pin, joined into one
//! document. It records exactly what went into this image, for support and security
//! response.
//!
//! Pure: a deterministic join of values the [`Lock`] and [`ImageBuild`] already
//! hold, plus the build-time facts the engine supplies ([`BuildFacts`]). Those are the
//! solved manifest's content hash and package count, and the host/cross identity. They
//! also include the filesystem contract, the sandbox profile every build command ran
//! under, and who can reach the image's default account. The generated first-boot
//! password is not among them: it is written to a private document of its own
//! ([`crate::credential`]), and this one contains no secret.
//!
//! So the assembly and its canonical TOML form are unit-testable without a build. It is
//! a join of pins the build already computes, rather than new tracking. License and
//! SBOM data comes with the Debian packages themselves, and is out of scope.
//!
//! The document reads back as well as it writes
//! ([`ProvenanceManifest::from_toml_str`], [`SystemIdentity::from_toml_str`]). That is
//! how a command answers a question about a build it did not run. It is also how a
//! program outside boot2deb reads an image's account of itself.

use crate::lock::Lock;
use crate::model::ImageBuild;
use crate::pins::{BlobPin, SourcePin};
use crate::sources::PinForm;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

mod filesystem;
mod identity;
mod sandbox;

pub use filesystem::{FilesystemGeometry, FilesystemProvenance};
pub use identity::{
    system_identity, IdentityImage, IdentityKernel, IdentityPressed, SystemIdentity,
};
pub use sandbox::*;

/// Banner prepended to a serialized provenance manifest.
const BANNER: &str = "\
# boot2deb provenance manifest: the resolved build point + every pin.
# Emitted per built image. Contains no secret: the first-boot password is in the
# image's private <stem>.credentials.toml beside it, and nowhere else.
";

/// The build-time facts the engine supplies to [`assemble`], beyond the [`Lock`]
/// and [`ImageBuild`]. Those are the host/cross identity and the solved manifest's digest
/// and size, among others.
///
/// The engine supplies these because they are side effects (hashing the manifest, reading
/// the formatter's record) that the pure core does not perform. The generated first-boot
/// password is deliberately not one of them, so no manifest can contain it.
pub struct BuildFacts<'a> {
    /// Detected build-host architecture (e.g. `x86_64`, `arm64`).
    pub host_arch: &'a str,
    /// Whether the build was cross-arch (host arch ≠ target arch).
    pub cross: bool,
    /// Filename of the published solved package manifest, beside the manifest being
    /// assembled in the artifact directory.
    pub manifest: &'a str,
    /// Lowercase-hex sha256 of that manifest, the same content the lock's
    /// `[rootfs].manifest_sha256` pins.
    pub manifest_sha256: &'a str,
    /// Number of installed packages the solved manifest pins.
    pub package_count: usize,
    /// The whole-disk size the image node laid out, in bytes. Engine-owned because a
    /// fitted `image_size` is decided by the format rather than by the recipe.
    pub image_bytes: u64,
    /// Filename of the published plan document, beside the manifest in the artifact
    /// directory. Engine-owned: the document is what the provisioner resolved.
    pub plan: &'a str,
    /// Lowercase-hex sha256 of that document's bytes as written. See
    /// [`RootfsProvenance::plan_sha256`] for why it is not taken from a re-rendering.
    pub plan_sha256: &'a str,
    /// The archive state the rootfs resolved against, one entry per configured
    /// repository in resolution order. Engine-owned, as the plan is: the values come
    /// from the provisioner library the engine links.
    pub archives: &'a [ArchiveProvenance],
    /// Default account name the image ships with.
    pub user: &'a str,
    /// boot2deb crate version that ran the build (`CARGO_PKG_VERSION`).
    pub builder_version: &'a str,
    /// Version of the sandbox and Debian provisioning library the build ran on
    /// (`ferroday-cage`). Engine-owned for the same reason [`archives`](Self::archives)
    /// is: the value comes from a library the engine links and the pure core does not.
    pub cage_version: &'a str,
    /// Short git commit of the boot2deb checkout that ran the build, or `None` when
    /// built outside a git checkout (e.g. from a source tarball).
    pub builder_commit: Option<&'a str>,
    /// Whether that checkout's sources differed from its commit at build time, or git
    /// could not tell. Only meaningful when `builder_commit` is `Some`.
    pub builder_dirty: bool,
    /// Short git commit of the *config tree* the build resolved from, or `None` when
    /// the config root is not a git checkout. A separate coordinate from
    /// `builder_commit`: one identifies the program, and this identifies the data it
    /// read.
    pub config_commit: Option<&'a str>,
    /// Whether that config tree had uncommitted changes at build time, or git could not
    /// tell. Only meaningful when `config_commit` is `Some`.
    pub config_dirty: bool,
    /// The on-disk contract the rootfs filesystem was formatted to. The engine supplies
    /// it because the values come from the formatter it links, which the pure core
    /// does not depend on.
    pub filesystem: FilesystemProvenance,
    /// The checks the image node ran over the finished rootfs filesystem, in order.
    /// They are reported by the node that ran them rather than re-probed here, so the
    /// record cannot disagree with what happened. See [`VerificationProvenance`].
    pub rootfs_verified_with: &'a [String],
    /// The `qemu-user` interpreter the kernel's binfmt registration points to, `None`
    /// where nothing is interpreted or where the registration points to nothing
    /// readable. The engine supplies it: reading a binfmt registration is a host side
    /// effect.
    pub qemu: Option<QemuProvenance>,
    /// The build steps that restored their outputs from the artifact store rather than
    /// compiling them, in build order. Engine-owned because it is a fact about what this
    /// run did, read off the event stream rather than derived from the lock. See
    /// [`RestoredNode`].
    pub restored_nodes: &'a [RestoredNode],
    /// Every artifact the build emitted before this manifest, sized and hashed. Engine-owned
    /// because hashing a file is a side effect. See [`ProvenanceManifest::outputs`].
    pub outputs: &'a [crate::outputs::Output],
    /// The parallelism the build ran at. See [`ToolchainProvenance::jobs`].
    pub jobs: usize,
    /// The environment and mounts every sandboxed build command ran under. The engine
    /// supplies it for the same reason as [`filesystem`](Self::filesystem): the values are
    /// resolved by the sandbox library it links.
    pub sandbox: SandboxProvenance,
    /// The package set of the target-arch sandbox's base: the toolchain that compiled
    /// this build's media-accel `.deb`s. `None` when the build stood up no such
    /// sandbox, which is every build with no media-accel packages to compile.
    /// Engine-owned, as [`sandbox`](Self::sandbox) is.
    pub build_sandbox: Option<ProvisionedRootProvenance>,
    /// The package set of the cross root's base: the toolchain that compiled this
    /// build's kernel, u-boot and out-of-tree modules. `None` when the build compiled
    /// none of them. That is a board that installs Debian's kernel and boots its own
    /// firmware. It is also a rebuild whose every such artifact came back from the
    /// artifact cache. Engine-owned, as [`build_sandbox`](Self::build_sandbox) is.
    pub cross_sandbox: Option<ProvisionedRootProvenance>,
    /// The package set of the packaging root: the `dpkg` that archived the u-boot and
    /// kmod `.deb`s. `None` when the build archived none, which is a build whose every
    /// such artifact came back from the artifact cache. Engine-owned, as
    /// [`build_sandbox`](Self::build_sandbox) is.
    pub packaging_root: Option<ProvisionedRootProvenance>,
}

/// A provisioned root's identity and package set: what produced this build's `.deb`s.
///
/// One shape, three records, because the question is the same one asked of three trees:
///
/// - `[build_sandbox]` is the target-arch userland that *compiled* the media-accel
///   `.deb`s.
/// - `[cross_sandbox]` is the host-arch one that compiled the kernel, u-boot and
///   modules.
/// - `[packaging_root]` is the one whose `dpkg` *archived* the staged trees.
///
/// The `[rootfs]` block records what the image *contains*. These record what *produced*
/// the parts of it boot2deb built. They describe the roots that stood up **for this
/// run**. On a build that restored some node's outputs from the artifact store, they
/// therefore account for the compiled part alone. [`RestoredNode`] is what lists the
/// rest.
///
/// All are Debian trees resolved from the same mirrors, and no source pin covers these
/// three. Each base is a package set solved at bootstrap time. Without them the
/// compilers and the archiver behind every `.deb` in the image are unstated.
///
/// `[cross_sandbox]` in particular is where the compiler that produced the kernel's
/// bytes is recorded, which is why [`ToolchainProvenance`] contains no `cc`. A package
/// and its sha256 say more than a `--version` line, and cannot drift from the tree they
/// describe.
///
/// The package list itself lives in the referenced manifest rather than inline. It runs
/// to a few hundred entries, which as an array-of-tables would be the bulk of a document
/// meant to be read. Recorded the same way `[rootfs]` records its own, and for the same
/// reason.
///
/// Unlike the rootfs manifest, this one is a record and not a contract. Nothing pins it
/// in the lock and no later build is verified against it. A base is discarded and
/// re-bootstrapped whenever its manifest is absent, so the two never disagree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvisionedRootProvenance {
    /// Debian suite the base was bootstrapped for. It is the build's own for every
    /// root, though they need not agree. The target-arch sandbox exists only where there
    /// is an image suite. The cross and packaging roots fall back to the device's
    /// default for a build that resolves none.
    pub suite: String,
    /// Debian architecture of the base. It is the **target's** only for the target-arch
    /// sandbox, whose `dpkg-shlibdeps` must see the target's libraries.
    ///
    /// It is the **host's** for the cross root, which emits the target's objects but
    /// links nothing against its libraries. It is also the host's for the packaging
    /// root, which archives a staged tree. Both of those therefore run natively.
    pub architecture: String,
    /// Manifest filename, beside this document in the artifact directory.
    pub manifest: String,
    /// Lowercase-hex sha256 of that manifest file.
    pub manifest_sha256: String,
    /// Number of packages the manifest records.
    pub package_count: usize,
}

/// The resolved build point + every pin, joined into one document. Each
/// section is a flat table so the manifest reads cleanly and serializes to valid
/// TOML (scalars only, no nested tables within a section).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvenanceManifest {
    /// Resolved device / arch / suite / features build point.
    pub image: ImageProvenance,
    /// Which kernel the image has and how it was obtained. The pin of a compiled one is
    /// the `kernel` row of [`sources`](Self::sources).
    pub kernel: KernelProvenance,
    /// Rootfs suite + the content-pinned solved-manifest reference.
    pub rootfs: RootfsProvenance,
    /// The target-arch sandbox base that compiled this build's media-accel `.deb`s.
    /// Absent when the build compiled none, so no such sandbox was stood up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_sandbox: Option<ProvisionedRootProvenance>,
    /// The cross root base that compiled this build's kernel, u-boot and out-of-tree
    /// modules. Absent when the build compiled none of them, so no such root was stood
    /// up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cross_sandbox: Option<ProvisionedRootProvenance>,
    /// The packaging root whose `dpkg` archived this build's u-boot and kmod `.deb`s.
    /// Absent when the build archived none. Every such artifact was then restored from the
    /// artifact cache, so no root was provisioned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub packaging_root: Option<ProvisionedRootProvenance>,
    /// The on-disk contract the rootfs filesystem was formatted to: the one
    /// determinant of the image's bytes that no source pin covers.
    pub filesystem: FilesystemProvenance,
    /// Which checks the finished rootfs filesystem passed before it shipped.
    pub verification: VerificationProvenance,
    /// Build host / toolchain identity.
    pub toolchain: ToolchainProvenance,
    /// Which boot2deb produced the image, which is the builder axis of provenance.
    pub built_with: BuiltWithProvenance,
    /// Who can reach the image's default account, and what reaching root costs them.
    /// Contains no secret ([`CredentialsProvenance`]).
    pub credentials: CredentialsProvenance,
    /// How every sandboxed build command is rooted, who it is, what it can reach, and
    /// what confines it. See [`SandboxProvenance`] for what the three keys record
    /// between them. Its own nested lists are arrays-of-tables, so it is declared after
    /// every plain `[section]` struct.
    pub sandbox: SandboxPosture,
    /// The environment every sandboxed build command has, variable name to value.
    /// boot2deb declares it in full rather than composing over the sandbox library's
    /// base, so this is the whole of what a compile sees. Declared after the last
    /// `[section]` struct and before the arrays-of-tables, since it serializes as a
    /// table itself. See [`SandboxProvenance`] for what the three keys record.
    pub sandbox_env: BTreeMap<String, String>,
    /// The archive state the rootfs resolved against, one entry per configured
    /// repository in the order the resolve saw them. An entry's position is therefore
    /// the index the published plan document's packages name. Empty for a build whose
    /// rootfs stage did not run, which is an `--stage image` re-run over an existing
    /// tar. Declared with the other arrays-of-tables. See [`ArchiveProvenance`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub archives: Vec<ArchiveProvenance>,
    /// One row per source the lock pins: the kernel, the firmware, the media stack, each
    /// out-of-tree module and each application. Each row has the clone URL, the ref and the
    /// commit, so the document alone is enough to fetch every tree again.
    ///
    /// The rows are the lock's own ([`Lock::source_pins`]), in its order. Declared with the
    /// other arrays-of-tables. See [`SourceProvenance`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<SourceProvenance>,
    /// One row per prebuilt firmware file the image boots through, each with its sha256.
    /// The files are rkbin's, or the GPU firmware on a Raspberry Pi's boot volume. The
    /// repository and commit are the `rkbin` or `gpu-firmware` row of
    /// [`sources`](Self::sources). Empty for a board whose firmware is its own.
    ///
    /// A `--blobs-dir` build reads the files from a local directory instead. It checks them
    /// against the same hashes, so the bytes are that commit's either way.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blobs: Vec<BlobPin>,
    /// Pre-built `extra_debs` pulled from outside the Debian mirror,
    /// each content-pinned by sha256.
    /// Omitted when none. Declared with the other arrays-of-tables.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_debs: Vec<crate::model::ExtraDeb>,
    /// One row per build step whose outputs this run restored from the Tier-2 artifact
    /// store instead of compiling, in the order the build ran them. Empty when the build
    /// compiled everything it shipped.
    ///
    /// Without it the three provisioned-root blocks read as a claim about every `.deb`
    /// in the image. That is true only for a build that compiled them all. See
    /// [`RestoredNode`]. Declared with the other arrays-of-tables.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub restored_nodes: Vec<RestoredNode>,
    /// Every artifact the build emitted, with its size and sha256, sorted by file name.
    ///
    /// The inputs above say what went into the image. This says what came out, and it
    /// is what `reproduce` judges a rebuild against, output by output (see
    /// [`crate::outputs`]). The rows are taken from the build's own artifact events, so
    /// they list exactly what it wrote. This manifest and the bills of materials are not
    /// rows, since they describe the outputs. Declared with the other arrays-of-tables.
    pub outputs: Vec<crate::outputs::Output>,
    /// Every mount a sandboxed build command runs under, in the order the sandbox
    /// establishes them. It is the half of the sandbox profile no other accessor
    /// reports, down to the `/dev` device nodes and symlinks. Declared last, with the other
    /// arrays-of-tables. See [`SandboxProvenance`].
    pub sandbox_mounts: Vec<SandboxMount>,
}

/// One build-graph node whose outputs this run did not produce, for the manifest's
/// `[[restored_nodes]]` list.
///
/// Every other record here describes what went into this image. This one says what
/// those cannot: *which parts of it this build made*.
///
/// A node whose outputs came back whole from the Tier-2 artifact store was compiled by
/// an earlier run. That run's root is not necessarily the one `[build_sandbox]`,
/// `[cross_sandbox]` and `[packaging_root]` name, since those describe the roots that
/// stood up *for this run*.
///
/// A build that restores every node omits the root blocks entirely, so the two agree by
/// construction. A **mixed** build is why this list exists. There the blocks are present
/// and describe only the part that was compiled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoredNode {
    /// The build step, as in the event stream (`kernel`, `uboot`, `userspace`,
    /// `ffmpeg`).
    pub step: String,
    /// `restored` when every one of the step's outputs came from the store, `partly
    /// restored` when it restored some and compiled the rest. Only the
    /// second leaves the root blocks describing part of the step.
    pub outcome: String,
}

/// The kernel an image has: which definition, and where the kernel comes from.
///
/// Recorded from the resolved build, so it is there for a distribution's kernel too, which
/// the lock pins no commit for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KernelProvenance {
    /// Kernel definition id.
    pub id: String,
    /// `mainline`, `vendor` or `distro-package`. It is what tells a reader whether to
    /// expect a `kernel` row among the sources or a package.
    pub flavor: String,
    /// The package a distro-package kernel is installed as (`linux-image-armmp`). Its
    /// version and hash are in the solved package manifest, like every other package's.
    /// Absent for a compiled kernel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
}

/// One pinned source of an image, for the manifest's `[[sources]]` list: the lock's row,
/// and the form of its pin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceProvenance {
    /// The pin, as the lock has it.
    #[serde(flatten)]
    pub pin: SourcePin,
    /// Whether the pin rests on a named ref or on a bare commit. It is the part of
    /// durability that can be read without a network. `verify-sources` asks the remote for
    /// the rest. Absent for a source the build does not fetch from git
    /// ([`PinKind::is_fetched_from_git`](crate::pins::PinKind::is_fetched_from_git)).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub form: Option<PinForm>,
}

impl From<SourcePin> for SourceProvenance {
    fn from(pin: SourcePin) -> Self {
        let form = pin
            .commit
            .as_deref()
            .filter(|_| pin.kind.is_fetched_from_git())
            .map(|commit| PinForm::classify(&pin.reference, commit));
        SourceProvenance { pin, form }
    }
}

/// The resolved build point (from [`ImageBuild`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageProvenance {
    /// What the image is, exactly as its own identity document states it.
    #[serde(flatten)]
    pub identity: IdentityImage,
    /// Image size as the recipe authored it, such as `4G` or `fit+20%`.
    pub image_size: crate::size::ImageSize,
    /// The whole-disk size the build realized, in bytes.
    ///
    /// Recorded beside the authored string, because the two answer different questions
    /// once a size can be *measured*. `fit+20%` states the rule rather than the result,
    /// so on its own it leaves "how large is this image" unanswerable from the manifest.
    ///
    /// For a stated size the two agree. A disagreement
    /// would mean the geometry did not lay out what the recipe asked for.
    ///
    /// This is the disk, not the filesystem. `[filesystem.geometry]` records the ext4
    /// that sits in the rootfs partition. That is smaller by the boot region ahead of it
    /// and the backup GPT behind it.
    pub image_bytes: u64,
    /// The `LANG` the image boots with.
    pub locale: String,
    /// Every locale compiled into the image. A reader can then tell, without booting
    /// it, which locales this image can be switched to with no network.
    pub locales_generate: Vec<String>,
    /// The `tzdata` zone the image's `/etc/localtime` points at.
    pub timezone: String,
    /// The NTP servers the image prefers. Empty is the common case, and means the image
    /// configures none and uses its distribution's own servers.
    ///
    /// That is worth being able to tell apart from a configured server after the fact. A
    /// board that came up with the wrong time was asking *something*, and this says what.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ntp_servers: Vec<String>,
    /// The console keyboard layout, when the board has a keyboard. Absent on a
    /// headless board, which ships Debian's default rather than a configured one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keymap: Option<String>,
}

/// The rootfs suite plus the content-pinned solved-manifest reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootfsProvenance {
    /// The suite, as the distribution's archive writes it.
    pub suite: String,
    /// The published solved manifest's filename, beside this document.
    pub manifest: String,
    /// sha256 of that manifest file, which the lock pins too.
    pub manifest_sha256: String,
    /// Number of installed packages the manifest pins.
    pub package_count: usize,
    /// The published plan document's filename, beside this manifest.
    pub plan: String,
    /// Lowercase-hex sha256 of that document, as it was written.
    ///
    /// The digest of the bytes on disk rather than of a re-rendering. A document
    /// contains fields the writer that produced it knew and a later reader might not.
    /// A round trip through this builder re-emits those after the ones it does
    /// know, rather than where they were.
    ///
    /// So the file is the artifact and this is its digest. Re-rendering to check it
    /// would be checking a different document.
    pub plan_sha256: String,
    /// The `SOURCE_DATE_EPOCH` the rootfs was built under, in Unix seconds: the lock's
    /// [`source_date_epoch`](crate::lock::RootfsPin::source_date_epoch). It is the
    /// upper bound on every mtime the rootfs contains, and the time the customize step
    /// stamped into it. Two builds that record different values were never meant to
    /// agree byte for byte.
    pub source_date_epoch: u64,
}

/// One repository's state at the moment the rootfs plan resolved against it. These are the
/// manifest's `[[archives]]` list.
///
/// [`RootfsProvenance`] pins *which package bytes* the image contains. This says what
/// they were selected **from**, which is the question a solved manifest cannot answer.
/// The same suite resolves to different versions a week apart, and a set naming only
/// what it selected leaves the archive that served it unstated.
///
/// The release digest is the sharp field. It identifies the exact archive state a
/// signature vouched for. Two builds a month apart are therefore comparable on whether
/// the archive moved, rather than only on whether the packages did.
///
/// Entries are in the order the resolve configured the repositories, and
/// [`index`](Self::index) is that position. The published plan document refers to each
/// package's archive by the same number, so the two documents join on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveProvenance {
    /// Position in the configured repository list, which is what a plan document's
    /// packages name. Written rather than left implicit in the array order so the join
    /// survives a reader that sorts or filters the list.
    pub index: usize,
    /// The mirror URL that served the release. That is the one the packages were
    /// fetched from, rather than the configured list. A repository with a snapshot
    /// backstop resolves against whichever mirror responded.
    ///
    /// Absent exactly when [`local`](Self::local) is set. The build's own pool lives at
    /// a per-run path under a per-run directory. Recording it would make this
    /// document a description of the machine, which is the same reason the sandbox
    /// record contains no working or artifact path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror: Option<String>,
    /// Whether this entry is the build's own `.deb` pool rather than an external
    /// repository. That pool is the trusted `file://` archive holding the kernel,
    /// u-boot and media-accel packages this build compiled.
    ///
    /// Always written, including `false`. A reader that saw the key only on the pool
    /// could not tell a plain archive from a document written before the key existed.
    pub local: bool,
    /// The `[[apt_sources]]` name of a repository a feature adds (`jellyfin`). Absent
    /// for the distribution's own archives and for the build's pool. It is what tells a
    /// vendor's packages from the distribution's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apt_source: Option<String>,
    /// The suite as this repository requested it. Need not be the image's, since a feature
    /// repository publishes under its vendor's own suite name.
    pub suite: String,
    /// The components resolved from this repository.
    pub components: Vec<String>,
    /// Lowercase-hex sha256 of the release file that was verified, as the mirror served
    /// it. For a signed repository that is the `InRelease` file, signature included, so
    /// `sha256sum` over a copy of the file gives the same value. It identifies the
    /// exact archive state that signature vouched for. For a repository trusted
    /// unsigned it is the `Release` file.
    pub release_sha256: String,
    /// The release's `Date` field, as written. Absent where the release contains none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    /// The release's `Valid-Until` field, as written. Absent where the release contains
    /// none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_until: Option<String>,
    /// Uppercase-hex fingerprints of the **certificate** that verified the release,
    /// meaning its primary key. That is the identity a keyring entry goes by, and the
    /// one `blobs/keyrings/*.fingerprints` pins. Stable across a certificate rotating
    /// its signing subkey, which [`signing_key`](Self::signing_key) is not.
    ///
    /// **Empty is a fact, not an absence.** It says the repository was trusted
    /// unsigned, which is how the build's own pool is configured. That is the strongest
    /// claim this list makes about that entry's trust.
    ///
    /// A release can have several signatures, and verification stops at the first valid
    /// one. This therefore gives the key that was used, rather than every key that
    /// could have been.
    pub signed_by: Vec<String>,
    /// Uppercase-hex fingerprints of the key material that made the signature.
    /// Debian's archive keys sign with a dedicated signing subkey. This is therefore
    /// usually a subkey of the certificate in [`signed_by`](Self::signed_by), and equal
    /// to it only where a primary signed directly.
    ///
    /// Recorded beside rather than instead, because the two answer different questions.
    /// One is which archive vouched for the release, and the other is which key produced
    /// the signature. The second is what a reader comparing against `gpg --list-keys`
    /// output sees.
    ///
    /// Empty exactly when `signed_by` is, so the two stay readable as one statement
    /// about an entry's trust.
    #[serde(default)]
    pub signing_key: Vec<String>,
}

/// Which checks the finished rootfs filesystem passed before it shipped.
///
/// The built-in reader check always runs, because it is compiled in. The external
/// `e2fsck` cross-check runs only where that tool exists.
///
/// That makes verification *depth* a property of the build host. A host property that
/// shapes what shipped is exactly what this manifest exists to state.
///
/// Without the record, two images from one lock could have been checked to different
/// standards with nothing but a log line to say so. With it, a release build can be
/// gated on the list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationProvenance {
    /// Every check the rootfs filesystem passed, in the order it ran.
    ///
    /// `ferrosys-scan` is the in-process full scan of the finished image. It covers
    /// every metadata checksum, the placement of every group's metadata, and every
    /// inode's block map, directory records and attributes.
    ///
    /// `e2fsck` is the independent `-fn` cross-check, present only when the host had
    /// the tool.
    pub rootfs: Vec<String>,
}

/// Which toolchain the build *selected*. That is the host and target architecture, and
/// the `CROSS_COMPILE` prefix that follows from them. It also covers the one host binary
/// that still shapes a compiled byte.
///
/// The compilers themselves are **not** here, and deliberately. Every one a build runs
/// is a package of a provisioned root, so `[build_sandbox]` and `[cross_sandbox]` state
/// them sha256-pinned per package ([`ProvisionedRootProvenance`]).
///
/// Recording a `--version` line beside a manifest that already lists the package would
/// be the weaker of two statements about the same thing. The manifest already contains
/// its digest, and the version line is the one that can drift.
///
/// What is left is `qemu-user` and the parallelism. No root can contain `qemu-user`, since
/// it is registered with the host kernel's binfmt handler and executes from the host
/// filesystem. The parallelism is a property of the machine rather than of any tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolchainProvenance {
    /// Build-host architecture.
    pub host_arch: String,
    /// Target architecture.
    pub target_arch: String,
    /// Whether the build was cross-arch.
    pub cross: bool,
    /// `CROSS_COMPILE` prefix (empty where the cross root *is* the target's
    /// architecture and the compile is native).
    pub cross_compile: String,
    /// The parallelism the build ran at: `make -j` and the `parallel=` a
    /// `dpkg-buildpackage` saw.
    ///
    /// Recorded but deliberately **not** part of any cache key. A build system whose
    /// output depends on its job count has a bug. Keying on it would fragment the
    /// artifact cache by machine size, to protect an invariant.
    ///
    /// Recording it costs nothing, and is what makes that bug diagnosable if it ever
    /// appears. Two images from one lock that differ can then be compared on it.
    pub jobs: usize,
    /// The `qemu-user` interpreter, where the host cannot execute the target's
    /// binaries. It then executes the target-arch compiler for every media-accel
    /// package, so it is an input to those `.deb`s.
    ///
    /// Absent where the host runs them directly and nothing is interpreted. That
    /// includes every kernel, u-boot and module build, since those compile natively in
    /// the cross root.
    ///
    /// Serializes as a `[toolchain.qemu]` table, so it is declared after every scalar
    /// above it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qemu: Option<QemuProvenance>,
}

/// The `qemu-user` interpreter a build's target-arch commands ran under.
///
/// Taken from the **kernel's binfmt registration**, not from a `PATH` lookup, because
/// the registration is what decides which file executes. A build whose `PATH` contains
/// no interpreter still runs every target binary through the registered one. The two
/// paths are not required to name the same file.
///
/// A record derived from `PATH` can therefore name a binary that never ran, or report an
/// absence that is not one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QemuProvenance {
    /// The interpreter path exactly as the kernel recorded it. On a Debian host that is
    /// the wrapper under `/usr/libexec/qemu-binfmt/`, not the `qemu-<arch>-static` a
    /// `PATH` lookup finds.
    ///
    /// This is the provenance-faithful value, and the one [`sha256`](Self::sha256) is
    /// taken over. `open` follows any symlink along it, so the digest is of the file
    /// that runs whether or not the path is canonical.
    pub interpreter: String,
    /// [`interpreter`](Self::interpreter) with symlinks followed. Absent where it does
    /// not resolve, which is a fact rather than an error.
    ///
    /// Its own field because the two are different facts. Repointing the wrapper symlink
    /// changes the interpreter without changing the registration, and a record containing
    /// one path alone could not show that.
    ///
    /// It is also the only form that can be *executed*, since `qemu` refuses to run
    /// under its binfmt wrapper name. It is therefore what [`version`](Self::version)
    /// was read from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<String>,
    /// sha256 of that file, lowercase hex. It is the identity, and what the artifact
    /// cache keys on. It moves when the binary is rebuilt at an unchanged version, and
    /// it can be taken from a binary that refuses to run.
    ///
    /// Read at build time from the path in the registration. The `F` flag means the
    /// kernel opened the interpreter at *registration* time and keeps it open. A file
    /// replaced since registration is therefore one this digest describes and the
    /// kernel is not running. Nothing outside the kernel can do better, so the
    /// assumption is recorded rather than hidden.
    pub sha256: String,
    /// First line of its `--version` output, for a reader. Absent where the binary could
    /// not be run, which does not affect the digest above.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// Which builder produced the image, which is the builder axis of provenance.
///
/// It is an *as-built* record rather than a requirement. The exact version reproduces
/// the image, and later versions do too, until some change alters the build output for
/// this lock. That boundary cannot be known at build time.
///
/// So it records *when the build worked*, never a forward compatibility range. A
/// reproduce flow reads it to advise (warn on a mismatch), never to enforce.
///
/// Two commits, because two things produced this image and they move independently.
/// [`commit`](Self::commit) identifies the *program*. It is stamped into the binary
/// when that binary is compiled, so it stays true for an installed `boot2deb` with no
/// source tree available.
///
/// [`config_commit`](Self::config_commit) identifies the *data*: the config tree the
/// build resolved layers, recipes and locks from. One checkout can supply both, and in
/// the layout boot2deb is developed in it does. A released binary run against a config
/// tree is the case that shows why one field cannot answer for the other.
///
/// [`ferroday_cage`](Self::ferroday_cage) is the third coordinate, and it is a version
/// rather than a commit because it identifies a released dependency instead of a
/// checkout. The program and the library it links version on separate schedules, so
/// neither number bounds the other.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuiltWithProvenance {
    /// boot2deb crate version, from `Cargo.toml` (e.g. `0.1.0`).
    pub version: String,
    /// Short git commit of the boot2deb checkout that built the image. Absent when the
    /// build tree was not a git checkout, leaving `version` the only builder coordinate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// Whether the boot2deb checkout's sources differed from `commit` at build time
    /// (a tracked edit, or a file git does not track under the source paths), or git
    /// could not tell. `true` means `commit` alone does not identify the builder. The
    /// image is then not reproducible from that commit.
    pub dirty: bool,
    /// Short git commit of the config tree the build read its layers, recipes and lock
    /// from. Absent when the config root is not a git checkout, which an unpacked or
    /// generated config tree legitimately is not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_commit: Option<String>,
    /// Whether that config tree had uncommitted changes at build time, or git could not
    /// tell. `true` means [`config_commit`](Self::config_commit) alone does not identify
    /// the inputs. An edited `.dts` or device layer is in the image and in no commit, or
    /// nothing showed that one is not.
    ///
    /// Not folded into [`dirty`](Self::dirty), because the two disclaim different
    /// things. A dirty builder means the *program* is unidentified, and a dirty config
    /// tree means the *inputs* are. A build can easily be one without the other.
    #[serde(default)]
    pub config_dirty: bool,
    /// Version of `ferroday-cage`, the library that sandboxed every build command and
    /// provisioned the roots they ran in.
    ///
    /// Its own coordinate because nothing else here gives it.
    /// [`version`](Self::version) cannot imply it, since the two version independently.
    /// [`commit`](Self::commit) leads to it only through a lock file, which the reader
    /// needs the checkout to consult. That is the indirection this manifest exists to
    /// remove. A builder with no commit does not reach it at all, and neither does a
    /// dirty one.
    ///
    /// Distinct from [`sandbox`](ProvenanceManifest::sandbox). That records the
    /// *profile* a command ran under, because those values sit outside the library's
    /// compatibility promise and cannot be inferred from a version. This field is the
    /// complement: which library code applied the profile and bootstrapped the rootfs.
    /// No other field in the document helps to trace a containment or provisioning
    /// defect.
    pub ferroday_cage: String,
}

/// What can reach the image's default account. It is the whole answer to "who can log
/// in to this image, and what does reaching root cost them", short of the password.
///
/// The password itself is not here, and neither is a supplied password's hash. A
/// generated password is the one secret a build produces. It is written to the image's
/// credential document ([`crate::credential`]), created readable by its owner and at
/// most one group. A supplied hash stays in the operator's config. This manifest, and
/// everything rendered from it, can therefore be shared.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialsProvenance {
    /// Default account name.
    pub user: String,
    /// How the first-boot password behaves on the shipped image, and where it is.
    pub note: String,
    /// Where the first-boot password came from: drawn by the build, or supplied by the
    /// operator as a hash.
    pub password_source: crate::model::PasswordSourceKind,
    /// Whether the image ships the first-boot password expired, so the first login must
    /// set a new one.
    pub expires: bool,
    /// For a supplied password, the [fingerprint](crate::crypthash::CryptHash::fingerprint)
    /// of its hash: which hash the image has, so an operator who rotates it can tell the
    /// images apart. Absent for a generated password, which has a credential document
    /// instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash_fingerprint: Option<String>,
    /// What `sudo` asks of the account, as
    /// [`SudoPolicy::as_str`](crate::model::SudoPolicy::as_str) writes it. Recorded
    /// because it decides what the generated password is worth: under `nopasswd` it is
    /// root.
    pub sudo: String,
    /// The SSH public keys the image authorizes for the account, verbatim, in the order
    /// the file lists them. Empty when it authorizes nobody.
    ///
    /// The keys themselves rather than fingerprints of them. They are public key
    /// material, so recording the value costs nothing. A reader auditing who can reach a
    /// built image is better served by it than by a digest they would have to resolve.
    pub authorized_keys: Vec<String>,
}

impl CredentialsProvenance {
    /// The first-boot password as this record states it. The image stage's inventory
    /// entry and a resolved build state it in the same form, so the three compare
    /// directly.
    pub fn password_record(&self) -> crate::model::PasswordRecord {
        crate::model::PasswordRecord {
            source: self.password_source,
            expires: self.expires,
            hash_fingerprint: self.hash_fingerprint.clone(),
        }
    }
}

/// The `[credentials]` note for a first-boot password: where a generated one is, or that a
/// supplied one is the operator's own, and how it behaves on the image.
fn credentials_note(password: &crate::model::PasswordRecord) -> String {
    match password.source {
        crate::model::PasswordSourceKind::Generated => format!(
            "the generated password is in the image's private credentials file, not here; {}",
            crate::credential::note(password.expires)
        ),
        crate::model::PasswordSourceKind::Supplied => format!(
            "the operator supplied the password as a hash, which stays in their config; \
             the image has no credentials file; {}",
            crate::model::expiry_phrase(password.expires)
        ),
    }
}

/// Provenance is emitted by the image node, which runs only after the rootfs node has
/// written its pin — so the lock's `[rootfs]` table is present by the time this reads it.
/// The build's own image axis needs no such assertion: [`assemble`] takes the
/// [`ResolvedImage`](crate::model::ResolvedImage), so a deliverable without one cannot reach here.
const ROOTFS_PIN: &str = "provenance is assembled after the rootfs node, which writes the pin";

/// Join a resolved build, its lock, and the engine's build-time facts into a
/// [`ProvenanceManifest`]. Pure, with no I/O, so the join is unit-testable.
pub fn assemble(ib: ImageBuild, lock: &Lock, facts: &BuildFacts) -> ProvenanceManifest {
    // Every source and blob is a row of the lock's own enumerations, which are exhaustive.
    // A captured snapshot is not an input until a build activates it, and then the archives
    // below say which mirror served each release.
    let rootfs = lock.rootfs.as_ref().expect(ROOTFS_PIN);
    ProvenanceManifest {
        image: ImageProvenance {
            identity: IdentityImage::of(ib),
            image_size: ib.image.image_size.clone(),
            image_bytes: facts.image_bytes,
            locale: ib.image.locale.clone(),
            locales_generate: ib.image.locales_generate.clone(),
            timezone: ib.image.timezone.clone(),
            ntp_servers: ib.image.ntp_servers.clone(),
            // The layout alone identifies the keymap for a reader; the XKB model,
            // variant, and options are build inputs, recoverable from the config.
            keymap: ib.image.keymap.as_ref().map(|k| k.layout.clone()),
        },
        kernel: KernelProvenance {
            id: ib.image.kernel.id().to_string(),
            flavor: ib.image.kernel.flavor().to_string(),
            package: ib.image.kernel.package().map(str::to_string),
        },
        rootfs: RootfsProvenance {
            suite: rootfs.suite.clone(),
            manifest: facts.manifest.to_string(),
            manifest_sha256: facts.manifest_sha256.to_string(),
            package_count: facts.package_count,
            plan: facts.plan.to_string(),
            plan_sha256: facts.plan_sha256.to_string(),
            source_date_epoch: rootfs.source_date_epoch,
        },
        build_sandbox: facts.build_sandbox.clone(),
        cross_sandbox: facts.cross_sandbox.clone(),
        packaging_root: facts.packaging_root.clone(),
        filesystem: facts.filesystem.clone(),
        verification: VerificationProvenance {
            rootfs: facts.rootfs_verified_with.to_vec(),
        },
        toolchain: ToolchainProvenance {
            host_arch: facts.host_arch.to_string(),
            target_arch: ib.build.arch.to_string(),
            cross: facts.cross,
            cross_compile: ib.build.cross_compile.clone(),
            jobs: facts.jobs,
            qemu: facts.qemu.clone(),
        },
        built_with: BuiltWithProvenance {
            version: facts.builder_version.to_string(),
            commit: facts.builder_commit.map(str::to_string),
            dirty: facts.builder_dirty,
            config_commit: facts.config_commit.map(str::to_string),
            config_dirty: facts.config_dirty,
            ferroday_cage: facts.cage_version.to_string(),
        },
        credentials: {
            // From the resolved build rather than from `BuildFacts`: these are properties
            // of the build point, known before anything is built.
            let password = ib.image.first_boot_password.record();
            CredentialsProvenance {
                user: facts.user.to_string(),
                note: credentials_note(&password),
                password_source: password.source,
                expires: password.expires,
                hash_fingerprint: password.hash_fingerprint,
                sudo: ib.image.sudo.as_str().to_string(),
                authorized_keys: ib.image.ssh_authorized_keys.clone(),
            }
        },
        // The one fact the engine hands over as a unit, split here because its three
        // parts sit on opposite sides of the table/array-of-tables boundary.
        sandbox: facts.sandbox.posture.clone(),
        sandbox_env: facts.sandbox.env.clone(),
        // The engine reports the archives as the resolve saw them. Which one a feature
        // added is the resolved build's to say, and the URL is what the two share.
        archives: facts
            .archives
            .iter()
            .cloned()
            .map(|mut archive| {
                let url = |u: &str| u.trim_end_matches('/').to_string();
                archive.apt_source = archive.mirror.as_deref().and_then(|mirror| {
                    ib.image
                        .apt_sources
                        .iter()
                        .find(|s| url(&s.uri) == url(mirror))
                        .map(|s| s.name.clone())
                });
                archive
            })
            .collect(),
        sources: lock.source_pins().into_iter().map(Into::into).collect(),
        blobs: lock.blob_pins(),
        extra_debs: lock.extra_debs.clone(),
        restored_nodes: facts.restored_nodes.to_vec(),
        outputs: facts.outputs.to_vec(),
        sandbox_mounts: facts.sandbox.mounts.clone(),
    }
}

impl ProvenanceManifest {
    /// Serialize to the canonical form: a banner that says what the document is and that
    /// it contains no secret, followed by the TOML body.
    pub fn to_toml_string(&self) -> Result<String, crate::ConfigError> {
        crate::error::render_toml("provenance manifest", self, BANNER)
    }

    /// Read a whole manifest back from its serialized form. It is the reader half of
    /// the wire format, used by every command that answers a question about a build it
    /// did not run (`diff`, `sbom`). The banner is a TOML comment, so the canonical
    /// document parses as-is.
    ///
    /// Unknown keys are ignored, so a reader accepts a manifest a later boot2deb wrote
    /// with sections this one does not know. Absent optional sections deserialize to
    /// their empty form, which is the same value the writer skipped them for.
    ///
    /// # Errors
    ///
    /// [`ConfigError::Parse`](crate::ConfigError::Parse) when the text is not a
    /// manifest. `path` is the file to report in that error, and is not read from.
    pub fn from_toml_str(text: &str, path: &str) -> Result<Self, crate::ConfigError> {
        crate::error::parse_toml(text, path)
    }
}

#[cfg(test)]
mod tests;
