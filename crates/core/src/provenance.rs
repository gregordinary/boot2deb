//! Provenance manifest — the resolved build point plus every pin, joined into one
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
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Banner prepended to a serialized provenance manifest.
const BANNER: &str = "\
# boot2deb provenance manifest: the resolved build point + every pin.
# Emitted per built image. Contains no secret: the first-boot password is in the
# image's private <stem>.credentials.toml beside it, and nowhere else.
";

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
    /// Lowercase-hex sha256 of the committed solved package manifest — the same
    /// content the lock's `[rootfs].manifest_sha256` pins.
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
    /// The package set of the target-arch sandbox's base — the toolchain that compiled
    /// this build's media-accel `.deb`s. `None` when the build stood up no such
    /// sandbox, which is every build with no media-accel packages to compile.
    /// Engine-owned, as [`sandbox`](Self::sandbox) is.
    pub build_sandbox: Option<ProvisionedRootProvenance>,
    /// The package set of the cross root's base — the toolchain that compiled this
    /// build's kernel, u-boot and out-of-tree modules. `None` when the build compiled
    /// none of them. That is a board that installs Debian's kernel and boots its own
    /// firmware. It is also a rebuild whose every such artifact came back from the
    /// artifact cache. Engine-owned, as [`build_sandbox`](Self::build_sandbox) is.
    pub cross_sandbox: Option<ProvisionedRootProvenance>,
    /// The package set of the packaging root — the `dpkg` that archived the u-boot and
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

/// The posture, environment and mounts every sandboxed build command runs under, as the
/// sandbox library resolves them.
///
/// What a compiled package contains depends on the environment its build ran in and the
/// filesystem that build saw. It also depends on the identity it held, whether it could
/// reach a network, and which syscalls succeeded.
///
/// None of that is stated by a source pin, and none of it is stable across
/// sandbox-library releases. The base environment, the mount profile and the defaults
/// behind every posture are all outside that library's compatibility promise. The values
/// are therefore recorded rather than inferred from a version. Two images built from one
/// lock that differ can then be compared on the inputs that could explain it.
///
/// This is the profile every command *starts from*, meaning what the sandbox establishes
/// before a run adds anything of its own.
///
/// A run appends its own working and artifact directories as binds, and pivots into its
/// own root. That root is a plain provisioned tree for the rootfs customize. For a
/// package build it is an overlay of a sandbox base plus one stage's increment. The
/// customize additionally swaps in the subordinate identity map its ownership-preserving
/// tree needs.
///
/// All of those are per-run and host-specific paths, so none of them is part of the
/// record. What is recorded is the profile they start from.
///
/// Passed through [`BuildFacts`] as one value because it is one fact. It is split
/// across three manifest keys — [`sandbox`](ProvenanceManifest::sandbox),
/// [`sandbox_env`](ProvenanceManifest::sandbox_env) and
/// [`sandbox_mounts`](ProvenanceManifest::sandbox_mounts) — because TOML requires every
/// array-of-tables after every table. It is therefore not a section of its own, and
/// has no `Serialize` of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxProvenance {
    /// How the sandbox is rooted, who the command is, what it can reach, and what it is
    /// confined by — the manifest's `[sandbox]`.
    pub posture: SandboxPosture,
    /// The command's complete environment, keyed by variable name.
    pub env: BTreeMap<String, String>,
    /// Every mount the sandbox establishes, in the order it establishes them.
    pub mounts: Vec<SandboxMount>,
}

/// The sandbox profile's posture, for the manifest's `[sandbox]`: everything about a
/// sandboxed command that is neither its environment nor a mount.
///
/// Each field is a first-order build input in its own right:
///
/// - The rooting mode decides what filesystem the command sees.
/// - The identity decides whether it sees uid 0. That is what a Debian build's
///   `Rules-Requires-Root` handling turns on, and what a file's recorded ownership
///   follows from.
/// - The network is what a reproducibility claim is most often challenged on.
/// - The hostname is what `uname -n` returns, and a build that stamps its host into
///   what it produces stamps this.
/// - A limit a build adapts its parallelism to changes what it produces.
/// - A seccomp policy changes which syscalls succeed. A configure test that probes one
///   reads the refusal as an absent feature, and two builds differ with nothing else to
///   show for it.
///
/// # Kinds, not paths
///
/// [`root`](Self::root) and [`identity`](Self::identity) record *which kind* rather than
/// the values inside it. An overlay's lower stack is per-build paths, and a range map's
/// id extents are host subuid allocations. A record that contained them would be a
/// property of the machine rather than of the builder. That is the same reason the
/// mount list omits a run's own binds.
///
/// The engine's projection is checked against the sandbox library's whole resolved
/// record by a test that pins every key the library reports. A key the library adds
/// fails that test until the projection records it or states why it does not. It is
/// never silently omitted here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxPosture {
    /// How the command's root filesystem is composed: `host` (no root swap), `plain` (a
    /// rootfs pivoted into), or `overlay` (an overlay assembled and pivoted into).
    pub root: String,
    /// The identity the command has inside: `caller` (no user namespace), `single` (the
    /// calling user is root inside and nothing else is mapped), or `ranged` (a range
    /// map written by a delegate).
    pub identity: String,
    /// What the command can reach: `isolated` (a fresh namespace with loopback only),
    /// `host` (the host's own namespace), or `none` (a fresh namespace with no interface
    /// at all, not even loopback).
    pub network: String,
    /// The hostname the command sees. The profile declares it, so it is the same on
    /// every build host rather than the name of whichever machine ran the build.
    pub hostname: String,
    /// Whether the command runs in a PID namespace of its own. Without one it sees the
    /// host's processes in `/proc`, and its descendants can outlive it.
    pub pid_namespace: bool,
    /// Whether the command runs with the no-new-privileges flag set, under which a
    /// set-user-ID binary or a file capability grants nothing across `execve`. A build
    /// step that uses `sudo` or a capability-bearing helper behaves differently under
    /// it.
    pub no_new_privileges: bool,
    /// The identity the command switches to before it executes, as ids inside the
    /// sandbox. Absent where it runs as uid 0 of the sandbox's user namespace, which is
    /// what `dpkg-buildpackage` requires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_as: Option<SandboxRunAs>,
    /// Where the command's three standard streams are wired — the profile's plan, which
    /// a capturing launch supersedes on the output pair.
    ///
    /// Recorded because a build's output depends on it. `isatty` steers debconf's
    /// frontend, a compiler's color diagnostics, and every progress display. Two
    /// builds under two stream postures can therefore differ with nothing else to show
    /// for it.
    #[serde(default)]
    pub streams: SandboxStreams,
    /// Whether the sandbox library's hardening layer is compiled in. It is
    /// `unavailable` when it is not, and `applied` when it is. Under `applied` the
    /// fields below are the controls in force. All of them being empty is a build that
    /// *could* have hardened and did not.
    ///
    /// Recorded even when unavailable, and that is the point. An absent key cannot be
    /// told from one written before the key existed. A record that simply omitted it
    /// would stop being readable without knowing which builder wrote it.
    pub hardening: String,
    /// The installed seccomp filter's length in BPF instructions, which is what
    /// distinguishes one policy from another at a glance. Absent where no filter is
    /// installed — including whenever [`hardening`](Self::hardening) is `unavailable`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seccomp_instructions: Option<usize>,
    /// The capability bits retained across the drop, `0x`-prefixed 16-digit hex — hex
    /// for the reason [`SandboxMount::flags`] is. Absent where the namespaced capability
    /// set is left untouched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_capabilities: Option<String>,
    /// The resource limits applied to the command process, in the order they are
    /// applied. Omitted when the profile applies none, which leaves the caller's own in
    /// force.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rlimits: Vec<SandboxRlimit>,
    /// The Landlock filesystem grants, in the order they were declared. Omitted when
    /// there are none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub landlock_fs: Vec<SandboxLandlockFs>,
    /// The Landlock network grants, in the order they were declared. Omitted when there
    /// are none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub landlock_net: Vec<SandboxLandlockNet>,
    /// The `LANDLOCK_SCOPE_*` flags the ruleset requests, rendered as
    /// [`SandboxLandlockFs::access`] is. Absent whenever [`hardening`](Self::hardening)
    /// is not `applied`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landlock_scope: Option<String>,
    /// The Landlock ABI the build host's kernel offered. The grants and the scope above
    /// are requests, which the kernel narrows to this ABI. Two hosts recording the same
    /// requests can therefore have enforced different postures, and this is what tells
    /// them apart. Absent where the posture requests nothing of Landlock or the kernel
    /// offers none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landlock_abi: Option<i32>,
    /// The syscalls the sandbox's network filter refuses, in the order the filter
    /// checks them. The library installs the filter on every sandbox with a network
    /// namespace of its own ([`network`](Self::network) `isolated` or `none`). It keeps a
    /// vsock socket or an io_uring from reaching past the namespace.
    ///
    /// Recorded because a build's output can depend on it: a configure test that probes
    /// one of these calls reads the refusal as an absent feature. The list follows the
    /// library's version and the build host's architecture, so two hosts can record
    /// different lists for the same profile. Omitted where no filter is installed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub network_filter: Vec<SandboxSyscallRefusal>,
}

/// One syscall the sandbox's network filter refuses, for `[[sandbox.network_filter]]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxSyscallRefusal {
    /// The syscall, by its name in the kernel's syscall table. The refusal covers each
    /// entry point the host's kernel presents: 64-bit, x32 and 32-bit. The number
    /// differs between them, so the record gives the call's name.
    pub syscall: String,
    /// The low 32 bits of the call's first argument where the call is refused: the
    /// address family for `socket`, the call number for `socketcall`. Absent where the
    /// refusal does not depend on it. A refusal with none of the three arguments applies
    /// whatever they are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_argument: Option<u32>,
    /// The low 32 bits of the call's second argument where the call is refused: the
    /// request for `ioctl`, the level for `setsockopt`. Absent where the refusal does not
    /// depend on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub second_argument: Option<u32>,
    /// The low 32 bits of the call's third argument where the call is refused: the
    /// protocol for `socket`, the option for `setsockopt`. Absent where the refusal does
    /// not depend on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub third_argument: Option<u32>,
    /// The errno the command reads in place of the call's result, as the kernel numbers
    /// it.
    pub errno: u16,
}

/// The identity a sandboxed build command switches to, for `[sandbox.run_as]`.
///
/// Every id is one inside the sandbox's user namespace, which the profile chooses, so
/// unlike a range map's host extents it is recorded by value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxRunAs {
    /// The user id the command runs as.
    pub uid: u32,
    /// The primary group id.
    pub gid: u32,
    /// The supplementary group ids, in the order they are set. Empty where none is.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<u32>,
}

/// Where a sandboxed build command's three standard streams are wired, for
/// `[sandbox.streams]`.
///
/// Each is a *kind* — `inherit`, `null`, or `fd` — for the reason [`SandboxPosture`]'s
/// root and identity are. A descriptor refers to a live resource of the build's, and no
/// record can preserve that.
///
/// What this states is the profile every launch shares. A launch that attaches a
/// conduit of its own supersedes it at that one call site. That is what a capturing
/// launch does to the output pair. `inherit` on [`stdout`](Self::stdout) is therefore a
/// true statement about the plan, rather than a claim that a compile wrote to a
/// terminal.
///
/// Standard input is the one that is not superseded, and the one that decides whether
/// the command keeps the caller's controlling terminal.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxStreams {
    /// Standard input's disposition. `null` additionally puts the command in a session
    /// of its own, where `/dev/tty` fails rather than reaching the operator's terminal.
    pub stdin: String,
    /// Standard output's disposition in the profile, before a capturing launch attaches
    /// its own pipe.
    pub stdout: String,
    /// Standard error's disposition, on the same terms as [`stdout`](Self::stdout).
    pub stderr: String,
}

/// One resource limit a sandboxed build command runs under, for `[[sandbox.rlimits]]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxRlimit {
    /// The kernel resource the limit governs, as the sandbox library writes it
    /// (`open-files`, `processes`, `address-space`, …).
    pub resource: String,
    /// The soft limit — what the kernel enforces — as a decimal count, or `unlimited`.
    pub soft: String,
    /// The hard limit: the maximum the command can raise its soft limit to. Same
    /// spelling as [`soft`](Self::soft).
    pub hard: String,
}

/// One Landlock filesystem grant, for `[[sandbox.landlock_fs]]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxLandlockFs {
    /// The granted path, as the command sees it after the root swap.
    pub path: String,
    /// The `LANDLOCK_ACCESS_FS_*` rights allowed beneath it, as the kernel writes them
    /// and unmasked — before the command stage narrows them to the running kernel's ABI.
    /// `0x`-prefixed 16-digit hex, since it is a bit set.
    pub access: String,
}

/// One Landlock network grant, for `[[sandbox.landlock_net]]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxLandlockNet {
    /// The TCP port the grant governs.
    pub port: u16,
    /// The `LANDLOCK_ACCESS_NET_*` rights allowed on the port, rendered as
    /// [`SandboxLandlockFs::access`] is.
    pub access: String,
}

/// One mount a sandboxed build command runs under, for the manifest's
/// `[[sandbox_mounts]]` list.
///
/// One flat shape covers every kind, so the list diffs a line at a time. A field the
/// kind does not have is absent rather than empty.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxMount {
    /// What the mount is. One of `tmpfs`, `procfs` or `devpts`, else `bind`, `symlink`
    /// or `raw`.
    pub kind: String,
    /// Where it is established, as an absolute path **inside** the sandbox. For a
    /// symlink this is the link itself, not what it points at.
    pub target: String,
    /// What is exposed at [`target`](Self::target): the host path a bind takes, or the
    /// path a symlink points at. Absent for a kind that has neither.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// The filesystem type, where the mount states one. Absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fstype: Option<String>,
    /// The kernel's `MS_*` flag word, `0x`-prefixed 8-digit hex. Hex rather than a
    /// decimal integer because it is a bit set, and only hex diffs one bit at a time.
    /// Absent for a kind that passes no flags at all, and `0x00000000` where it passes
    /// an empty word.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flags: Option<String>,
    /// The filesystem data string the kernel receives (`mode=1777`). Absent where the
    /// mount has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<String>,
    /// Whether a bind is remounted read-only. Absent for every other kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
}

/// The resolved build point + every pin, joined into one document. Each
/// section is a flat table so the manifest reads cleanly and serializes to valid
/// TOML (scalars only, no nested tables within a section).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvenanceManifest {
    /// Resolved device / arch / suite / features build point.
    pub image: ImageProvenance,
    /// Every pinned source ref + commit (kernel, u-boot, the patch series of each,
    /// ffmpeg). The variable-count sources ride as their own arrays:
    /// [`kmods`](Self::kmods), [`userspace`](Self::userspace) and [`apps`](Self::apps).
    pub sources: SourcesProvenance,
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
    /// Absent when the build archived none — every such artifact restored from the
    /// artifact cache, so no root was provisioned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub packaging_root: Option<ProvisionedRootProvenance>,
    /// The on-disk contract the rootfs filesystem was formatted to — the one
    /// determinant of the image's bytes that no source pin covers.
    pub filesystem: FilesystemProvenance,
    /// Which checks the finished rootfs filesystem passed before it shipped.
    pub verification: VerificationProvenance,
    /// Verified rkbin blob pins. Absent when the boot method consumes no rkbin blobs.
    /// A depthcharge board's firmware is its own, so there is no ATF or DDR TPL in
    /// its boot chain to record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blobs: Option<BlobsProvenance>,
    /// Verified GPU firmware pins. Present exactly when the lock pins
    /// `[gpu_firmware]`, which is when the boot method is `rpi-firmware`. The boot ROM
    /// loads these files from the boot volume, so no bootloader is built and no
    /// [`blobs`](Self::blobs) sit beside them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_firmware: Option<GpuFirmwareProvenance>,
    /// Build host / toolchain identity.
    pub toolchain: ToolchainProvenance,
    /// Which boot2deb produced the image — the builder axis of provenance.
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
    /// One row per out-of-tree kernel module this image contains, in the order the lock
    /// pins them. Empty for a board that declares none. Declared with the other
    /// arrays-of-tables. See [`KmodSourceProvenance`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kmods: Vec<KmodSourceProvenance>,
    /// One row per media-accel userspace tree this image's build compiled, in the order
    /// the SoC declares them. Empty for an image that compiled none. A tree the part
    /// does not have has no row, and neither does an optional one this build did not ask
    /// for. A row reading "none" would claim a fetch that never happened.
    ///
    /// Its own array rather than keys in `[sources.media_accel]`, because the count is
    /// the SoC's to decide. Every `[section]` here is a flat table of scalars.
    /// Declared with the other arrays-of-tables. See [`UserspaceSourceProvenance`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub userspace: Vec<UserspaceSourceProvenance>,
    /// One row per application this image's build compiled from source, in the order
    /// the lock pins them. Empty for an image that compiled none. Declared with the
    /// other arrays-of-tables. See [`AppSourceProvenance`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub apps: Vec<AppSourceProvenance>,
    /// Pre-built `extra_debs` pulled from outside the Debian mirror,
    /// each content-pinned by sha256 — part of "exactly what went into this image."
    /// Omitted when none. Declared before the durability list so both arrays-of-tables
    /// serialize after every `[section]` table (valid TOML ordering).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_debs: Vec<crate::model::ExtraDeb>,
    /// Per-source pin durability *form*, derived offline from each fetched source's
    /// `(reference, commit)`. It is the part that can be known offline: which pins rest
    /// on a durable named ref versus an undurable bare commit. It is visible without a
    /// network round-trip.
    ///
    /// The authoritative reachability check is the `verify-sources` probe. Declared
    /// with the other arrays-of-tables so it serializes after every `[section]` table.
    pub source_durability: Vec<SourceDurability>,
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
/// those cannot: *which parts of it this build actually made*.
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
    /// restored` when it restored some and compiled the rest. The distinction is the
    /// point: only the second leaves the root blocks describing part of the step.
    pub outcome: String,
}

/// The offline durability *form* of one pinned source, for the manifest's
/// `[[source_durability]]` list.
///
/// It joins the source's lock `reference` with its classified
/// [`PinForm`](crate::sources::PinForm). A reader then sees, per source, whether the
/// image rests on a durable named ref or an undurable bare commit, without a network
/// round-trip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceDurability {
    /// Source axis name (`kernel`, `uboot`, `mpp`, `librga`, `libmali`,
    /// `ffmpeg-base`).
    pub source: String,
    /// The pinned ref — a tag/branch name, or the bare commit sha.
    pub reference: String,
    /// The offline durability form
    /// ([`PinForm::as_str`](crate::sources::PinForm::as_str)): `named-ref` or
    /// `bare-commit`.
    pub form: String,
}

/// The image's account of itself, written into the rootfs at
/// `/etc/boot2deb/image.toml`.
///
/// This is what an image tells a tool that operates on it **from outside**. That is a
/// rescue tool reading the disk from other media, quite possibly without mounting it,
/// and on a machine that is not this board. It ships *inside* the image because the
/// image is all such a tool has.
///
/// It is deliberately a **subset** of [`ProvenanceManifest`] rather than the same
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
    /// image a build emits — its absence is what says "this file is the artifact".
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
/// (The seed partition is deliberately not summarized here either — it is
/// self-describing and `boot2deb seed` can rewrite it later without touching the
/// filesystem, so a copy here would go stale.)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityPressed {
    /// The artifact stem this image derives from (e.g. `turing-rk1-forky`) — which
    /// build's artifacts were re-assembled.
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

/// The kernel the image boots, and the fact that decides how a new one is put in place.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityKernel {
    /// Kernel definition id.
    pub id: String,
    /// `mainline`, `vendor`, or `distro-package` — and the reason this section exists.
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

/// The resolved build point (from [`ImageBuild`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageProvenance {
    /// Device name.
    pub device: String,
    /// Human-readable board description.
    pub description: String,
    /// Target architecture.
    pub arch: String,
    /// Target SoC.
    pub soc: String,
    /// Selected boot method.
    pub boot_method: String,
    /// The depthcharge board profile the kernel partition was signed for, when the
    /// boot method has one. It records *which firmware* this image targets, which is
    /// not otherwise recoverable from the image. A stock C201 and a libreboot'd one take
    /// different profiles. Absent under a boot method with no board profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board: Option<String>,
    /// The [distro layer](crate::distro::DistroLayer) the image was built from, such
    /// as `debian`.
    pub distro: String,
    /// The suite, as the distribution's archive writes it.
    pub suite: String,
    /// Selected rootfs features (empty for a plain base image).
    pub features: Vec<String>,
    /// Image layout (`combined` / `split`).
    pub layout: String,
    /// The loader (`extlinux` / `efi`), absent under a boot method whose firmware loads
    /// the kernel itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader: Option<String>,
    /// Image size as the recipe authored it — `4G`, or `fit+20%`.
    pub image_size: String,
    /// The whole-disk size the build realized, in bytes.
    ///
    /// Recorded beside the authored string, because the two answer different questions
    /// once a size can be *measured*. `fit+20%` states the rule rather than the result,
    /// so on its own it leaves "how large is this image" unanswerable from the manifest.
    ///
    /// For a stated size the two agree, and the redundancy is the point. A disagreement
    /// would mean the geometry did not lay out what the recipe asked for.
    ///
    /// This is the disk, not the filesystem. `[filesystem.geometry]` records the ext4
    /// that sits in the rootfs partition. That is smaller by the boot region ahead of it
    /// and the backup GPT behind it.
    pub image_bytes: u64,
    /// Image hostname.
    pub hostname: String,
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

/// Every pinned source, as `ref` + exact `commit` pairs (from the [`Lock`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourcesProvenance {
    /// Kernel definition id.
    pub kernel_id: String,
    /// How the kernel was obtained: `mainline`, `vendor`, or `distro-package`. It is
    /// what tells a reader whether to expect a commit below or a package.
    pub kernel_flavor: String,
    /// Kernel ref that was pinned. Absent — with
    /// [`kernel_commit`](Self::kernel_commit) — for a distro-package kernel, which is
    /// not fetched from git at all. Its exact version and hash are pinned in the
    /// solved package manifest, like every other package in the image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_ref: Option<String>,
    /// Kernel commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_commit: Option<String>,
    /// The kernel package a distro-package build installs (`linux-image-armmp`).
    /// Absent for a compiled kernel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_package: Option<String>,
    /// Patch series names, in order. Empty — along with
    /// [`patches_commit`](Self::patches_commit) being absent — when the kernel applied
    /// no series. The record therefore never implies a `patches` dependency the build
    /// did not have.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub patch_series: Vec<String>,
    /// Clone URL of the `patches` repo those series come from. Absent, with the ref and
    /// commit below, when the kernel applied none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patches_source: Option<String>,
    /// The ref the kernel's `patches` pin was taken at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patches_ref: Option<String>,
    /// `patches` repo commit the series is pinned at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patches_commit: Option<String>,
    /// u-boot ref. Absent — with [`uboot_commit`](Self::uboot_commit) — when the boot
    /// method compiles no u-boot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uboot_ref: Option<String>,
    /// u-boot commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uboot_commit: Option<String>,
    /// u-boot patch series names, in order. Pinned apart from the kernel's, so the
    /// commit below can differ from [`patches_commit`](Self::patches_commit). Empty,
    /// with the three keys below absent, when u-boot ships pristine or is not built.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uboot_patch_series: Vec<String>,
    /// Clone URL of the `patches` repo the u-boot series come from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uboot_patches_source: Option<String>,
    /// The ref the u-boot `patches` pin was taken at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uboot_patches_ref: Option<String>,
    /// `patches` repo commit the u-boot series are pinned at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uboot_patches_commit: Option<String>,
    /// Trusted Firmware-A ref. Absent, with [`tfa_commit`](Self::tfa_commit), unless
    /// the BL31 provider is `tfa`. The rkbin provider's BL31 is a blob, recorded in
    /// [`BlobsProvenance::atf`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tfa_ref: Option<String>,
    /// Trusted Firmware-A commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tfa_commit: Option<String>,
    /// The media-accel source pins, present only when the image built the HW
    /// transcode stack (a `requires_media_accel` feature was selected). Omitted
    /// from the manifest for a base image, which has no such sources.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_accel: Option<MediaAccelProvenance>,
}

/// The pinned ffmpeg sources — the V4L2 base and its Rockchip graft-provenance tree —
/// as `ref` + exact `commit` pairs (from the [`Lock`]). Present in a
/// [`SourcesProvenance`] only when the image compiled the transcode stack.
///
/// The userspace forks it links are **not** here. There is a variable number of them,
/// and every `[section]` of this manifest is a flat table of scalars. They ride as their
/// own top-level array instead ([`ProvenanceManifest::userspace`]), like `[[archives]]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaAccelProvenance {
    /// ffmpeg V4L2-base ref.
    pub ffmpeg_base_ref: String,
    /// ffmpeg V4L2-base commit.
    pub ffmpeg_base_commit: String,
    /// ffmpeg Rockchip provenance-tree ref (graft source). Absent when no graft applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ffmpeg_rockchip_ref: Option<String>,
    /// ffmpeg Rockchip provenance-tree commit. Absent when no graft applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ffmpeg_rockchip_commit: Option<String>,
}

/// One out-of-tree kernel module, as `name` + clone URL + `ref` + exact `commit`.
///
/// The image ships the module's `.ko`, and its firmware where the driver has any. Its tree
/// is therefore as much a part of the image as the kernel's. Each module has a repository of
/// its own, which is why the row states the URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KmodSourceProvenance {
    /// The module's name, as the board's `device_kmods` entry gives it.
    pub name: String,
    /// Clone URL the commit was fetched from.
    pub source: String,
    /// The human-readable ref the pin came from.
    pub reference: String,
    /// The exact commit that ref pointed at.
    pub commit: String,
}

/// One compiled userspace tree, as `name` + `ref` + exact `commit`.
///
/// Each tree has its name rather than a position. A reader of the manifest can then
/// tell which fork a pin belongs to without knowing the SoC's declaration order. A part
/// with a different stack then records its own trees without this type changing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserspaceSourceProvenance {
    /// The tree's name, as the SoC's `[[userspace]]` entry gives it.
    pub name: String,
    /// The human-readable ref the pin came from.
    pub reference: String,
    /// The exact commit that ref pointed at.
    pub commit: String,
}

/// One compiled application: its tree's `ref` and exact `commit`, and every other
/// input its build pinned.
///
/// The optional keys are present exactly when the lock pins them. The patches commit
/// appears when the app applies a series, and the packaging, SDK and NuGet keys for a
/// `dotnet-deb` build. The NuGet set itself is a sidecar too long to repeat here. The
/// row gives the file and its digest instead, which is what the lock pins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSourceProvenance {
    /// The app's name, as the feature's `[[apps]]` entry gives it.
    pub name: String,
    /// The human-readable ref the app's pin came from.
    pub reference: String,
    /// The exact commit that ref pointed at.
    pub commit: String,
    /// The patch series the app applied, in apply order. Empty when it applied none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub patch_series: Vec<String>,
    /// The `patches` repo commit the series were read at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patches_commit: Option<String>,
    /// The packaging tree's ref.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub packaging_ref: Option<String>,
    /// The packaging tree's exact commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub packaging_commit: Option<String>,
    /// The .NET SDK release that compiled the app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdk_version: Option<String>,
    /// The NuGet sidecar the build restored from, committed beside the lock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nuget_manifest: Option<String>,
    /// sha256 of that sidecar — the same value the lock pins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nuget_manifest_sha256: Option<String>,
}

/// The rootfs suite plus the content-pinned solved-manifest reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootfsProvenance {
    /// The suite, as the distribution's archive writes it.
    pub suite: String,
    /// Solved-manifest filename (committed beside the lock).
    pub manifest: String,
    /// sha256 of that manifest file — the same value the lock pins.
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

/// One repository's state at the moment the rootfs plan resolved against it — the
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
    /// The suite as this repository requested it. Need not be the image's — a feature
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
    /// Uppercase-hex fingerprints of the key material that actually made the signature.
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

/// The rootfs filesystem's on-disk contract. That is the format policy it was written
/// to, plus what that policy lays out at a fixed reference size. It also covers the
/// geometry this image's own size realized.
///
/// Every other pin in this manifest says which sources went in. This one says what
/// shape they were written into, and it is the only such determinant that moves
/// independently of the lock.
///
/// The format options are builder constants chosen by the image stage, rather than
/// values resolved from config. A formatter whose baseline set gains a feature therefore
/// relays a different on-disk layout for an unchanged lock. Recording what the format
/// *resolved* makes that a visible difference between two builds rather than a silent
/// one.
///
/// # Three records, because three things move for three reasons
///
/// - [`policy_pin`](Self::policy_pin) is the **intent**: every option by name. It moves
///   when an option is renamed, re-defaulted, or set differently here. It is identical
///   across every image built from these constants. An empty diff between two images'
///   policy pins therefore means they were built to the same contract.
/// - [`reference_geometry_pin`](Self::reference_geometry_pin) is what that policy
///   **lays out**, planned at one size chosen once. It closes the gap the policy pin
///   cannot: a change to the *formula* behind an option whose name did not change.
///   `grow max` reads the same before and after a change to what `Max` reserves, and
///   the blocks it reserves do not.
/// - [`geometry`](Self::geometry) is the **outcome for this image**, which depends on
///   the image's size as well. A larger partition moves every number in it with both
///   pins unchanged, and that is correct rather than drift.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilesystemProvenance {
    /// The filesystem type (`ext4`).
    pub kind: String,
    /// The formatter's own policy pin document, verbatim. It is the whole format
    /// contract. That is the feature set, plus every option that is a property of *how*
    /// images are built rather than of which image this is.
    ///
    /// Recorded whole rather than rewritten field by field, and that is the point. The
    /// formatter builds it by destructuring its own options exhaustively, so an option
    /// it gains appears here without this crate being changed. A record assembled here
    /// would keep compiling and silently stop covering it.
    ///
    /// It is the whole policy rather than the feature set alone, because the feature set
    /// decides only five of the values that shape an image. Six more move bytes too:
    ///
    /// - The grow reservation and the inode ratio.
    /// - The reserved share and the error behavior.
    /// - The journal size, and the two directory-hash choices.
    ///
    /// The error behavior is the sharp case. It affects neither the feature words nor
    /// the geometry, and so appears in no other record here.
    ///
    /// Self-describing and versioned by its own first line, so it is readable without
    /// this documentation. A reader can also tell one revision of the format from
    /// another.
    ///
    /// **Nothing image-specific is in it**, meaning no UUID, timestamp, label or block
    /// count. Those are the formatter's separate identity pin, which is not recorded.
    /// Every field of it is a superblock field readable back off the image. Recording it
    /// would make every image's record differ for a reason that is not drift.
    pub policy_pin: String,
    /// The formatter's own geometry pin document for this policy planned at a **fixed
    /// reference size**, verbatim.
    ///
    /// Not the geometry of the image beside it — see [`geometry`](Self::geometry) for
    /// that. The reference size is a constant the image stage chose once and does not
    /// move, which is exactly what makes this comparable across builds.
    ///
    /// Two images of different sizes have the same reference geometry pin unless the
    /// *formula* behind an option changed. That is the class of change a by-name policy
    /// pin cannot see.
    ///
    /// It is a function of the policy options and the reference size alone, so it says
    /// nothing about the rootfs that went in.
    pub reference_geometry_pin: String,
    /// The geometry the format realized for this image's own size.
    pub geometry: FilesystemGeometry,
}

/// The geometry a format realized: what the formatter reports having written, in
/// filesystem blocks.
///
/// Every scalar the formatter's layout contains, projected mechanically. Two of its
/// values are deliberately absent. One is the feature set, which
/// [`FilesystemProvenance::policy_pin`] states in full. The other is the per-group
/// table, which is O(image size) — thousands of rows for a real rootfs — and derivable
/// from the scalars here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilesystemGeometry {
    /// Block size in bytes — the unit every other count here is in.
    pub block_size: u32,
    /// Total blocks in the filesystem, so `block_size * total_blocks` is its size.
    pub total_blocks: u64,
    /// Total inodes, the limit on the file count the image can ever hold. Fixed at
    /// format time for every block group the image starts with. An image that grows
    /// therefore gains inodes only in the groups the growth adds.
    pub total_inodes: u32,
    /// Blocks per block group.
    pub blocks_per_group: u32,
    /// Inodes per block group.
    pub inodes_per_group: u32,
    /// Number of block groups.
    pub group_count: u32,
    /// The first block the filesystem's own data occupies (0 at a 4096-byte block,
    /// where the superblock's 1024-byte offset falls inside block 0).
    pub first_data_block: u32,
    /// Block groups per flex group — how far apart the allocator spreads metadata.
    pub flex_bg_size: u32,
    /// Blocks the group-descriptor table occupies.
    pub gdt_blocks: u32,
    /// Blocks held in reserve for the group-descriptor table to grow into. This is the
    /// online-resize headroom. An image can grow in place only until the table needs a
    /// block past these. Relocating the table is what an in-place grow cannot do.
    pub reserved_gdt_blocks: u32,
    /// Blocks one group's inode table occupies.
    pub inode_table_blocks: u32,
    /// Blocks held back for the super-user, from the reserved-block ratio.
    pub reserved_blocks: u64,
    /// The largest block count this filesystem can be grown to in place, which is what
    /// [`reserved_gdt_blocks`](Self::reserved_gdt_blocks) provides. First boot resizes the
    /// root onto the whole of whatever disk it is written to. An image whose limit fell
    /// below that disk would therefore come up at its built size and stay there.
    pub max_grow_blocks: u64,
}

/// Verified rkbin blob pins (`"<filename>@sha256:<hex>"`) and the rkbin commit they
/// were fetched at, copied from the lock's [`BlobsPin`](crate::lock::BlobsPin).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobsProvenance {
    /// Clone URL of the rkbin repository.
    pub source: String,
    /// The branch the commit was resolved from.
    pub reference: String,
    /// The rkbin commit the files were fetched at. A `--blobs-dir` build read them from
    /// a local directory instead. Those files are checked against the same hashes, so
    /// the bytes are this commit's either way.
    pub commit: String,
    /// rkbin BL31 blob pin, present only when the BL31 provider is `rkbin`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub atf: Option<String>,
    /// DDR TPL blob pin, present only when the board's DDR init is rkbin's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tpl: Option<String>,
    /// OP-TEE BL32 blob pin, present only when the build has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bl32: Option<String>,
}

/// The GPU firmware on a Raspberry Pi image's boot volume, copied from the lock's
/// [`GpuFirmwarePin`](crate::lock::GpuFirmwarePin). It gives the repository, the
/// release, the commit, and each file's name and sha256.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuFirmwareProvenance {
    /// Clone URL of the firmware repository.
    pub source: String,
    /// The ref the commit was resolved from (a release tag, `1.20260915`).
    pub reference: String,
    /// The commit the files were fetched at. The build held each file to its hash in
    /// [`files`](Self::files), so the bytes on the boot volume are this commit's.
    pub commit: String,
    /// One `"<filename>@sha256:<hex>"` pin per file at the root of the boot volume, in
    /// the SoC layer's order.
    pub files: Vec<String>,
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
    /// The parallelism the build ran at — `make -j` and the `parallel=` a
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

/// Which builder produced the image — the builder axis of "exactly what went into this
/// image".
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
    /// could not tell. `true` means `commit` alone does not identify the builder — the
    /// image is not reproducible from that commit.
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

/// Assemble the image's on-device [`SystemIdentity`] from the resolved build and its
/// lock. Pure — no I/O.
///
/// Unlike [`assemble`] this takes no [`BuildFacts`], and that is what makes the document
/// possible at all. Every value here is known *before* the rootfs is bootstrapped, so it
/// can be staged into the rootfs it describes.
///
/// The provenance manifest cannot be. Its solved-manifest digest is produced by the
/// bootstrap it would have to be written into.
pub fn system_identity(ib: ImageBuild, lock: &Lock) -> SystemIdentity {
    let kernel = &ib.image.kernel;
    SystemIdentity {
        version: IDENTITY_VERSION,
        image: IdentityImage {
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
        },
        kernel: IdentityKernel {
            // From the resolved build, so they are recorded even for a kernel the lock
            // pins no commit for.
            id: kernel.id().to_string(),
            flavor: kernel.flavor().to_string(),
            package: match kernel {
                crate::model::ResolvedKernel::Distro(k) => Some(k.package.clone()),
                crate::model::ResolvedKernel::Compiled(_) => None,
            },
            reference: lock.kernel.as_ref().map(|k| k.reference.clone()),
            commit: lock.kernel.as_ref().map(|k| k.commit.clone()),
            patch_series: lock
                .patches
                .as_ref()
                .map(|p| p.series.clone())
                .unwrap_or_default(),
        },
        // Every image a build emits is the canonical artifact; only a `press`
        // re-assembly sets this.
        pressed: None,
    }
}

/// Provenance is emitted by the image node, which runs only after the rootfs node has
/// written its pin — so the lock's `[rootfs]` table is present by the time this reads it.
/// The build's own image axis needs no such assertion: [`assemble`] takes the
/// [`ResolvedImage`](crate::model::ResolvedImage), so a deliverable without one cannot reach here.
const ROOTFS_PIN: &str = "provenance is assembled after the rootfs node, which writes the pin";

impl SystemIdentity {
    /// Serialize to the canonical form: the banner followed by the TOML body.
    pub fn to_toml_string(&self) -> Result<String, crate::ConfigError> {
        let body = toml::to_string(self).map_err(|source| crate::ConfigError::Serialize {
            what: "image identity",
            source,
        })?;
        Ok(format!("{IDENTITY_BANNER}{body}"))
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
        toml::from_str(text).map_err(|source| crate::ConfigError::Parse {
            path: path.to_string(),
            source,
        })
    }
}

/// Read just the `[credentials]` table out of a provenance manifest.
///
/// For a reader that wants the account's access record and nothing else.
///
/// Scoped to the one table it reads rather than deserializing the whole
/// [`ProvenanceManifest`]. A reader of the credential is then a reader of the credential,
/// and not a validator of every other record the manifest keeps.
///
/// # Errors
///
/// [`ConfigError::Parse`](crate::ConfigError::Parse) when the text has no well-formed
/// `[credentials]` table. `path` is the file to report in that error, and is not read
/// from.
pub fn manifest_credentials(
    text: &str,
    path: &str,
) -> Result<CredentialsProvenance, crate::ConfigError> {
    /// The one-table view; every other manifest key is ignored.
    #[derive(Deserialize)]
    struct CredentialsOnly {
        credentials: CredentialsProvenance,
    }
    toml::from_str::<CredentialsOnly>(text)
        .map(|m| m.credentials)
        .map_err(|source| crate::ConfigError::Parse {
            path: path.to_string(),
            source,
        })
}

/// Join a resolved build, its lock, and the engine's build-time facts into a
/// [`ProvenanceManifest`]. Pure — no I/O — so the join is unit-testable.
pub fn assemble(ib: ImageBuild, lock: &Lock, facts: &BuildFacts) -> ProvenanceManifest {
    // Exhaustive, so a pin the lock gains does not compile until this records it or says
    // here why it does not.
    let Lock {
        kernel: kernel_pin,
        patches,
        uboot,
        uboot_patches,
        tfa,
        userspace,
        ffmpeg,
        kmods,
        apps,
        rootfs,
        blobs,
        gpu_firmware,
        extra_debs,
        // A captured timestamp is not an input until a build activates it, and then the
        // archives below say which mirror served each release.
        snapshot: _,
    } = lock;
    let kernel = &ib.image.kernel;
    let rootfs = rootfs.as_ref().expect(ROOTFS_PIN);
    ProvenanceManifest {
        image: ImageProvenance {
            device: ib.build.device.clone(),
            description: ib.build.description.clone(),
            arch: ib.build.arch.to_string(),
            soc: ib.build.soc.to_string(),
            boot_method: ib.build.boot_method.to_string(),
            board: ib.build.depthcharge_boot().map(|b| b.board.clone()),
            distro: ib.build.distro.name.clone(),
            suite: ib.image.suite.clone(),
            features: ib.image.features.clone(),
            layout: ib.build.layout.to_string(),
            loader: ib.image.loader.as_ref().map(|l| l.loader().to_string()),
            image_size: ib.image.image_size.clone(),
            image_bytes: facts.image_bytes,
            hostname: ib.image.hostname.clone(),
            locale: ib.image.locale.clone(),
            locales_generate: ib.image.locales_generate.clone(),
            timezone: ib.image.timezone.clone(),
            ntp_servers: ib.image.ntp_servers.clone(),
            // The layout alone identifies the keymap for a reader; the XKB model,
            // variant, and options are build inputs, recoverable from the config.
            keymap: ib.image.keymap.as_ref().map(|k| k.layout.clone()),
        },
        sources: SourcesProvenance {
            // The id and flavor come from the resolved build, so they are recorded
            // even for a kernel the lock pins no commit for.
            kernel_id: kernel.id().to_string(),
            kernel_flavor: kernel.flavor().to_string(),
            kernel_ref: kernel_pin.as_ref().map(|k| k.reference.clone()),
            kernel_commit: kernel_pin.as_ref().map(|k| k.commit.clone()),
            kernel_package: match kernel {
                crate::model::ResolvedKernel::Distro(k) => Some(k.package.clone()),
                crate::model::ResolvedKernel::Compiled(_) => None,
            },
            patch_series: patches
                .as_ref()
                .map(|p| p.series.clone())
                .unwrap_or_default(),
            patches_source: patches.as_ref().map(|p| p.source.clone()),
            patches_ref: patches.as_ref().map(|p| p.reference.clone()),
            patches_commit: patches.as_ref().map(|p| p.commit.clone()),
            uboot_ref: uboot.as_ref().map(|u| u.reference.clone()),
            uboot_commit: uboot.as_ref().map(|u| u.commit.clone()),
            uboot_patch_series: uboot_patches
                .as_ref()
                .map(|p| p.series.clone())
                .unwrap_or_default(),
            uboot_patches_source: uboot_patches.as_ref().map(|p| p.source.clone()),
            uboot_patches_ref: uboot_patches.as_ref().map(|p| p.reference.clone()),
            uboot_patches_commit: uboot_patches.as_ref().map(|p| p.commit.clone()),
            tfa_ref: tfa.as_ref().map(|t| t.reference.clone()),
            tfa_commit: tfa.as_ref().map(|t| t.commit.clone()),
            // The ffmpeg trees alone. The userspace trees the build pins with them have
            // rows of their own, in `[[userspace]]` below.
            media_accel: ffmpeg.as_ref().map(|ff| MediaAccelProvenance {
                ffmpeg_base_ref: ff.base.reference.clone(),
                ffmpeg_base_commit: ff.base.commit.clone(),
                ffmpeg_rockchip_ref: ff.rockchip.as_ref().map(|p| p.reference.clone()),
                ffmpeg_rockchip_commit: ff.rockchip.as_ref().map(|p| p.commit.clone()),
            }),
        },
        rootfs: RootfsProvenance {
            suite: rootfs.suite.clone(),
            manifest: rootfs.manifest.clone(),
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
        blobs: blobs.as_ref().map(|b| BlobsProvenance {
            source: b.source.clone(),
            reference: b.reference.clone(),
            commit: b.commit.clone(),
            atf: b.atf.clone(),
            tpl: b.tpl.clone(),
            bl32: b.bl32.clone(),
        }),
        gpu_firmware: gpu_firmware.as_ref().map(|g| GpuFirmwareProvenance {
            source: g.source.clone(),
            reference: g.reference.clone(),
            commit: g.commit.clone(),
            files: g.files.clone(),
        }),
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
        kmods: kmods
            .iter()
            .map(|k| KmodSourceProvenance {
                name: k.name.clone(),
                source: k.source.clone(),
                reference: k.reference.clone(),
                commit: k.commit.clone(),
            })
            .collect(),
        // The trees this build compiled, from the lock: one row per pin, in the SoC's
        // declared order.
        userspace: userspace
            .iter()
            .map(|p| UserspaceSourceProvenance {
                name: p.name.clone(),
                reference: p.reference.clone(),
                commit: p.commit.clone(),
            })
            .collect(),
        apps: apps
            .iter()
            .map(|a| AppSourceProvenance {
                name: a.name.clone(),
                reference: a.reference.clone(),
                commit: a.commit.clone(),
                patch_series: a
                    .patches
                    .as_ref()
                    .map(|p| p.series.clone())
                    .unwrap_or_default(),
                patches_commit: a.patches.as_ref().map(|p| p.commit.clone()),
                packaging_ref: a.dotnet.as_ref().map(|d| d.packaging.reference.clone()),
                packaging_commit: a.dotnet.as_ref().map(|d| d.packaging.commit.clone()),
                sdk_version: a.dotnet.as_ref().map(|d| d.sdk.version.clone()),
                nuget_manifest: a.dotnet.as_ref().map(|d| d.nuget.manifest.clone()),
                nuget_manifest_sha256: a.dotnet.as_ref().map(|d| d.nuget.manifest_sha256.clone()),
            })
            .collect(),
        extra_debs: extra_debs.clone(),
        // Every source axis the build actually *fetches*, classified offline by pin
        // form. A source the build never fetches has no re-fetch durability to report,
        // so it contributes no row: a distro-package kernel and a boot method with no
        // u-boot both drop out here, as does the ffmpeg `rockchip` pin (provenance
        // only — the graft ships as patches, so that tree is never cloned).
        source_durability: source_durability_rows(lock),
        restored_nodes: facts.restored_nodes.to_vec(),
        outputs: facts.outputs.to_vec(),
        sandbox_mounts: facts.sandbox.mounts.clone(),
    }
}

/// The `[[source_durability]]` rows for a lock — one per source the build fetches
/// from git: the kernel and u-boot when they are compiled, TF-A where the BL31 is built
/// from it, a Raspberry Pi's GPU firmware, the four media-accel trees
/// (mpp/librga/libmali/ffmpeg-base) when the transcode stack is built, the kernel and
/// u-boot patch series, each out-of-tree module, and each app's tree, packaging tree
/// and patch series.
///
/// The same set `update` grades at pin time, classified here offline by pin form.
/// `verify-sources` probes that set online, and the rkbin commit besides.
fn source_durability_rows(lock: &Lock) -> Vec<SourceDurability> {
    let mut rows = Vec::new();
    if let Some(k) = &lock.kernel {
        rows.push(source_durability("kernel", &k.reference, &k.commit));
    }
    if let Some(u) = &lock.uboot {
        rows.push(source_durability("uboot", &u.reference, &u.commit));
    }
    if let Some(t) = &lock.tfa {
        rows.push(source_durability("tf-a", &t.reference, &t.commit));
    }
    if let Some(g) = &lock.gpu_firmware {
        rows.push(source_durability("gpu-firmware", &g.reference, &g.commit));
    }
    // Only the trees this build compiles: a row for a tree the SoC does not have would
    // claim a fetch that never happens.
    for pin in &lock.userspace {
        rows.push(source_durability(&pin.name, &pin.reference, &pin.commit));
    }
    if let Some(ff) = &lock.ffmpeg {
        rows.push(source_durability(
            "ffmpeg-base",
            &ff.base.reference,
            &ff.base.commit,
        ));
    }
    // The two patch axes need this row more than any other. Both commits come from a
    // local checkout's HEAD rather than a resolved remote ref, so they are the pins
    // likeliest to name something that exists nowhere else — a series committed
    // locally and never pushed pins fine and is unfetchable for everyone else. This
    // manifest is the offline half of that story, published beside the image; omitting
    // them would leave the half a reader cannot re-run silent about the riskiest pin.
    for (name, pin) in [
        ("patches", &lock.patches),
        ("uboot-patches", &lock.uboot_patches),
    ] {
        if let Some(p) = pin {
            rows.push(source_durability(name, &p.reference, &p.commit));
        }
    }
    // Each out-of-tree kernel module is fetched from its own pinned repo, so its pin has
    // the same re-fetch durability question as any other source.
    for kmod in &lock.kmods {
        rows.push(source_durability(
            &format!("kmod:{}", kmod.name),
            &kmod.reference,
            &kmod.commit,
        ));
    }
    // An app fetches its own tree, its packaging tree, and its patch series, each a
    // pin of its own. The patches row matters for the reason the kernel's does: it is
    // a local checkout's HEAD.
    for app in &lock.apps {
        rows.push(source_durability(
            &format!("app:{}", app.name),
            &app.reference,
            &app.commit,
        ));
        if let Some(d) = &app.dotnet {
            rows.push(source_durability(
                &format!("app:{}:packaging", app.name),
                &d.packaging.reference,
                &d.packaging.commit,
            ));
        }
        if let Some(p) = &app.patches {
            rows.push(source_durability(
                &format!("app:{}:patches", app.name),
                &p.reference,
                &p.commit,
            ));
        }
    }
    rows
}

/// Classify one source pin's offline durability form for the manifest.
fn source_durability(source: &str, reference: &str, commit: &str) -> SourceDurability {
    SourceDurability {
        source: source.to_string(),
        reference: reference.to_string(),
        form: crate::sources::PinForm::classify(reference, commit)
            .as_str()
            .to_string(),
    }
}

/// The `[built_with]` section of a serialized manifest, read back out of it.
///
/// A document of its own so only that section is deserialized. Every other section is
/// ignored, whatever is in it. The builder can therefore be read out of a manifest whose
/// other sections this version does not parse, which is when it matters most.
#[derive(Deserialize)]
struct StampedManifest {
    built_with: BuiltWithProvenance,
}

/// Read which boot2deb produced an image out of its serialized provenance manifest.
///
/// The counterpart to [`assemble`] for the one section a *later* run acts on. A
/// reproduce flow compares the stamped builder with the running one.
///
/// The stamp is a lower bound rather than an upper bound, saying when the build worked and never
/// when it breaks. What a reader does with it is therefore advice.
///
/// # Errors
///
/// [`ConfigError::Parse`](crate::ConfigError::Parse) when the text is not a manifest
/// containing a `[built_with]` section. `path` is the file to report in that error, and
/// is not read from.
pub fn builder_stamp(
    manifest: &str,
    path: &str,
) -> Result<BuiltWithProvenance, crate::ConfigError> {
    toml::from_str::<StampedManifest>(manifest)
        .map(|stamped| stamped.built_with)
        .map_err(|source| crate::ConfigError::Parse {
            path: path.to_string(),
            source,
        })
}

impl ProvenanceManifest {
    /// Serialize to the canonical form: a banner that says what the document is and that
    /// it contains no secret, followed by the TOML body.
    pub fn to_toml_string(&self) -> Result<String, crate::ConfigError> {
        let body = toml::to_string(self).map_err(|source| crate::ConfigError::Serialize {
            what: "provenance manifest",
            source,
        })?;
        Ok(format!("{BANNER}{body}"))
    }

    /// Read a whole manifest back from its serialized form. It is the reader half of
    /// the wire format, used by every command that answers a question about a build it
    /// did not run (`diff`, `sbom`). The banner is a TOML comment, so the canonical
    /// document parses as-is.
    ///
    /// A caller that only wants the builder coordinate takes [`builder_stamp`] instead,
    /// which reads that one section.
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
        toml::from_str(text).map_err(|source| crate::ConfigError::Parse {
            path: path.to_string(),
            source,
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {

    /// A [`UserspacePin`] from a name and a [`GitPin`]-shaped fixture — the two now
    /// travel as one value.
    fn named_pin(name: &str, p: crate::lock::GitPin) -> crate::lock::UserspacePin {
        crate::lock::UserspacePin {
            name: name.into(),
            source: p.source,
            reference: p.reference,
            commit: p.commit,
            revision: 1,
            inputs_sha256: "0".repeat(64),
        }
    }
    use super::*;
    use crate::lock::*;
    use crate::model::ResolvedBuild;

    fn sample_lock() -> Lock {
        let git = |r: &str, c: &str| GitPin {
            source: "s".into(),
            reference: r.into(),
            commit: c.into(),
        };
        Lock {
            kernel: Some(KernelPin {
                id: "rk3588-mainline-7.1".into(),
                source: "ks".into(),
                reference: "v7.1.1".into(),
                commit: "kc".into(),
                revision: 1,
                config_sha256: "d".repeat(64),
            }),
            patches: Some(PatchesPin {
                series: vec!["rk3588-accel".into()],
                source: "https://example.invalid/patches.git".into(),
                reference: "main".into(),
                commit: "pc".into(),
            }),
            uboot: Some(UbootPin {
                source: "us".into(),
                reference: "v2026.04".into(),
                commit: "uc".into(),
                revision: 1,
                config_sha256: "9".repeat(64),
            }),
            uboot_patches: None,
            tfa: None,
            userspace: vec![
                named_pin("mpp", git("mainline-cma-fix", "mc")),
                named_pin("librga", git("master", "rc")),
                named_pin("libmali", git("master", "lc")),
            ],
            ffmpeg: Some(FfmpegPins {
                revision: 1,
                inputs_sha256: "0".repeat(64),
                base: git("v4l2-request-n8.1", "fbc"),
                rockchip: Some(git("8.1", "frc")),
            }),
            rootfs: Some(RootfsPin {
                distro: "debian".into(),
                suite: "forky".into(),
                manifest: "turing-rk1-media-accel-forky.pkgs.lock".into(),
                manifest_sha256: Some("mh".into()),
                source_date_epoch: 1_790_347_034,
            }),
            blobs: Some(BlobsPin {
                source: "https://example.invalid/rkbin.git".into(),
                reference: "master".into(),
                commit: "c".repeat(40),
                atf: Some("atf@sha256:0".into()),
                tpl: Some("tpl@sha256:1".into()),
                bl32: None,
            }),
            kmods: vec![],
            apps: vec![],
            extra_debs: vec![],
            gpu_firmware: None,
            snapshot: None,
        }
    }

    /// The checks a build on a host having `e2fsprogs` runs — both of them, so the
    /// join is exercised against the fuller of the two shapes it can be handed.
    fn sample_verified_with() -> Vec<String> {
        vec!["ferrosys-scan".to_string(), "e2fsck".to_string()]
    }

    /// The archive rows as the rootfs stage reports them: the signed primary mirror and
    /// the build's own pool, which is the pair every real build produces and the one that
    /// exercises both shapes — a recorded URL beside a dropped one, and a verified
    /// signature beside a deliberate absence of one.
    ///
    /// The key pair is a real one, and the two fields hold what a real resolve puts in
    /// them: the certificate primary of `Debian Archive Automatic Signing Key`, and the
    /// dedicated signing subkey that made the signature.
    fn sample_archives() -> Vec<ArchiveProvenance> {
        vec![
            ArchiveProvenance {
                index: 0,
                mirror: Some("https://deb.debian.org/debian".into()),
                local: false,
                apt_source: None,
                suite: "forky".into(),
                components: vec!["main".into(), "non-free-firmware".into()],
                release_sha256: "a".repeat(64),
                date: Some("Sun, 02 Aug 2026 08:12:34 UTC".into()),
                valid_until: Some("Sun, 09 Aug 2026 08:12:34 UTC".into()),
                signed_by: vec!["B8B80B5B623EAB6AD8775C45B7C5D7D6350947F8".into()],
                signing_key: vec!["4CB50190207B4758A3F73A796ED0E7B82643E131".into()],
            },
            ArchiveProvenance {
                index: 1,
                mirror: None,
                local: true,
                apt_source: None,
                suite: "forky".into(),
                components: vec!["main".into()],
                release_sha256: "b".repeat(64),
                date: Some("Sun, 02 Aug 2026 08:12:34 UTC".into()),
                valid_until: None,
                signed_by: Vec::new(),
                signing_key: Vec::new(),
            },
        ]
    }

    /// The filesystem record as the image stage reports it — the engine's real pin
    /// documents and a real image's geometry, so the join is exercised against the shape
    /// that actually ships. Both pins are multi-line, which is the case that decides how
    /// the manifest renders them.
    fn sample_filesystem() -> FilesystemProvenance {
        FilesystemProvenance {
            kind: "ext4".into(),
            policy_pin: "ferrosys-policy-pin 1\n\
                  compat 0x0000003c has_journal ext_attr resize_inode dir_index\n\
                  block_size 4096\n\
                  inode_size 256\n\
                  grow max\n\
                  errors remount-ro\n"
                .into(),
            reference_geometry_pin: "ferrosys-geometry-pin 1\n\
                  block_size 4096\n\
                  total_blocks 1048576\n\
                  journal_blocks 16384\n"
                .into(),
            geometry: FilesystemGeometry {
                block_size: 4096,
                total_blocks: 520_187,
                total_inodes: 130_048,
                blocks_per_group: 32768,
                inodes_per_group: 8128,
                group_count: 16,
                first_data_block: 0,
                flex_bg_size: 16,
                gdt_blocks: 1,
                reserved_gdt_blocks: 1023,
                inode_table_blocks: 508,
                reserved_blocks: 5201,
                max_grow_blocks: 2_147_483_648,
            },
        }
    }

    /// The sandbox profile as the engine resolves it, trimmed to the entries that
    /// exercise every optional field — a bind with a host source, a symlink whose
    /// source is its content, a flagged tmpfs with a data string, and a mount with
    /// neither. The posture is the real one: boot2deb selects no hardening feature and
    /// applies no resource limit, so `unavailable` and an empty list are what a build
    /// records. The real mount profile is longer; the shape is the same.
    fn sample_sandbox() -> SandboxProvenance {
        let mount = |kind: &str, target: &str| SandboxMount {
            kind: kind.into(),
            target: target.into(),
            source: None,
            fstype: None,
            flags: None,
            options: None,
            read_only: None,
        };
        SandboxProvenance {
            posture: SandboxPosture {
                root: "plain".into(),
                identity: "single".into(),
                network: "isolated".into(),
                hostname: "boot2deb".into(),
                pid_namespace: true,
                no_new_privileges: false,
                run_as: None,
                streams: SandboxStreams {
                    stdin: "null".into(),
                    stdout: "inherit".into(),
                    stderr: "inherit".into(),
                },
                hardening: "unavailable".into(),
                seccomp_instructions: None,
                keep_capabilities: None,
                rlimits: Vec::new(),
                landlock_fs: Vec::new(),
                landlock_net: Vec::new(),
                landlock_scope: None,
                landlock_abi: None,
                // A vsock socket refused by its address family, a vhost-vsock device
                // refused by its `ioctl` request, and an io_uring refused whatever its
                // arguments.
                network_filter: vec![
                    SandboxSyscallRefusal {
                        syscall: "socket".into(),
                        first_argument: Some(40),
                        second_argument: None,
                        third_argument: None,
                        errno: 97,
                    },
                    SandboxSyscallRefusal {
                        syscall: "ioctl".into(),
                        first_argument: None,
                        second_argument: Some(0x4008_af60),
                        third_argument: None,
                        errno: 25,
                    },
                    SandboxSyscallRefusal {
                        syscall: "io_uring_setup".into(),
                        first_argument: None,
                        second_argument: None,
                        third_argument: None,
                        errno: 38,
                    },
                ],
            },
            env: [
                ("PATH", "/usr/sbin:/usr/bin:/sbin:/bin"),
                ("HOME", "/root"),
                ("LC_ALL", "C.UTF-8"),
                ("TZ", "UTC"),
                ("DEBIAN_FRONTEND", "noninteractive"),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
            mounts: vec![
                mount("procfs", "/proc"),
                SandboxMount {
                    flags: Some("0x00000002".into()),
                    options: Some("mode=0755".into()),
                    ..mount("tmpfs", "/dev")
                },
                SandboxMount {
                    source: Some("/dev/null".into()),
                    read_only: Some(false),
                    ..mount("bind", "/dev/null")
                },
                SandboxMount {
                    source: Some("pts/ptmx".into()),
                    ..mount("symlink", "/dev/ptmx")
                },
            ],
        }
    }

    fn config_root() -> crate::ConfigRoot {
        crate::ConfigRoot::new(
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .ancestors()
                .nth(2)
                .unwrap()
                .to_path_buf(),
        )
    }

    fn sample_build() -> ResolvedBuild {
        // A resolution over the shipped config gives a real build point to join.
        crate::resolve_recipe(
            &config_root(),
            "turing-rk1/media-accel-forky",
            &crate::Overrides::default(),
        )
        .unwrap()
    }

    /// [`assemble`] over an owned fixture build, so a test writes one expression rather
    /// than binding the build to keep its image half alive.
    fn assembled(build: ResolvedBuild, lock: &Lock, facts: &BuildFacts) -> ProvenanceManifest {
        assemble(
            build.as_image().expect("the fixture builds an image"),
            lock,
            facts,
        )
    }

    /// [`system_identity`] over an owned fixture build, for the same reason.
    fn identity_of(build: ResolvedBuild, lock: &Lock) -> SystemIdentity {
        system_identity(build.as_image().expect("the fixture builds an image"), lock)
    }

    /// A depthcharge build — the boot method that *has* a board profile.
    fn depthcharge_build() -> ResolvedBuild {
        crate::resolve_recipe(
            &config_root(),
            "asus-c201/forky",
            &crate::Overrides::default(),
        )
        .unwrap()
    }

    /// A full RK1 media-accel manifest, assembled the way a build assembles one.
    ///
    /// Shared with the SBOM tests ([`crate::sbom`]) so a document rendered *from* a
    /// manifest is exercised against a manifest [`assemble`] actually produces, rather
    /// than against a hand-written fixture that could drift from the type. It contains
    /// every optional section — compiled kernel and u-boot, a patch series, the
    /// media-accel trees, blobs, an extra `.deb` — so a renderer's every branch is
    /// reachable from one value.
    /// The two shapes a restored row takes: a step that shipped nothing of its own,
    /// and the mixed one that leaves the root blocks describing only part of a step.
    fn sample_restored_nodes() -> Vec<RestoredNode> {
        vec![
            RestoredNode {
                step: "uboot".into(),
                outcome: "restored".into(),
            },
            RestoredNode {
                step: "userspace".into(),
                outcome: "partly restored".into(),
            },
        ]
    }

    /// A lock with every table a lock can contain, each with values of its own, so a pin
    /// that a reader drops is a pin some assertion misses. The kernel is the one the
    /// sample build resolves to.
    pub(crate) fn full_lock() -> Lock {
        use crate::lock::{AppPin, DotnetPins, GpuFirmwarePin, KmodPin, NugetPin, TfaPin};
        let mut lock = sample_lock();
        let build = sample_build();
        lock.kernel.as_mut().unwrap().id = build.image.unwrap().kernel.id().to_string();
        lock.uboot_patches = Some(PatchesPin {
            series: vec!["rk3588-uboot-fixes".into(), "turing-rk1-uboot".into()],
            source: "https://example.invalid/patches.git".into(),
            reference: "uboot-ref".into(),
            commit: "upc".into(),
        });
        lock.tfa = Some(TfaPin {
            source: "https://example.invalid/tf-a.git".into(),
            reference: "v2.16.0".into(),
            commit: "tc".into(),
        });
        lock.kmods = vec![KmodPin {
            name: "rga3".into(),
            source: "https://example.invalid/rga3.git".into(),
            reference: "main".into(),
            commit: "kmc".into(),
            revision: 1,
            inputs_sha256: "0".repeat(64),
        }];
        lock.apps = vec![AppPin {
            name: "jellyfin".into(),
            source: "https://example.invalid/jellyfin.git".into(),
            reference: "v12.4".into(),
            commit: "jc".into(),
            revision: 1,
            inputs_sha256: "0".repeat(64),
            patches: Some(PatchesPin {
                series: vec!["jellyfin".into()],
                source: "https://example.invalid/patches.git".into(),
                reference: "main".into(),
                commit: "jpc".into(),
            }),
            dotnet: Some(DotnetPins {
                packaging: GitPin {
                    source: "https://example.invalid/jellyfin-packaging.git".into(),
                    reference: "v12.4-1".into(),
                    commit: "jkc".into(),
                },
                sdk: crate::model::DotnetSdk {
                    version: "10.0.401".into(),
                    sha512: [("amd64".to_string(), "a".repeat(128))].into(),
                },
                nuget: NugetPin {
                    manifest: "x.jellyfin.nuget.lock".into(),
                    manifest_sha256: "e".repeat(64),
                },
            }),
        }];
        lock.gpu_firmware = Some(GpuFirmwarePin {
            source: "https://example.invalid/firmware.git".into(),
            reference: "1.20260915".into(),
            commit: "gc".into(),
            files: vec!["start.elf@sha256:2".into()],
        });
        lock.extra_debs = vec![crate::model::ExtraDeb {
            url: Some("https://vendor.example/foo_1.2_arm64.deb".into()),
            path: None,
            sha256: "cc".repeat(32),
            targets: vec![crate::model::ExtraDebTarget::Image],
        }];
        lock.snapshot = Some(crate::lock::SnapshotPin {
            timestamp: "20260628T083000Z".into(),
            mode: crate::lock::SnapshotMode::Off,
        });
        lock
    }

    pub(crate) fn sample_manifest() -> ProvenanceManifest {
        let mut lock = sample_lock();
        lock.extra_debs = vec![crate::model::ExtraDeb {
            url: Some("https://vendor.example/foo_1.2_arm64.deb".into()),
            path: None,
            sha256: "cc".repeat(32),
            targets: vec![crate::model::ExtraDebTarget::Image],
        }];
        manifest_of(&lock)
    }

    /// The manifest a build of `lock` writes.
    pub(crate) fn manifest_of(lock: &Lock) -> ProvenanceManifest {
        let archives = sample_archives();
        let verified = sample_verified_with();
        let build = sample_build();
        assemble(
            build.as_image().expect("the fixture builds an image"),
            lock,
            &BuildFacts {
                restored_nodes: &sample_restored_nodes(),
                outputs: &[],
                host_arch: "x86_64",
                cross: true,
                manifest_sha256: "3f2a1b0c9d8e7f6a5b4c3d2e1f0a9b8c7d6e5f4a3b2c1d0e9f8a7b6c5d4e3f2a",
                package_count: 2,
                plan: "turing-rk1-media-accel-forky.plan",
                image_bytes: 2 << 30,
                plan_sha256: "beef",
                archives: &archives,
                user: "debian",
                builder_version: "0.1.0",
                cage_version: "0.4.4",
                builder_commit: Some("abc1234"),
                builder_dirty: false,
                config_commit: None,
                config_dirty: false,
                filesystem: sample_filesystem(),
                rootfs_verified_with: &verified,
                qemu: None,
                jobs: 8,
                sandbox: sample_sandbox(),
                build_sandbox: None,
                cross_sandbox: None,
                packaging_root: None,
            },
        )
    }

    /// Every tree an image is compiled from is in its manifest: the modules, each with the
    /// repository it came from, and both patch pins, which are taken apart from each other.
    /// The document reads back to the value that wrote it with all of them present.
    #[test]
    fn the_modules_and_both_patch_pins_are_recorded() {
        let lock = full_lock();
        let prov = manifest_of(&lock);
        assert_eq!(
            prov.kmods,
            [KmodSourceProvenance {
                name: "rga3".into(),
                source: "https://example.invalid/rga3.git".into(),
                reference: "main".into(),
                commit: "kmc".into(),
            }]
        );
        let s = &prov.sources;
        assert_eq!(s.patches_ref.as_deref(), Some("main"));
        assert_eq!(s.patches_commit.as_deref(), Some("pc"));
        assert_eq!(
            s.uboot_patch_series,
            ["rk3588-uboot-fixes", "turing-rk1-uboot"]
        );
        assert_eq!(s.uboot_patches_ref.as_deref(), Some("uboot-ref"));
        assert_eq!(s.uboot_patches_commit.as_deref(), Some("upc"));
        for source in [&s.patches_source, &s.uboot_patches_source] {
            assert_eq!(
                source.as_deref(),
                Some("https://example.invalid/patches.git")
            );
        }
        let text = prov.to_toml_string().unwrap();
        assert!(text.contains("[[kmods]]"), "{text}");
        assert_eq!(
            ProvenanceManifest::from_toml_str(&text, "full.provenance.toml").unwrap(),
            prov
        );

        // A board with no module and a pristine u-boot records neither.
        let text = manifest_of(&sample_lock()).to_toml_string().unwrap();
        assert!(!text.contains("[[kmods]]"), "{text}");
        assert!(!text.contains("uboot_patches"), "{text}");
    }

    /// An archive a feature adds is recorded under its `[[apt_sources]]` name, matched on
    /// the URL the resolve and the config share. The distribution's own archive and the
    /// build's pool have no such name.
    #[test]
    fn an_archive_a_feature_adds_is_recorded_under_its_name() {
        let root = config_root();
        let build = crate::resolve_recipe(
            &root,
            "turing-rk1/forky+media-accel-rockchip+jellyfin+jellyfin-rockchip+vulkan+avs-decode",
            &crate::Overrides::default(),
        )
        .unwrap();
        let source = build.image.as_ref().unwrap().apt_sources[0].clone();
        let mut archives = sample_archives();
        archives.push(ArchiveProvenance {
            mirror: Some(format!("{}/", source.uri.trim_end_matches('/'))),
            ..archives[0].clone()
        });
        let lock = sample_lock();
        let verified = sample_verified_with();
        let nodes = sample_restored_nodes();
        let prov = assembled(
            build,
            &lock,
            &BuildFacts {
                restored_nodes: &nodes,
                outputs: &[],
                host_arch: "x86_64",
                cross: true,
                manifest_sha256: "abc123",
                package_count: 2,
                plan: "sample.plan",
                image_bytes: 2 << 30,
                plan_sha256: "beef",
                archives: &archives,
                user: "debian",
                builder_version: "0.1.0",
                cage_version: "0.4.4",
                builder_commit: None,
                builder_dirty: false,
                config_commit: None,
                config_dirty: false,
                filesystem: sample_filesystem(),
                rootfs_verified_with: &verified,
                qemu: None,
                jobs: 8,
                sandbox: sample_sandbox(),
                build_sandbox: None,
                cross_sandbox: None,
                packaging_root: None,
            },
        );
        assert_eq!(
            prov.archives
                .iter()
                .map(|a| a.apt_source.as_deref())
                .collect::<Vec<_>>(),
            [None, None, Some(source.name.as_str())]
        );
    }

    #[test]
    fn a_restored_step_is_named_in_the_document_and_an_all_compiled_build_has_no_list() {
        // The three provisioned-root blocks describe the roots that stood up *for this
        // run*. Where a step's outputs came from an earlier one, that has to be legible
        // — otherwise the blocks read as a claim about every `.deb` in the image.
        let text = sample_manifest().to_toml_string().unwrap();
        assert!(text.contains("[[restored_nodes]]"), "{text}");
        assert!(text.contains("step = \"uboot\""), "{text}");
        assert!(text.contains("outcome = \"partly restored\""), "{text}");

        // A build that compiled everything writes no list at all, rather than an empty
        // one — there is nothing for a reader to reconcile against the root blocks.
        let mut compiled_everything = sample_manifest();
        compiled_everything.restored_nodes.clear();
        assert!(!compiled_everything
            .to_toml_string()
            .unwrap()
            .contains("restored_nodes"));
    }

    /// The scoped reader returns the `[credentials]` table and validates nothing else in
    /// the manifest, and the table it returns contains no password.
    #[test]
    fn manifest_credentials_reads_one_table_and_only_its_shape() {
        // A full manifest, rendered and read back through the scoped reader:
        // the credential arrives, and nothing else in the manifest is validated
        // — asserted by reading a document whose other tables are junk.
        let facts = BuildFacts {
            restored_nodes: &[],
            outputs: &[],
            host_arch: "x86_64",
            cross: true,
            manifest_sha256: "abc",
            package_count: 1,
            plan: "sample.plan",
            image_bytes: 2 << 30,
            plan_sha256: "0d0e",
            archives: &sample_archives(),
            user: "debian",
            builder_version: "0.0.0-test",
            cage_version: "0.4.4",
            builder_commit: None,
            builder_dirty: false,
            config_commit: None,
            config_dirty: false,
            filesystem: sample_filesystem(),
            rootfs_verified_with: &sample_verified_with(),
            qemu: None,
            jobs: 8,
            sandbox: sample_sandbox(),
            build_sandbox: None,
            cross_sandbox: None,
            packaging_root: None,
        };
        let manifest = assembled(sample_build(), &sample_lock(), &facts);
        let text = manifest.to_toml_string().unwrap();
        let creds = manifest_credentials(&text, "m.toml").unwrap();
        assert_eq!(creds, manifest.credentials);

        let scoped = "[image]\nnot_a_real_key = 1\n\n[credentials]\nuser = \"debian\"\n\
                      note = \"n\"\npassword_source = \"generated\"\nexpires = true\n\
                      sudo = \"nopasswd\"\nauthorized_keys = []\n";
        assert_eq!(
            manifest_credentials(scoped, "m.toml").unwrap().user,
            "debian"
        );

        // A document with no credentials table is an error naming the path.
        let err = manifest_credentials("[image]\n", "old.toml")
            .unwrap_err()
            .to_string();
        assert!(err.contains("old.toml"), "{err}");
    }

    /// The identity document ships **inside** the image, so it must not contain the
    /// account record the provenance manifest keeps. The two documents are assembled from
    /// overlapping inputs, so this asserts the boundary rather than trusting it: a field
    /// added to `SystemIdentity` by copying a line from `assemble` fails here.
    #[test]
    fn the_on_device_identity_contains_no_secret() {
        let lock = sample_lock();
        let text = identity_of(sample_build(), &lock).to_toml_string().unwrap();
        // The banner *documents* that the file contains no secret, so it says the words.
        // What must not contain them is the data.
        let body: String = text
            .lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .collect();

        for forbidden in ["password", "credentials", "shadow", "secret"] {
            assert!(
                !body.contains(forbidden),
                "identity data contains `{forbidden}`, which must not ship inside an image:\n{text}"
            );
        }
        // And it is genuinely a subset: the manifest *does* contain the account record,
        // so the two documents are being compared, not two spellings of the same thing.
        let facts = BuildFacts {
            restored_nodes: &[],
            outputs: &[],
            host_arch: "x86_64",
            cross: true,
            manifest_sha256: "abc",
            package_count: 1,
            plan: "sample.plan",
            image_bytes: 2 << 30,
            plan_sha256: "0d0e",
            archives: &sample_archives(),
            user: "debian",
            builder_version: "0.0.0-test",
            cage_version: "0.4.4",
            builder_commit: Some("deadbeef1234"),
            builder_dirty: false,
            config_commit: None,
            config_dirty: false,
            filesystem: sample_filesystem(),
            rootfs_verified_with: &sample_verified_with(),
            qemu: Some(QemuProvenance {
                resolved: None,
                interpreter: "/usr/bin/qemu-aarch64-static".into(),
                sha256: "d1e8a70b5ccab1dc2f56bbf7e99f064a7ef7d3e7f0b9b26a20a4b0c7e5c0a911".into(),
                version: Some("qemu-aarch64 version 9.2.0 (Debian 1:9.2.0+ds-1)".into()),
            }),
            jobs: 8,
            sandbox: sample_sandbox(),
            build_sandbox: None,
            cross_sandbox: None,
            packaging_root: None,
        };
        let manifest = assembled(sample_build(), &lock, &facts)
            .to_toml_string()
            .unwrap();
        assert!(
            manifest.contains("[credentials]"),
            "the manifest is the document that has it"
        );
    }

    /// The manifest is made to be shared, so the generated password is in neither its
    /// text nor its parsed form: no key in `[credentials]` contains it, and the note says
    /// where it is instead.
    #[test]
    fn the_manifest_contains_no_password() {
        let facts = BuildFacts {
            restored_nodes: &[],
            outputs: &[],
            host_arch: "x86_64",
            cross: true,
            manifest_sha256: "abc",
            package_count: 1,
            plan: "sample.plan",
            image_bytes: 2 << 30,
            plan_sha256: "0d0e",
            archives: &sample_archives(),
            user: "debian",
            builder_version: "0.0.0-test",
            cage_version: "0.4.4",
            builder_commit: None,
            builder_dirty: false,
            config_commit: None,
            config_dirty: false,
            filesystem: sample_filesystem(),
            rootfs_verified_with: &sample_verified_with(),
            qemu: None,
            jobs: 8,
            sandbox: sample_sandbox(),
            build_sandbox: None,
            cross_sandbox: None,
            packaging_root: None,
        };
        let text = assembled(sample_build(), &sample_lock(), &facts)
            .to_toml_string()
            .unwrap();
        let parsed: toml::Value = toml::from_str(&text).unwrap();
        let credentials = parsed["credentials"].as_table().unwrap();
        assert!(!credentials.contains_key("password"), "{text}");
        assert!(!text.contains("password ="), "{text}");
        assert!(
            credentials["note"]
                .as_str()
                .unwrap()
                .contains("credentials file"),
            "{text}"
        );
    }

    /// The board profile is the reason the file exists: it is not recoverable from the
    /// disk, and `depthchargectl` otherwise reads it off the *running* board's HWID —
    /// which a tool running somewhere else cannot do.
    #[test]
    fn the_identity_records_the_depthcharge_board_and_omits_it_otherwise() {
        let lock = sample_lock();

        let dc = identity_of(depthcharge_build(), &lock);
        assert_eq!(dc.image.boot_method, "depthcharge");
        assert_eq!(dc.image.board.as_deref(), Some("speedy"));
        assert!(dc.to_toml_string().unwrap().contains("board = \"speedy\""));

        // A boot method with no board profile records none, rather than an empty string
        // a reader would have to special-case.
        let rk = identity_of(sample_build(), &lock);
        assert_eq!(rk.image.boot_method, "rockchip-rkbin");
        assert_eq!(rk.image.board, None);
        assert!(!rk.to_toml_string().unwrap().contains("board"));

        // The BL31 provider is the u-boot board's counterpart: recorded where the build
        // packed one, absent where the firmware is the board's own.
        assert_eq!(rk.image.bl31.as_deref(), Some("rkbin"));
        assert_eq!(dc.image.bl31, None);
        assert!(!dc.to_toml_string().unwrap().contains("bl31"));
    }

    /// The document is a wire format read by independently-versioned programs, so the
    /// schema version must be present, must serialize ahead of every table (TOML rejects
    /// a top-level scalar after one), and the whole thing must re-parse.
    #[test]
    fn the_identity_is_a_versioned_parseable_document() {
        let text = identity_of(depthcharge_build(), &sample_lock())
            .to_toml_string()
            .unwrap();
        assert!(text.starts_with("# boot2deb image identity"));

        let parsed: toml::Value = toml::from_str(&text).unwrap();
        assert_eq!(parsed["version"].as_integer(), Some(1));
        assert_eq!(parsed["image"]["device"].as_str(), Some("asus-c201"));
        assert_eq!(parsed["image"]["layout"].as_str(), Some("combined"));

        // A distro kernel gives its package and pins no commit; that pairing is what
        // tells a reader an upgrade arrives via apt rather than a hand-placed .deb.
        assert_eq!(parsed["kernel"]["flavor"].as_str(), Some("distro-package"));
        assert_eq!(
            parsed["kernel"]["package"].as_str(),
            Some("linux-image-armmp")
        );

        // `version` must precede `[image]` in the serialized text, not merely exist.
        let v = text.find("version = 1").expect("version scalar");
        assert!(v < text.find("[image]").expect("image table"));
    }

    /// `[rootfs]` pins which package bytes shipped; `[[archives]]` says what they were
    /// selected from, which no other section records. Both halves of that record are
    /// checked here: the external mirror keeps its URL and its signer, and the build's
    /// own pool keeps neither — its URL is a path on the build host, and it is trusted
    /// unsigned, which the empty list states rather than omits.
    #[test]
    fn the_archive_list_records_what_the_rootfs_was_selected_from() {
        let archives = sample_archives();
        let facts = BuildFacts {
            restored_nodes: &[],
            outputs: &[],
            host_arch: "x86_64",
            cross: true,
            manifest_sha256: "abc123",
            package_count: 223,
            plan: "turing-rk1-forky.plan",
            image_bytes: 2 << 30,
            plan_sha256: "beef",
            archives: &archives,
            user: "debian",
            builder_version: "0.0.0-test",
            cage_version: "0.4.4",
            builder_commit: None,
            builder_dirty: false,
            config_commit: None,
            config_dirty: false,
            filesystem: sample_filesystem(),
            rootfs_verified_with: &[],
            qemu: None,
            jobs: 8,
            sandbox: sample_sandbox(),
            build_sandbox: None,
            cross_sandbox: None,
            packaging_root: None,
        };
        let text = assembled(sample_build(), &sample_lock(), &facts)
            .to_toml_string()
            .unwrap();
        let parsed: toml::Value = toml::from_str(&text).unwrap();

        // The plan is named beside the manifest it accompanies, so a reader holding the
        // image can find the document a `reproduce` replays.
        let rootfs = parsed["rootfs"].as_table().unwrap();
        assert_eq!(rootfs["plan"].as_str(), Some("turing-rk1-forky.plan"));
        assert_eq!(rootfs["plan_sha256"].as_str(), Some("beef"));

        let rows = parsed["archives"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["index"].as_integer(), Some(0));
        assert_eq!(
            rows[0]["mirror"].as_str(),
            Some("https://deb.debian.org/debian")
        );
        assert_eq!(rows[0]["local"].as_bool(), Some(false));
        assert_eq!(rows[0]["signed_by"].as_array().unwrap().len(), 1);

        assert_eq!(rows[1]["local"].as_bool(), Some(true));
        assert!(
            rows[1].get("mirror").is_none(),
            "the pool's per-run path must not reach the manifest:\n{text}"
        );
        assert!(
            rows[1]["signed_by"].as_array().unwrap().is_empty(),
            "trusted-unsigned is written as an empty list, not omitted:\n{text}"
        );
    }

    /// A fitted `image_size` records a rule, so the realized size has to be recorded
    /// separately or the manifest cannot answer how large its own image is. The two keys
    /// are independent by construction: this asserts the recorded bytes come from the
    /// build rather than from re-parsing the authored string, which for `fit+20%` is not
    /// a number at all.
    #[test]
    fn a_fitted_image_records_the_size_it_realized_and_not_only_the_rule() {
        let archives = sample_archives();
        let facts = |image_bytes| BuildFacts {
            restored_nodes: &[],
            outputs: &[],
            host_arch: "x86_64",
            cross: true,
            manifest_sha256: "abc123",
            package_count: 223,
            image_bytes,
            plan: "sample.plan",
            plan_sha256: "beef",
            archives: &archives,
            user: "debian",
            builder_version: "0.0.0-test",
            cage_version: "0.4.4",
            builder_commit: None,
            builder_dirty: false,
            config_commit: None,
            config_dirty: false,
            filesystem: sample_filesystem(),
            rootfs_verified_with: &[],
            qemu: None,
            jobs: 8,
            sandbox: sample_sandbox(),
            build_sandbox: None,
            cross_sandbox: None,
            packaging_root: None,
        };
        let mut build = sample_build();
        build.image.as_mut().unwrap().image_size = "fit+20%".into();

        let text = assembled(build, &sample_lock(), &facts(917_533_184))
            .to_toml_string()
            .unwrap();
        let parsed: toml::Value = toml::from_str(&text).unwrap();
        assert_eq!(parsed["image"]["image_size"].as_str(), Some("fit+20%"));
        assert_eq!(
            parsed["image"]["image_bytes"].as_integer(),
            Some(917_533_184),
            "the realized size is the build's, not a re-parsing of the rule:\n{text}"
        );
    }

    /// The builder stamp is the one section a *later* run reads back, so the write and
    /// the read are checked to agree here rather than in two places that can drift.
    #[test]
    fn the_builder_stamp_reads_back_out_of_a_rendered_manifest() {
        let archives = sample_archives();
        let facts = BuildFacts {
            restored_nodes: &[],
            outputs: &[],
            host_arch: "x86_64",
            cross: true,
            manifest_sha256: "abc123",
            package_count: 223,
            plan: "sample.plan",
            image_bytes: 2 << 30,
            plan_sha256: "beef",
            archives: &archives,
            user: "debian",
            builder_version: "0.4.2",
            cage_version: "0.4.4",
            builder_commit: Some("deadbeef1234"),
            builder_dirty: false,
            config_commit: None,
            config_dirty: false,
            filesystem: sample_filesystem(),
            rootfs_verified_with: &[],
            qemu: None,
            jobs: 8,
            sandbox: sample_sandbox(),
            build_sandbox: None,
            cross_sandbox: None,
            packaging_root: None,
        };
        let text = assembled(sample_build(), &sample_lock(), &facts)
            .to_toml_string()
            .unwrap();
        let stamp = builder_stamp(&text, "sample.provenance.toml").unwrap();
        assert_eq!(stamp.version, "0.4.2");
        assert_eq!(stamp.commit.as_deref(), Some("deadbeef1234"));
        assert!(!stamp.dirty);

        // A document that is not a manifest is reported with the file it was read from,
        // so the operator learns which path was wrong rather than only that a parse
        // failed.
        let err = builder_stamp("[image]\ndevice = \"x\"\n", "elsewhere.toml").unwrap_err();
        assert!(err.to_string().contains("elsewhere.toml"), "{err}");
    }

    /// A lock pinning nothing but the rootfs — the shape behind a manifest whose every
    /// optional section is absent. A distro-kernel board fetches no source at all, so
    /// this is a real lock and not only a degenerate one.
    fn bare_lock() -> Lock {
        Lock {
            kernel: None,
            patches: None,
            uboot: None,
            uboot_patches: None,
            tfa: None,
            userspace: Vec::new(),
            ffmpeg: None,
            rootfs: Some(RootfsPin {
                distro: "debian".into(),
                suite: "forky".into(),
                manifest: "asus-c201-forky.pkgs.lock".into(),
                manifest_sha256: None,
                source_date_epoch: 1_790_347_034,
            }),
            blobs: None,
            kmods: vec![],
            apps: vec![],
            extra_debs: vec![],
            gpu_firmware: None,
            snapshot: None,
        }
    }

    /// The manifest is a wire format: `diff` and `sbom` answer questions about builds
    /// they did not run by reading it back, and the document is documented as readable
    /// by other programs. This pins both directions of that contract, so the writer
    /// cannot drift into emitting something the reader rejects.
    ///
    /// Both extremes are exercised. The full document catches a field that serializes
    /// to a form it cannot be parsed from; the bare one catches the opposite failure —
    /// a skipped absent field the reader would demand — which is what the `default` on
    /// every `skip_serializing_if` field provides.
    #[test]
    fn a_rendered_manifest_parses_back_to_the_value_that_wrote_it() {
        let archives = sample_archives();
        let verified = sample_verified_with();
        let root = |manifest: &str, arch: &str| ProvisionedRootProvenance {
            suite: "forky".into(),
            architecture: arch.into(),
            manifest: manifest.into(),
            manifest_sha256: "f00d".into(),
            package_count: 312,
        };
        let mut lock = sample_lock();
        lock.extra_debs = vec![crate::model::ExtraDeb {
            url: Some("https://vendor.example/x_1_arm64.deb".into()),
            path: None,
            sha256: "aa".repeat(32),
            targets: vec![crate::model::ExtraDebTarget::Image],
        }];
        let full = assembled(
            sample_build(),
            &lock,
            &BuildFacts {
                restored_nodes: &[],
                outputs: &[],
                host_arch: "x86_64",
                cross: true,
                manifest_sha256: "abc123",
                package_count: 223,
                plan: "sample.plan",
                image_bytes: 2 << 30,
                plan_sha256: "beef",
                archives: &archives,
                user: "debian",
                builder_version: "0.4.2",
                cage_version: "0.4.4",
                builder_commit: Some("deadbeef1234"),
                builder_dirty: true,
                config_commit: None,
                config_dirty: false,
                filesystem: sample_filesystem(),
                rootfs_verified_with: &verified,
                qemu: Some(QemuProvenance {
                    resolved: Some("/usr/bin/qemu-aarch64-static".into()),
                    interpreter: "/usr/bin/qemu-aarch64-static".into(),
                    sha256: "d1".repeat(32),
                    version: Some("qemu-aarch64 version 9.2.0".into()),
                }),
                jobs: 8,
                sandbox: sample_sandbox(),
                build_sandbox: Some(root("media-accel-forky.sandbox.pkgs", "arm64")),
                cross_sandbox: Some(root("media-accel-forky.cross.pkgs", "amd64")),
                packaging_root: Some(root("media-accel-forky.packaging.pkgs", "amd64")),
            },
        );
        let text = full.to_toml_string().unwrap();
        assert_eq!(
            ProvenanceManifest::from_toml_str(&text, "sample.provenance.toml").unwrap(),
            full
        );

        let bare = assembled(
            depthcharge_build(),
            &bare_lock(),
            &BuildFacts {
                restored_nodes: &[],
                outputs: &[],
                host_arch: "x86_64",
                cross: true,
                manifest_sha256: "abc123",
                package_count: 223,
                plan: "bare.plan",
                image_bytes: 2 << 30,
                plan_sha256: "beef",
                archives: &[],
                user: "debian",
                builder_version: "0.4.2",
                cage_version: "0.4.4",
                builder_commit: None,
                builder_dirty: false,
                config_commit: None,
                config_dirty: false,
                filesystem: sample_filesystem(),
                rootfs_verified_with: &[],
                qemu: None,
                jobs: 8,
                sandbox: sample_sandbox(),
                build_sandbox: None,
                cross_sandbox: None,
                packaging_root: None,
            },
        );
        // The writer really does skip them; without that this half proves nothing.
        let text = bare.to_toml_string().unwrap();
        assert!(!text.contains("[blobs]"), "{text}");
        assert!(!text.contains("[gpu_firmware]"), "{text}");
        assert!(!text.contains("[[archives]]"), "{text}");
        assert_eq!(
            ProvenanceManifest::from_toml_str(&text, "bare.provenance.toml").unwrap(),
            bare
        );

        // A document that is not a manifest is reported with the file it was read from,
        // so the operator learns which path was wrong rather than only that a parse
        // failed.
        let err =
            ProvenanceManifest::from_toml_str("device = \"x\"\n", "elsewhere.toml").unwrap_err();
        assert!(err.to_string().contains("elsewhere.toml"), "{err}");
    }

    /// A Raspberry Pi's lock pins its GPU firmware and no rkbin blobs, and its manifest
    /// records exactly that: a `[gpu_firmware]` table with the repository, the ref, the
    /// commit and every file's hash, no `[blobs]`, and a document that reads back to the
    /// value that wrote it. A board that boots any other way records no such table.
    #[test]
    fn a_gpu_firmware_pin_is_recorded_and_parses_back() {
        let root = config_root();
        let recipe = "raspberrypi-zero-w/forky";
        let build = crate::resolve_recipe(&root, recipe, &crate::Overrides::default()).unwrap();
        let lock = root
            .lock(&crate::BuildPoint::parse(recipe).unwrap())
            .unwrap();
        let pin = lock
            .gpu_firmware
            .clone()
            .expect("the recipe pins its GPU firmware");
        let facts = BuildFacts {
            restored_nodes: &[],
            outputs: &[],
            host_arch: "x86_64",
            cross: true,
            manifest_sha256: "abc123",
            package_count: 223,
            plan: "rpi.plan",
            image_bytes: 2 << 30,
            plan_sha256: "beef",
            archives: &[],
            user: "debian",
            builder_version: "0.4.2",
            cage_version: "0.4.4",
            builder_commit: None,
            builder_dirty: false,
            config_commit: None,
            config_dirty: false,
            filesystem: sample_filesystem(),
            rootfs_verified_with: &[],
            qemu: None,
            jobs: 8,
            sandbox: sample_sandbox(),
            build_sandbox: None,
            cross_sandbox: None,
            packaging_root: None,
        };
        let prov = assembled(build, &lock, &facts);
        assert_eq!(
            prov.gpu_firmware,
            Some(GpuFirmwareProvenance {
                source: pin.source,
                reference: pin.reference,
                commit: pin.commit,
                files: pin.files,
            })
        );
        assert_eq!(prov.blobs, None);

        let text = prov.to_toml_string().unwrap();
        assert!(text.contains("[gpu_firmware]"), "{text}");
        assert!(text.contains("bootcode.bin@sha256:"), "{text}");
        assert!(!text.contains("[blobs]"), "{text}");
        assert_eq!(
            ProvenanceManifest::from_toml_str(&text, "rpi.provenance.toml").unwrap(),
            prov
        );

        let rk1 = assembled(sample_build(), &sample_lock(), &facts);
        assert_eq!(rk1.gpu_firmware, None);
        assert!(!rk1.to_toml_string().unwrap().contains("[gpu_firmware]"));
    }

    /// The identity document is parsed by programs versioned independently of
    /// boot2deb, so it round-trips for the same reason the manifest does.
    #[test]
    fn a_rendered_identity_parses_back_to_the_value_that_wrote_it() {
        let identity = identity_of(depthcharge_build(), &sample_lock());
        let text = identity.to_toml_string().unwrap();
        assert_eq!(
            SystemIdentity::from_toml_str(&text, "image.toml").unwrap(),
            identity
        );

        // A reader of this schema accepts a document a later boot2deb wrote: the
        // version says what it is, and a key this reader does not know is not an error.
        let extended = format!("{text}\n[future]\nkey = \"value\"\n");
        assert_eq!(
            SystemIdentity::from_toml_str(&extended, "image.toml").unwrap(),
            identity
        );
    }

    /// The pressed marker serializes as a `[pressed]` table and round-trips; an
    /// un-pressed identity contains no trace of it, which is what lets a reader take
    /// the table's absence as "this file is the canonical artifact".
    #[test]
    fn the_pressed_marker_is_part_of_the_identity_document() {
        let mut identity = identity_of(depthcharge_build(), &sample_lock());
        assert!(!identity.to_toml_string().unwrap().contains("[pressed]"));

        identity.pressed = Some(IdentityPressed {
            source: "asus-c201-forky".into(),
            fresh_identity: false,
            copies: vec!["/etc/site.conf".into()],
            debs: vec!["myapp_1.0_armhf.deb".into()],
            embedded_image: None,
        });
        let text = identity.to_toml_string().unwrap();
        assert!(text.contains("[pressed]"), "{text}");
        assert!(
            !text.contains("embedded_image"),
            "an absent addition kind is omitted, not null: {text}"
        );
        assert!(
            !text.contains("fresh_identity"),
            "the recipe's own identity is the unmarked case: {text}"
        );
        assert_eq!(
            SystemIdentity::from_toml_str(&text, "image.toml").unwrap(),
            identity
        );
    }

    /// A press that drew a fresh identity, and added nothing, still says so: the table is
    /// what tells a reader the disk's identifiers are not the recipe's.
    #[test]
    fn a_fresh_identity_is_recorded_in_the_pressed_marker() {
        let mut identity = identity_of(depthcharge_build(), &sample_lock());
        identity.pressed = Some(IdentityPressed {
            source: "asus-c201-forky".into(),
            fresh_identity: true,
            copies: Vec::new(),
            debs: Vec::new(),
            embedded_image: None,
        });
        let text = identity.to_toml_string().unwrap();
        assert!(text.contains("fresh_identity = true"), "{text}");
        assert!(!text.contains("copies"), "{text}");
        assert_eq!(
            SystemIdentity::from_toml_str(&text, "image.toml").unwrap(),
            identity
        );
    }

    #[test]
    fn assembles_and_serializes_to_toml() {
        let build = sample_build();
        let lock = sample_lock();
        let facts = BuildFacts {
            restored_nodes: &[],
            outputs: &[],
            host_arch: "x86_64",
            cross: true,
            manifest_sha256: "abc123",
            package_count: 223,
            plan: "sample.plan",
            image_bytes: 2 << 30,
            plan_sha256: "0d0e",
            archives: &sample_archives(),
            user: "debian",
            builder_version: "0.0.0-test",
            cage_version: "0.4.4",
            builder_commit: Some("cafef00dbabe"),
            builder_dirty: false,
            config_commit: Some("0ddba11c0ffe"),
            config_dirty: true,
            filesystem: sample_filesystem(),
            rootfs_verified_with: &sample_verified_with(),
            qemu: Some(QemuProvenance {
                resolved: None,
                interpreter: "/usr/bin/qemu-aarch64-static".into(),
                sha256: "d1e8a70b5ccab1dc2f56bbf7e99f064a7ef7d3e7f0b9b26a20a4b0c7e5c0a911".into(),
                version: Some("qemu-aarch64 version 9.2.0 (Debian 1:9.2.0+ds-1)".into()),
            }),
            jobs: 8,
            sandbox: sample_sandbox(),
            build_sandbox: None,
            cross_sandbox: None,
            packaging_root: None,
        };
        let prov = assembled(build, &lock, &facts);
        assert_eq!(prov.sources.kernel_commit.as_deref(), Some("kc"));
        assert_eq!(prov.sources.kernel_flavor, "mainline");
        let media = prov
            .sources
            .media_accel
            .as_ref()
            .expect("media-accel build has sources");
        assert_eq!(media.ffmpeg_rockchip_ref.as_deref(), Some("8.1"));
        assert_eq!(prov.rootfs.manifest_sha256, "abc123");
        assert_eq!(prov.rootfs.package_count, 223);
        assert_eq!(prov.toolchain.host_arch, "x86_64");
        assert!(prov.toolchain.cross);
        // Per-source durability form is recorded offline: the sample pins all
        // use named refs (a ref that is not the bare commit), so every one is named-ref.
        assert_eq!(
            prov.source_durability
                .iter()
                .map(|s| s.source.as_str())
                .collect::<Vec<_>>(),
            [
                "kernel",
                "uboot",
                "mpp",
                "librga",
                "libmali",
                "ffmpeg-base",
                "patches"
            ]
        );
        assert!(prov.source_durability.iter().all(|s| s.form == "named-ref"));

        let text = prov.to_toml_string().unwrap();
        assert!(text.starts_with("# boot2deb provenance manifest"));
        // Every section is present and the join passed the pins through.
        for needle in [
            "[image]",
            "[sources]",
            "[rootfs]",
            "[filesystem]",
            "[blobs]",
            "[toolchain]",
            "[built_with]",
            "[credentials]",
            "kernel_commit = \"kc\"",
            "manifest_sha256 = \"abc123\"",
            "version = \"0.0.0-test\"",
        ] {
            assert!(
                text.contains(needle),
                "provenance TOML missing {needle}:\n{text}"
            );
        }
        // The emitted document is valid TOML (guards the section field ordering —
        // a scalar after a nested table would be a parse error).
        let parsed: toml::Value = toml::from_str(&text).unwrap();
        assert_eq!(
            parsed["sources"]["media_accel"]["ffmpeg_base_commit"].as_str(),
            Some("fbc")
        );
        assert_eq!(
            parsed["image"]["features"][0].as_str(),
            Some("media-accel-rockchip")
        );
        // The builder stamp: an as-built record of which boot2deb produced the image.
        assert_eq!(parsed["built_with"]["version"].as_str(), Some("0.0.0-test"));
        assert_eq!(
            parsed["built_with"]["commit"].as_str(),
            Some("cafef00dbabe")
        );
        assert_eq!(parsed["built_with"]["dirty"].as_bool(), Some(false));
        // The config tree is the *other* half of the same question, and it is recorded
        // separately because it moves separately: this fixture builds a config tree that
        // is not the binary's own checkout, which is what an installed boot2deb does
        // every time.
        assert_eq!(
            parsed["built_with"]["config_commit"].as_str(),
            Some("0ddba11c0ffe")
        );
        assert_eq!(parsed["built_with"]["config_dirty"].as_bool(), Some(true));
        // The filesystem record: the on-disk contract the rootfs was formatted to, which
        // no source pin covers. Both of the formatter's pin documents survive the join
        // and the TOML round-trip whole — line breaks included, so each stays the
        // document the formatter emitted rather than a re-spelling of it.
        assert_eq!(parsed["filesystem"]["kind"].as_str(), Some("ext4"));
        assert_eq!(
            parsed["filesystem"]["policy_pin"].as_str(),
            Some(sample_filesystem().policy_pin.as_str())
        );
        assert_eq!(
            parsed["filesystem"]["reference_geometry_pin"].as_str(),
            Some(sample_filesystem().reference_geometry_pin.as_str())
        );
        // And each renders as a readable multi-line string rather than one line of
        // escapes, which is the whole reason they are worth recording verbatim.
        assert!(
            text.contains("policy_pin = \"\"\"\nferrosys-policy-pin 1\n"),
            "the policy pin document must render multi-line:\n{text}"
        );
        assert!(
            text.contains("reference_geometry_pin = \"\"\"\nferrosys-geometry-pin 1\n"),
            "the reference geometry pin document must render multi-line:\n{text}"
        );
        // The realized geometry is written to its own subtable, after the scalars above.
        assert_eq!(
            parsed["filesystem"]["geometry"]["total_blocks"].as_integer(),
            Some(520_187)
        );
        assert_eq!(
            parsed["filesystem"]["geometry"]["reserved_gdt_blocks"].as_integer(),
            Some(1023)
        );
        assert_eq!(
            parsed["filesystem"]["geometry"]["max_grow_blocks"].as_integer(),
            Some(2_147_483_648)
        );
        // No extra_debs in this build → the array-of-tables is omitted entirely.
        assert!(!text.contains("extra_debs"));
    }

    /// Both patch axes take their commit from a local checkout's HEAD, so they are the
    /// pins likeliest to be unfetchable — and the manifest is the only place an
    /// image's own reader can see that. The rest of the durability story
    /// (`verify-sources`) needs a network; this half must not omit what that half
    /// calls the axis needing the check most.
    #[test]
    fn both_patch_axes_get_a_durability_row() {
        let mut lock = sample_lock();
        lock.uboot_patches = Some(PatchesPin {
            series: vec!["rk3576-display".into()],
            source: "https://example.invalid/patches.git".into(),
            // A bare commit as its own reference is the unfetchable form, and this is
            // the axis it happens to: it is graded, not silently dropped.
            reference: "0123456789abcdef0123456789abcdef01234567".into(),
            commit: "0123456789abcdef0123456789abcdef01234567".into(),
        });
        let rows = source_durability_rows(&lock);
        let kernel_patches = rows.iter().find(|r| r.source == "patches").unwrap();
        assert_eq!(kernel_patches.form, "named-ref");
        let uboot_patches = rows.iter().find(|r| r.source == "uboot-patches").unwrap();
        assert_eq!(uboot_patches.form, "bare-commit");
        // A build with neither axis contributes neither row, like every other pin.
        lock.patches = None;
        lock.uboot_patches = None;
        assert!(!source_durability_rows(&lock)
            .iter()
            .any(|r| r.source.contains("patches")));
    }

    /// TF-A and a Raspberry Pi's GPU firmware are fetched from git, so each pin gets a
    /// row where the lock has it, and none where it does not.
    #[test]
    fn the_tfa_and_gpu_firmware_pins_get_durability_rows() {
        let mut lock = sample_lock();
        let commit = "0123456789abcdef0123456789abcdef01234567";
        lock.tfa = Some(TfaPin {
            source: "https://example.invalid/trusted-firmware-a.git".into(),
            reference: "v2.14".into(),
            commit: commit.into(),
        });
        lock.gpu_firmware = Some(GpuFirmwarePin {
            source: "https://example.invalid/firmware.git".into(),
            reference: "1.20260915".into(),
            commit: commit.into(),
            files: vec![format!("start.elf@sha256:{}", "a".repeat(64))],
        });
        let rows = source_durability_rows(&lock);
        for (source, reference) in [("tf-a", "v2.14"), ("gpu-firmware", "1.20260915")] {
            let row = rows.iter().find(|r| r.source == source).unwrap();
            assert_eq!(row.reference, reference);
            assert_eq!(row.form, "named-ref");
        }
        lock.tfa = None;
        lock.gpu_firmware = None;
        assert!(!source_durability_rows(&lock)
            .iter()
            .any(|r| r.source == "tf-a" || r.source == "gpu-firmware"));
    }

    /// An app fetches three sources, and each is graded on its own: the app's tree,
    /// its packaging tree, and its patch series, which like the kernel's is a local
    /// checkout's HEAD. A build with no app contributes none of the three.
    #[test]
    fn an_apps_three_fetched_sources_each_get_a_durability_row() {
        let mut lock = sample_lock();
        lock.apps = vec![AppPin {
            name: "jellyfin".into(),
            source: "https://example.invalid/jellyfin.git".into(),
            reference: "v12.1".into(),
            commit: "1".repeat(40),
            revision: 1,
            inputs_sha256: "0".repeat(64),
            patches: Some(PatchesPin {
                series: vec!["jellyfin".into()],
                source: "https://example.invalid/patches.git".into(),
                reference: "2".repeat(40),
                commit: "2".repeat(40),
            }),
            dotnet: Some(crate::lock::DotnetPins {
                packaging: crate::lock::GitPin {
                    source: "https://example.invalid/jellyfin-packaging.git".into(),
                    reference: "v12.1-202609142034".into(),
                    commit: "3".repeat(40),
                },
                sdk: crate::model::DotnetSdk {
                    version: "10.0.401".into(),
                    sha512: [("amd64".to_string(), "a".repeat(128))]
                        .into_iter()
                        .collect(),
                },
                nuget: crate::lock::NugetPin {
                    manifest: "x.jellyfin.nuget.lock".into(),
                    manifest_sha256: "b".repeat(64),
                },
            }),
        }];
        let rows = source_durability_rows(&lock);
        let form = |source: &str| {
            rows.iter()
                .find(|r| r.source == source)
                .unwrap_or_else(|| panic!("no row for {source}"))
                .form
                .clone()
        };
        assert_eq!(form("app:jellyfin"), "named-ref");
        assert_eq!(form("app:jellyfin:packaging"), "named-ref");
        assert_eq!(form("app:jellyfin:patches"), "bare-commit");
        lock.apps.clear();
        assert!(!source_durability_rows(&lock)
            .iter()
            .any(|r| r.source.starts_with("app:")));
    }

    /// `[credentials]` is the whole answer to "who can reach this image" short of the
    /// secret itself: the account, what `sudo` costs, and every authorized key. Under
    /// `nopasswd` the generated password is root, and a key holder needs no password at
    /// all, so the account alone would understate the access an image grants.
    #[test]
    fn credentials_record_the_whole_access_picture() {
        const KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBl5Nn9dY/aLK4WVQ5c4tYlYCkkC1J3Ry+d0nc3TgtDe operator@workstation";
        let build = crate::resolve_recipe(
            &config_root(),
            "turing-rk1/forky",
            &crate::Overrides {
                sudo: Some(crate::model::SudoPolicy::Password),
                ssh_authorized_keys: Some(vec![KEY.to_string()]),
                ..Default::default()
            },
        )
        .unwrap();
        let facts = BuildFacts {
            restored_nodes: &[],
            outputs: &[],
            host_arch: "x86_64",
            cross: true,
            manifest_sha256: "abc",
            package_count: 1,
            plan: "sample.plan",
            image_bytes: 2 << 30,
            plan_sha256: "0d0e",
            archives: &sample_archives(),
            user: "debian",
            builder_version: "0.0.0-test",
            cage_version: "0.4.4",
            builder_commit: None,
            builder_dirty: false,
            config_commit: None,
            config_dirty: false,
            filesystem: sample_filesystem(),
            rootfs_verified_with: &sample_verified_with(),
            qemu: None,
            jobs: 8,
            sandbox: sample_sandbox(),
            build_sandbox: None,
            cross_sandbox: None,
            packaging_root: None,
        };
        let prov = assembled(build.clone(), &sample_lock(), &facts);
        assert_eq!(prov.credentials.sudo, "password");
        assert_eq!(prov.credentials.authorized_keys, vec![KEY]);

        let text = prov.to_toml_string().unwrap();
        assert!(text.contains("sudo = \"password\""), "{text}");
        assert!(
            text.contains(KEY),
            "the authorized key is recorded:\n{text}"
        );
        // Still valid TOML with a string array inside `[credentials]`.
        let parsed: toml::Value = toml::from_str(&text).unwrap();
        assert_eq!(
            parsed["credentials"]["authorized_keys"][0].as_str(),
            Some(KEY)
        );

        // The *on-disk* identity staged into the image must still contain none of this.
        // A key is not a secret, but `/etc/boot2deb/image.toml` is readable by anyone
        // holding the disk, and an image that inventories its own access rules hands a
        // reader the list of accounts to go after.
        let identity = identity_of(build, &sample_lock()).to_toml_string().unwrap();
        assert!(
            !identity.contains(KEY),
            "identity leaked a key:\n{identity}"
        );
        assert!(!identity.contains("authorized_keys"));
        assert!(!identity.contains("sudo"));
    }

    /// A supplied password is recorded by its source, its expiry and its hash's
    /// fingerprint. The hash stays in the operator's config: neither the manifest nor the
    /// on-device identity contains it, and the note says there is no credentials file.
    #[test]
    fn a_supplied_password_is_recorded_by_fingerprint_and_never_by_hash() {
        const HASH: &str =
            "$y$j9T$gvKlIol.znHQIkCtXFT1S0$.30Z0ypfuSvsVWCFep4UYIalkRvfBr.AlJ7HbK6P8a3";
        let build = crate::resolve_recipe(
            &config_root(),
            "turing-rk1/forky",
            &crate::Overrides {
                first_boot_password: Some(crate::model::PasswordSourceKind::Supplied),
                first_boot_password_hash: Some(HASH.to_string()),
                first_boot_password_expire: Some(false),
                ..Default::default()
            },
        )
        .unwrap();
        let fingerprint = crate::crypthash::CryptHash::parse(HASH)
            .unwrap()
            .fingerprint();
        let facts = BuildFacts {
            restored_nodes: &[],
            outputs: &[],
            host_arch: "x86_64",
            cross: true,
            manifest_sha256: "abc",
            package_count: 1,
            plan: "sample.plan",
            image_bytes: 2 << 30,
            plan_sha256: "0d0e",
            archives: &sample_archives(),
            user: "debian",
            builder_version: "0.0.0-test",
            cage_version: "0.4.4",
            builder_commit: None,
            builder_dirty: false,
            config_commit: None,
            config_dirty: false,
            filesystem: sample_filesystem(),
            rootfs_verified_with: &sample_verified_with(),
            qemu: None,
            jobs: 8,
            sandbox: sample_sandbox(),
            build_sandbox: None,
            cross_sandbox: None,
            packaging_root: None,
        };
        let prov = assembled(build.clone(), &sample_lock(), &facts);
        let creds = &prov.credentials;
        assert_eq!(
            creds.password_source,
            crate::model::PasswordSourceKind::Supplied
        );
        assert!(!creds.expires);
        assert_eq!(
            creds.hash_fingerprint.as_deref(),
            Some(fingerprint.as_str())
        );
        assert!(creds.note.contains("supplied"), "{}", creds.note);
        assert!(creds.note.contains("does not expire"), "{}", creds.note);
        assert_eq!(
            creds.password_record(),
            build.image.as_ref().unwrap().first_boot_password.record()
        );

        let text = prov.to_toml_string().unwrap();
        assert!(!text.contains(HASH), "{text}");
        assert!(
            !text.contains("gvKlIol.znHQIkCtXFT1S0"),
            "the salt leaked:\n{text}"
        );
        assert!(!text.contains("password ="), "{text}");
        assert!(text.contains("password_source = \"supplied\""), "{text}");
        assert!(text.contains(&fingerprint), "{text}");
        assert_eq!(
            &ProvenanceManifest::from_toml_str(&text, "m.toml")
                .unwrap()
                .credentials,
            creds
        );

        let identity = identity_of(build, &sample_lock()).to_toml_string().unwrap();
        assert!(!identity.contains(HASH), "{identity}");
        assert!(!identity.contains(&fingerprint), "{identity}");
    }

    #[test]
    fn extra_debs_are_joined_and_serialize_after_the_tables() {
        let build = sample_build();
        let mut lock = sample_lock();
        lock.extra_debs = vec![crate::model::ExtraDeb {
            url: Some("https://vendor.example/x_1_arm64.deb".into()),
            path: None,
            sha256: "aa".repeat(32), // a well-formed 64-char hex pin
            targets: vec![crate::model::ExtraDebTarget::Image],
        }];
        let facts = BuildFacts {
            restored_nodes: &[],
            outputs: &[],
            host_arch: "x86_64",
            cross: true,
            manifest_sha256: "abc",
            package_count: 1,
            plan: "sample.plan",
            image_bytes: 2 << 30,
            plan_sha256: "0d0e",
            archives: &sample_archives(),
            user: "debian",
            builder_version: "0.0.0-test",
            cage_version: "0.4.4",
            builder_commit: None,
            builder_dirty: false,
            config_commit: None,
            config_dirty: false,
            filesystem: sample_filesystem(),
            rootfs_verified_with: &sample_verified_with(),
            qemu: Some(QemuProvenance {
                resolved: None,
                interpreter: "/usr/bin/qemu-aarch64-static".into(),
                sha256: "d1e8a70b5ccab1dc2f56bbf7e99f064a7ef7d3e7f0b9b26a20a4b0c7e5c0a911".into(),
                version: Some("qemu-aarch64 version 9.2.0 (Debian 1:9.2.0+ds-1)".into()),
            }),
            jobs: 8,
            sandbox: sample_sandbox(),
            build_sandbox: None,
            cross_sandbox: None,
            packaging_root: None,
        };
        let prov = assembled(build, &lock, &facts);
        assert_eq!(prov.extra_debs.len(), 1);
        let text = prov.to_toml_string().unwrap();
        // Both arrays-of-tables serialize, and the whole document is still valid TOML
        // (the trailing `[[extra_debs]]` / `[[source_durability]]` sections do not
        // swallow the preceding `[credentials]` table).
        assert!(text.contains("[[extra_debs]]"));
        assert!(text.contains("[[source_durability]]"));
        let parsed: toml::Value = toml::from_str(&text).unwrap();
        assert_eq!(parsed["credentials"]["user"].as_str(), Some("debian"));
        assert_eq!(
            parsed["extra_debs"][0]["sha256"].as_str().unwrap().len(),
            64
        );
        // The durability list contains every fetched source axis.
        assert_eq!(parsed["source_durability"].as_array().unwrap().len(), 7);
        // A build outside a git checkout stamps its version but omits the commit
        // entirely (not an empty string a reader would have to special-case).
        assert_eq!(parsed["built_with"]["version"].as_str(), Some("0.0.0-test"));
        assert!(
            parsed["built_with"].get("commit").is_none(),
            "no commit for a non-git build"
        );
    }

    /// The sandbox profile is one fact split across the table/array-of-tables boundary,
    /// so both halves have to land, in the right order, with every mount kind's optional
    /// fields present or absent as the kind dictates.
    #[test]
    fn the_sandbox_profile_is_recorded_on_both_sides_of_the_table_boundary() {
        let facts = BuildFacts {
            restored_nodes: &[],
            outputs: &[],
            host_arch: "x86_64",
            cross: true,
            manifest_sha256: "abc",
            package_count: 1,
            plan: "sample.plan",
            image_bytes: 2 << 30,
            plan_sha256: "0d0e",
            archives: &sample_archives(),
            user: "debian",
            builder_version: "0.0.0-test",
            cage_version: "0.4.4",
            builder_commit: None,
            builder_dirty: false,
            config_commit: None,
            config_dirty: false,
            filesystem: sample_filesystem(),
            rootfs_verified_with: &sample_verified_with(),
            qemu: Some(QemuProvenance {
                resolved: None,
                interpreter: "/usr/bin/qemu-aarch64-static".into(),
                sha256: "d1e8a70b5ccab1dc2f56bbf7e99f064a7ef7d3e7f0b9b26a20a4b0c7e5c0a911".into(),
                version: Some("qemu-aarch64 version 9.2.0 (Debian 1:9.2.0+ds-1)".into()),
            }),
            jobs: 8,
            sandbox: sample_sandbox(),
            build_sandbox: None,
            cross_sandbox: None,
            packaging_root: None,
        };
        let text = assembled(sample_build(), &sample_lock(), &facts)
            .to_toml_string()
            .unwrap();

        // `[sandbox_env]` is a table, so it must precede the mount rows or they would
        // land inside it.
        let env_table = text.find("[sandbox_env]").expect("the env table");
        assert!(env_table < text.find("[[sandbox_mounts]]").expect("the mount rows"));

        let parsed: toml::Value = toml::from_str(&text).unwrap();
        // The network filter's refusals are rows of `[sandbox]` itself, and a refusal
        // whatever its arguments states no argument rather than an empty one.
        let refusals = parsed["sandbox"]["network_filter"].as_array().unwrap();
        assert_eq!(refusals.len(), 3);
        assert_eq!(refusals[0]["first_argument"].as_integer(), Some(40));
        assert!(refusals[0].get("second_argument").is_none());
        assert_eq!(
            refusals[1]["second_argument"].as_integer(),
            Some(0x4008_af60)
        );
        for argument in ["first_argument", "second_argument", "third_argument"] {
            assert!(refusals[2].get(argument).is_none(), "{argument}");
        }
        assert_eq!(refusals[2]["errno"].as_integer(), Some(38));
        // The environment is the whole of what a compile sees, declared by boot2deb
        // rather than composed over the sandbox library's base.
        let env = parsed["sandbox_env"].as_table().unwrap();
        assert_eq!(env.len(), 5);
        assert_eq!(env["LC_ALL"].as_str(), Some("C.UTF-8"));
        assert_eq!(env["PATH"].as_str(), Some("/usr/sbin:/usr/bin:/sbin:/bin"));

        // The mounts keep the order the sandbox establishes them in — a set would lose
        // the fact that `/dev` is a tmpfs the device nodes are then bound into.
        let mounts = parsed["sandbox_mounts"].as_array().unwrap();
        assert_eq!(mounts.len(), 4);
        assert_eq!(mounts[0]["kind"].as_str(), Some("procfs"));
        assert_eq!(mounts[1]["target"].as_str(), Some("/dev"));
        assert_eq!(mounts[1]["flags"].as_str(), Some("0x00000002"));
        assert_eq!(mounts[1]["options"].as_str(), Some("mode=0755"));
        // A bind records its host source and its read-only posture; a symlink records what
        // it points at and has no posture at all.
        assert_eq!(mounts[2]["source"].as_str(), Some("/dev/null"));
        assert_eq!(mounts[2]["read_only"].as_bool(), Some(false));
        assert_eq!(mounts[3]["source"].as_str(), Some("pts/ptmx"));
        assert!(
            mounts[3].get("read_only").is_none(),
            "a symlink is not remounted"
        );
        // A field the kind does not have is absent, not empty — so a reader never has to
        // tell "no flags" apart from "flags 0".
        assert!(
            mounts[0].get("flags").is_none(),
            "procfs passes no flag word"
        );
        assert!(
            mounts[0].get("options").is_none(),
            "procfs passes no data string"
        );
    }

    /// The compiling toolchain is recorded beside the compiled result, and only where
    /// there was one: a build that compiles no target `.deb`s stands up no sandbox, and
    /// an empty section would claim a base that never existed.
    #[test]
    fn the_build_sandbox_is_recorded_when_one_compiled_the_build() {
        let archives = sample_archives();
        let facts = |build_sandbox| BuildFacts {
            restored_nodes: &[],
            outputs: &[],
            cross_sandbox: None,
            packaging_root: None,
            host_arch: "x86_64",
            cross: true,
            manifest_sha256: "abc",
            package_count: 1,
            plan: "sample.plan",
            image_bytes: 2 << 30,
            plan_sha256: "0d0e",
            archives: &archives,
            user: "debian",
            builder_version: "0.0.0-test",
            cage_version: "0.4.4",
            builder_commit: None,
            builder_dirty: false,
            config_commit: None,
            config_dirty: false,
            filesystem: sample_filesystem(),
            rootfs_verified_with: &[],
            qemu: None,
            jobs: 8,
            sandbox: sample_sandbox(),
            build_sandbox,
        };
        let render = |bs| {
            assembled(sample_build(), &sample_lock(), &facts(bs))
                .to_toml_string()
                .unwrap()
        };

        let text = render(Some(ProvisionedRootProvenance {
            suite: "forky".into(),
            architecture: "arm64".into(),
            manifest: "media-accel-forky.sandbox.pkgs".into(),
            manifest_sha256: "f00d".into(),
            package_count: 312,
        }));
        let parsed: toml::Value = toml::from_str(&text).unwrap();
        let bs = parsed["build_sandbox"].as_table().unwrap();
        // The base is bootstrapped for the *target's* arch, not the host's: it compiles
        // the `.deb`s the image installs.
        assert_eq!(bs["architecture"].as_str(), Some("arm64"));
        assert_eq!(bs["package_count"].as_integer(), Some(312));
        assert_eq!(
            bs["manifest"].as_str(),
            Some("media-accel-forky.sandbox.pkgs")
        );

        // A table, so it must precede every array-of-tables — and it is distinct from
        // `[rootfs]`, which records what the image contains rather than what built it.
        let section = text.find("[build_sandbox]").expect("the section");
        assert!(section < text.find("[[").expect("an array-of-tables"));
        assert_ne!(
            bs["manifest"].as_str(),
            parsed["rootfs"]["manifest"].as_str()
        );

        // Absent, not empty, where no sandbox was stood up.
        let none = render(None);
        assert!(!none.contains("[build_sandbox]"), "{none}");
        assert!(toml::from_str::<toml::Value>(&none)
            .unwrap()
            .get("build_sandbox")
            .is_none());
    }

    /// The root that *archived* the build's `.deb`s is recorded the same way the one
    /// that compiled them is, and the two are told apart by what they say rather than by
    /// which section they sit in.
    ///
    /// They share a shape, so the risk is that a reader — or a later change — treats
    /// them as interchangeable. They are not: this one is host-arch and its suite need
    /// not be the image's, both of which show up here.
    #[test]
    fn the_packaging_root_is_recorded_apart_from_the_sandbox_that_compiled() {
        let archives = sample_archives();
        let facts = |build_sandbox, packaging_root| BuildFacts {
            restored_nodes: &[],
            outputs: &[],
            cross_sandbox: None,
            host_arch: "x86_64",
            cross: true,
            manifest_sha256: "abc",
            package_count: 1,
            plan: "sample.plan",
            image_bytes: 2 << 30,
            plan_sha256: "0d0e",
            archives: &archives,
            user: "debian",
            builder_version: "0.0.0-test",
            cage_version: "0.4.4",
            builder_commit: None,
            builder_dirty: false,
            config_commit: None,
            config_dirty: false,
            filesystem: sample_filesystem(),
            rootfs_verified_with: &[],
            qemu: None,
            jobs: 8,
            sandbox: sample_sandbox(),
            build_sandbox,
            packaging_root,
        };
        let render = |bs, pr| {
            assembled(sample_build(), &sample_lock(), &facts(bs, pr))
                .to_toml_string()
                .unwrap()
        };
        let root = |arch: &str, suite: &str, manifest: &str| ProvisionedRootProvenance {
            suite: suite.into(),
            architecture: arch.into(),
            manifest: manifest.into(),
            manifest_sha256: "f00d".into(),
            package_count: 77,
        };

        let text = render(
            Some(root("arm64", "forky", "x.sandbox.pkgs")),
            // A bootloader-only build's packaging suite is the device's default, which
            // need not be the image suite beside it — so the two sections can legitimately
            // disagree, and a reader has to be able to see that they do.
            Some(root("amd64", "trixie", "x.packaging.pkgs")),
        );
        let parsed: toml::Value = toml::from_str(&text).unwrap();
        let pr = parsed["packaging_root"].as_table().unwrap();
        // Host-arch, because archiving a staged tree is architecture-independent work
        // and runs natively. This is the field the two roots differ on by construction.
        assert_eq!(pr["architecture"].as_str(), Some("amd64"));
        assert_eq!(pr["suite"].as_str(), Some("trixie"));
        assert_eq!(pr["manifest"].as_str(), Some("x.packaging.pkgs"));
        assert_ne!(
            pr["manifest"].as_str(),
            parsed["build_sandbox"]["manifest"].as_str(),
            "the two roots must publish separate manifests"
        );
        // Both are tables, so both must still precede every array-of-tables.
        let arrays = text.find("[[").expect("an array-of-tables");
        assert!(text.find("[packaging_root]").expect("the section") < arrays);
        assert!(text.find("[build_sandbox]").expect("the section") < arrays);

        // Each is absent on its own terms: a build can archive without compiling (a
        // bootloader-only deliverable) and compile without archiving (every u-boot and
        // kmod artifact restored from the cache).
        let archived_only = render(None, Some(root("amd64", "forky", "x.packaging.pkgs")));
        assert!(!archived_only.contains("[build_sandbox]"));
        assert!(archived_only.contains("[packaging_root]"));
        let compiled_only = render(Some(root("arm64", "forky", "x.sandbox.pkgs")), None);
        assert!(compiled_only.contains("[build_sandbox]"));
        assert!(!compiled_only.contains("[packaging_root]"));
        let neither = render(None, None);
        assert!(!neither.contains("[build_sandbox]"));
        assert!(!neither.contains("[packaging_root]"));
        toml::from_str::<toml::Value>(&neither).expect("still valid TOML with both absent");
    }

    /// `[cross_sandbox]` records the root that compiled the kernel, and does so on its own
    /// terms — present or absent independently of the other two.
    ///
    /// The case worth asserting is the asymmetric one, because it is the common one: a
    /// board that compiles a kernel and no media-accel packages publishes a
    /// `[cross_sandbox]` and no `[build_sandbox]`, so a reader must not take either
    /// section's presence as standing in for the other's.
    #[test]
    fn the_cross_root_is_recorded_apart_from_the_target_arch_sandbox() {
        let archives = sample_archives();
        let facts = |cross_sandbox, build_sandbox| BuildFacts {
            restored_nodes: &[],
            outputs: &[],
            cross_sandbox,
            build_sandbox,
            packaging_root: None,
            host_arch: "x86_64",
            cross: true,
            manifest_sha256: "abc",
            package_count: 1,
            plan: "sample.plan",
            image_bytes: 2 << 30,
            plan_sha256: "0d0e",
            archives: &archives,
            user: "debian",
            builder_version: "0.0.0-test",
            cage_version: "0.4.4",
            builder_commit: None,
            builder_dirty: false,
            config_commit: None,
            config_dirty: false,
            filesystem: sample_filesystem(),
            rootfs_verified_with: &[],
            qemu: None,
            jobs: 8,
            sandbox: sample_sandbox(),
        };
        let render = |cs, bs| {
            assembled(sample_build(), &sample_lock(), &facts(cs, bs))
                .to_toml_string()
                .unwrap()
        };
        let root = |arch: &str, manifest: &str| ProvisionedRootProvenance {
            suite: "forky".into(),
            architecture: arch.into(),
            manifest: manifest.into(),
            manifest_sha256: "f00d".into(),
            package_count: 168,
        };

        // A kernel-compiling board with no accel stack: the cross root alone.
        let kernel_only = render(Some(root("amd64", "x.cross.pkgs")), None);
        assert!(!kernel_only.contains("[build_sandbox]"));
        let parsed: toml::Value = toml::from_str(&kernel_only).unwrap();
        let cs = parsed["cross_sandbox"].as_table().unwrap();
        // The host's arch, beside a `[rootfs]` recording the target's: the cross root
        // emits the target's objects but is not provisioned at its architecture, and
        // that distinction is the whole reason the compile is not emulated.
        assert_eq!(cs["architecture"].as_str(), Some("amd64"));
        assert_eq!(cs["manifest"].as_str(), Some("x.cross.pkgs"));
        assert!(kernel_only.find("[cross_sandbox]") < kernel_only.find("[["));

        // And both together, each keeping its own architecture and manifest — the two
        // compile roots of a build that has a kernel *and* an accel stack.
        let both = render(
            Some(root("amd64", "x.cross.pkgs")),
            Some(root("arm64", "x.sandbox.pkgs")),
        );
        let parsed: toml::Value = toml::from_str(&both).unwrap();
        assert_eq!(
            parsed["cross_sandbox"]["architecture"].as_str(),
            Some("amd64")
        );
        assert_eq!(
            parsed["build_sandbox"]["architecture"].as_str(),
            Some("arm64")
        );
        assert_ne!(
            parsed["cross_sandbox"]["manifest"].as_str(),
            parsed["build_sandbox"]["manifest"].as_str(),
            "the two compile roots must publish separate manifests"
        );

        // Absent for a board that installs Debian's kernel and boots its own firmware,
        // which compiles neither of the two.
        assert!(!render(None, None).contains("[cross_sandbox]"));
    }

    /// The provisioning library's version is a coordinate of its own, recorded even
    /// where the builder has no commit — which is exactly the case that cannot reach it
    /// through a lock file instead.
    #[test]
    fn the_provisioner_version_is_recorded_beside_a_builder_that_has_no_commit() {
        let stamp = BuiltWithProvenance {
            version: "0.4.2".to_string(),
            commit: None,
            dirty: false,
            config_commit: None,
            config_dirty: false,
            ferroday_cage: "0.4.4".to_string(),
        };
        let text = toml::to_string(&stamp).expect("the stamp serializes");
        assert!(text.contains("ferroday_cage = \"0.4.4\""), "{text}");
        // The builder's own version is not it, so a reader cannot take one for the
        // other — the point of recording both.
        assert!(text.contains("version = \"0.4.2\""), "{text}");
        assert_eq!(
            toml::from_str::<BuiltWithProvenance>(&text).expect("and reads back"),
            stamp
        );
    }
}
