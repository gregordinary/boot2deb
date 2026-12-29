//! The provisioned Debian userlands boot2deb's package work happens in. Every step
//! that compiles a `.deb` or archives one runs inside one of them, never on the host.
//!
//! There are three, in two kinds. Two are **build sandboxes** ([`RootlessSandbox`]) and
//! differ only in their [`SandboxRole`]. The third archives and compiles nothing:
//!
//! - The **target-arch build sandbox** ([`SandboxRole::Target`]) is where the userspace
//!   and ffmpeg stages ([`crate::build`]) compile their `.deb`s, bootstrapped for the
//!   build's suite and **target** arch.
//! - The **cross build sandbox** ([`SandboxRole::Cross`]) is where the kernel, u-boot
//!   and kmod stages compile. It is bootstrapped for the build's suite and the **host**
//!   arch, and contains a cross toolchain that emits the target's objects.
//! - The **packaging root** ([`PackagingSandbox`]) is where an already-staged tree
//!   becomes a `.deb`. It is bootstrapped for the build's
//!   [`packaging_suite`](boot2deb_core::model::ResolvedBuild::packaging_suite) and the
//!   **host** arch. It contains `dpkg` and `xz-utils` and nothing else, and is never
//!   layered, so it has no `build_root` operation at all.
//!
//! Both build sandboxes are layered. A stage declares its build-dependencies and gets a
//! [`BuildRoot`]: the shared base plus that stage's increment, on an unprivileged
//! overlay. It drops that root when it is done.
//!
//! # Why two compile roots rather than one
//!
//! A compile that must *link against the target's libraries* has to happen at the
//! target's architecture. One that merely *emits the target's objects* does not.
//!
//! The userspace and ffmpeg stages are the first case. The kernel, u-boot and kmod
//! stages are the second, so they compile natively in a host-arch root through a cross
//! toolchain. That is the standard distro cross-build shape, and it uses no emulation
//! for a multi-minute kernel build. Archiving resolves nothing at all, which is why the
//! packaging root is host-arch too.
//!
//! What all three buy is the same. The tool that shapes the output — compiler, linker,
//! `dpkg-deb` — is a sha256-pinned package resolved from the build's own mirror list.
//! It is not whatever the build host happened to have installed.
//!
//! # Why the target-arch sandbox exists
//!
//! The suite, not the arch, is what makes it necessary. Those stages emit `.deb`s for
//! the target suite, and `dpkg-shlibdeps` derives each one's runtime `Depends` from the
//! libraries present at build time. It maps every `NEEDED` soname to the package that
//! provides it *here*.
//!
//! Building on the host would link against the host's libraries, and stamp the host's
//! package names and versions into `Depends`. That produces a `.deb` that does not
//! install in the target rootfs, even on a matching-arch host.
//!
//! The sandbox is also the only place the stages can see the build's *own* userspace
//! `.deb`s. ffmpeg links against `librga2`/`librockchip-mpp1`, which this build
//! produces. `dpkg-shlibdeps` resolves `librga.so.2` to `Depends: librga2` only because
//! that deb, and its `shlibs`, is present in the root it compiles in.
//!
//! It gets there through the stage's own [`BuildRootSpec::pool`]. The build publishes
//! its userspace `.deb`s as a trusted `file://` repository, and the stage's build root
//! resolves them out of it like any other package.
//!
//! # Layering
//!
//! A compile stage never mutates the environment it builds in. The base is
//! bootstrapped once and then read-only. Each stage declares its build-dependencies and
//! gets a [`BuildRoot`]: the base plus that stage's increment, layered on with an
//! unprivileged overlay. It drops that root when it is done.
//!
//! A build root is therefore a function of what the stage declared, not of which builds
//! ran in the directory before it. An undeclared build-dependency fails immediately,
//! instead of compiling against a leftover.
//!
//! The packaging root needs none of that machinery, because it never acquires a package
//! after its base is published. What it contains is fixed at bootstrap, so there is
//! nothing for a declaration to get wrong.
//!
//! That is also where the host requirement for an unprivileged overlay comes from. It
//! explains why that is a requirement of *compiling* rather than of every build. A build
//! that compiles nothing stands up no build root and needs only user namespaces. That
//! covers a board that installs Debian's kernel, and a rebuild whose artifacts all
//! restore from the cache.
//!
//! # The bases are shared
//!
//! A base is stored once and used by every recipe on this machine, by any number of runs
//! at once. The archive moves, and a run that finds it has moved sets up another base
//! beside the one that stands. [`BaseRoot`] and the module it is in state how the bases
//! are named and which lock covers what. The layers over a base belong to one build and
//! are in its work directory ([`build_root_uppers`]).
//!
//! # Every root is unprivileged
//!
//! The rootfs is bootstrapped and entered entirely in-process by the pure-Rust
//! [`ferroday_cage`] library. Its Debian provisioner resolves, verifies, and lays out
//! the suite/arch userland with no `sudo` and no external bootstrap binary. Each
//! command then runs in a cage: fresh namespaces, the rootfs mounted as `/`, and the
//! caller mapped to root inside.
//!
//! When the root's arch differs from the host's, its binaries execute via the host's
//! `qemu-user` binfmt handler. It is registered with the `F` (fix-binary) flag, so the
//! interpreter is preloaded and nothing is copied into the rootfs. When the arches
//! match they simply run, and `qemu-user` is never consulted.
//!
//! Only the target-arch sandbox is ever in the first case. That is what makes
//! `qemu-user` a requirement of building *target-arch packages*, rather than of
//! cross-building at all. (The *OS* rootfs that becomes the image is a further tree,
//! bootstrapped by [`crate::rootfs`].)
//!
//! Mapping the caller to root inside is what retires `fakeroot`, from every root and so
//! from boot2deb entirely. It is uid 0 that a Debian packaging tool wants, and the cage
//! supplies the real thing. Each tool therefore takes the branch it takes when run by
//! root.
//!
//! A tree the build user staged on the host stats as `root:root` inside, and `dpkg-deb`
//! archives it with the ownership a `.deb` must record. `dpkg-buildpackage` selects no
//! gain-root command at all. No base set includes the package, because nothing on any
//! path would execute it.
//!
//! No root is a hard security boundary against malicious build code. Each runs as the
//! build user, with the build directories bind-mounted read-write. What stops a
//! malicious build script is that every compiled source is pinned to an exact commit by
//! the lock. It is not the namespace around the compiler.

mod base;

pub use base::{
    base_root_name, base_roots, packaging_root_name, unused_base_roots, BaseRoot, Claim, MovedBase,
    PackageCache, SandboxSpec,
};

use crate::build;
use crate::error::EngineError;
use crate::event::{Step, Stream};
use crate::lockfile::LockFile;
use boot2deb_core::provenance::{
    SandboxLandlockFs, SandboxLandlockNet, SandboxMount, SandboxPosture, SandboxProvenance,
    SandboxRlimit, SandboxRunAs, SandboxStreams, SandboxSyscallRefusal,
};
use ferroday_cage::provision::debian::{DebianEvent, Plan};
use ferroday_cage::provision::{self, BuildLayer, Stream as DebianStream};
use ferroday_cage::{
    Cage, Network, Observer, ResolvedHardening, ResolvedIdentity, ResolvedMount, ResolvedRoot,
    ResolvedStdio, ResolvedStreams, Stdio,
};
use std::borrow::Cow;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base::SandboxBase;

/// Base packages installed in a [`SandboxRole::Target`] sandbox at bootstrap — the
/// minimum to run `dpkg-buildpackage`. Stage-specific build-deps are layered over this
/// set, per stage, by [`BuildSandbox::build_root`].
///
/// No `fakeroot`, which is the one absence a reader of a Debian build environment would
/// question. `dpkg-buildpackage` uses it only when it is *not* already uid 0, and
/// in here it always is (see the [module docs](self)) — so it takes the no-gain-root
/// branch and the package would never be executed. Leaving it in the set would state a
/// dependency the build does not have, in the manifest that records what compiled the
/// image's `.deb`s.
const BASE_DEPS: &[&str] = &[
    "build-essential",
    "ca-certificates",
    "dpkg-dev",
    "debhelper",
    "pkg-config",
];

/// Base packages installed in a [`SandboxRole::Cross`] sandbox at bootstrap, *besides*
/// the toolchain the role adds — the tooling every stage that compiles for the target
/// needs, whichever of them is running.
///
/// `bc`, `bison` and `flex` are kbuild's and u-boot's shared generators; `libssl-dev` is
/// what both link their host-side signing and image tools against. Each is small next to
/// the toolchain, and each is wanted by more than one stage — a package only one stage
/// needs belongs in that stage's [`BuildRootSpec`], not here.
///
/// `build-essential` is stated alongside the cross toolchain rather than assumed from
/// it: kbuild and u-boot both compile *host* programs during a cross build (`objtool`,
/// `mkimage`, `dtc`, the `scripts/` tree), so the root needs a working native compiler
/// as well as a cross one, and which of the two a build uses is not something
/// the base should leave to a transitive dependency.
const CROSS_DEPS: &[&str] = &[
    "build-essential",
    "ca-certificates",
    "dpkg-dev",
    "pkg-config",
    "bc",
    "bison",
    "flex",
    "libssl-dev",
];

/// Base packages installed in the **packaging root** at bootstrap — the whole of it,
/// since nothing is ever layered over this base.
///
/// `dpkg` for `dpkg-deb`, and `xz-utils` for the compressor
/// [`DEB_COMPRESSOR`](crate::build::DEB_COMPRESSOR) selects. Deliberately neither compile
/// set: archiving a staged tree compiles nothing, so a toolchain, `debhelper` and
/// `pkg-config` in here would be a few hundred megabytes of tree that no packaging step
/// can reach for. No set includes `fakeroot`, for the reason the [module docs](self)
/// give.
const PACKAGING_DEPS: &[&str] = &["dpkg", "xz-utils"];

/// What a [`RootlessSandbox`] is *for*: which architecture it is provisioned at, which
/// packages its base contains, and which token is in its tree's name.
///
/// One type serves both because a compile root is a compile root — same bootstrap, same
/// layering, same cage. What differs is which side of the compile the root stands on.
/// That is exactly one value, rather than a second implementation of everything around
/// it. Contrast [`PackagingSandbox`], which is a distinct type because "never
/// layered" is a difference in *contract*, not in configuration.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SandboxRole {
    /// The **target-arch** root the userspace and ffmpeg stages compile in.
    ///
    /// Those stages link against the target's libraries, and let `dpkg-shlibdeps` derive
    /// each `.deb`'s runtime `Depends` from what is present at build time. That is only
    /// correct at the target's architecture. On a host that cannot execute the target's
    /// binaries every command in here runs under `qemu-user`.
    Target,
    /// The **host-arch** root the kernel, u-boot and kmod stages compile in, containing a
    /// cross toolchain that emits `target`'s objects.
    ///
    /// These stages emit target objects but link nothing against the target's
    /// libraries. The kernel and u-boot are freestanding, and an out-of-tree module
    /// links against the kernel tree beside it. So the compile can be native, which is
    /// what keeps a multi-minute kernel build off `qemu-user`.
    Cross {
        /// Debian architecture the toolchain in this root emits for — the *build's*
        /// target, not the root's own.
        ///
        /// It picks the toolchain package, and it affects the tree name through that, so
        /// two targets never share a cross root. Where it equals the root's own
        /// architecture there is no cross toolchain to add: the base's own
        /// `build-essential` — included for the *host* programs kbuild and u-boot build
        /// during any cross build — is then the whole compiler.
        target: &'static str,
    },
}

impl SandboxRole {
    /// Token for this role in its base root's key ([`base_root_name`]).
    fn token(self) -> &'static str {
        match self {
            SandboxRole::Target => "build",
            SandboxRole::Cross { .. } => "cross",
        }
    }

    /// The packages this role's base is bootstrapped with, at a root provisioned for
    /// `arch`.
    ///
    /// Only the cross role reads `arch`, and only to answer whether a cross toolchain is
    /// wanted at all: an arm64 host building an arm64 board compiles natively, and
    /// `crossbuild-essential-arm64` is not the package for that. Such a root takes
    /// [`CROSS_DEPS`] alone, whose `build-essential` is exactly the compiler it wants.
    fn base_packages(self, arch: &str) -> Vec<String> {
        fn owned(set: &[&str]) -> Vec<String> {
            set.iter().map(|p| (*p).to_string()).collect()
        }
        match self {
            SandboxRole::Target => owned(BASE_DEPS),
            SandboxRole::Cross { target } => {
                let mut packages = Vec::new();
                // The cross toolchain first: it is what the root is for, and the leaf
                // name's digest covers the list as written, so a stable position keeps a
                // tree from being re-provisioned over a reordering.
                if arch != target {
                    packages.push(format!("crossbuild-essential-{target}"));
                }
                packages.extend(owned(CROSS_DEPS));
                packages
            }
        }
    }

    /// Header line of this role's base manifest ([`BuildSandbox::base_manifest`]).
    ///
    /// Distinct per role, and distinct from the rootfs manifest's, so no two of the
    /// files a build can publish are mistaken for one another: they describe different
    /// trees answering different questions, and a build can publish all of them.
    fn manifest_header(self) -> &'static str {
        match self {
            SandboxRole::Target => {
                "Solved build-sandbox base manifest: the toolchain that compiled this \
                 build's target .debs, as name version arch sha256."
            }
            SandboxRole::Cross { .. } => {
                "Solved cross-sandbox base manifest: the toolchain that compiled this \
                 build's kernel, u-boot and modules, as name version arch sha256."
            }
        }
    }
}

/// Header line of the packaging root's package manifest
/// ([`PackagingSandbox::base_manifest`]).
///
/// Distinct from each build sandbox's ([`SandboxRole::manifest_header`]) and from the
/// rootfs manifest's, for the reason those are distinct from each other: they describe
/// different trees answering different questions, and a build can publish all of them.
const PACKAGING_MANIFEST_HEADER: &str =
    "Solved packaging-root manifest: the dpkg that archived this build's staged .debs, \
     as name version arch sha256.";

/// One command to run inside a [`BuildRoot`].
///
/// `work` is the working directory. It and every path in `binds` are host paths
/// made visible inside the sandbox **at the same absolute path**. A build that
/// drops artifacts beside its source tree therefore writes them back to the host dir.
/// `env` entries are exported for the command.
pub struct SandboxRun<'a> {
    /// Working directory (a host path, exposed inside at the same path). Must be
    /// `work` itself or lie under one of `binds`.
    pub work: &'a Path,
    /// Read-write host paths exposed inside at their host path — where the command
    /// writes artifacts back to the host (a build's output/work dir).
    pub binds: &'a [PathBuf],
    /// Environment variables exported for the command.
    pub env: &'a [(String, String)],
    /// The command and its arguments (`argv[0]` is the program). Must be non-empty.
    /// [`BuildRoot::run`] rejects an empty one with [`EngineError::EmptyArgv`] rather
    /// than indexing past the end.
    pub argv: &'a [String],
    /// Human-readable description of the invocation, for errors.
    pub context: &'a str,
    /// Where the lookup probe writes its verdict, or `None` to run the command
    /// unwatched.
    ///
    /// A **host** path under one of `binds`, since the cage exposes binds at their own
    /// absolute path and nothing else survives it. It is set here rather than by
    /// rewriting `argv` at the call site, so that `argv` stays the command the build
    /// asked for. The probe launches through `/bin/sh -c`, and an error naming its
    /// `argv[0]` would report `/bin/sh` for every failed compile on an instrumented
    /// stage. What it watches for, and why, is in the `build::probe` module.
    pub probe: Option<&'a Path>,
}

/// A build root and the host paths a command in it must see — the pair every compile
/// invocation passes.
///
/// One value, because neither half means anything alone. A root with no binds sees no
/// source tree, and a bind list with no root has nowhere to be exposed.
///
/// Passing them together is also what keeps a stage's several `make` runs agreeing on
/// what is visible. A per-call bind list would leave that to each call site to get right.
///
/// [`build::stage_root`] makes one.
pub struct CompileRoot {
    /// The layered root the command runs in: the shared base plus this stage's
    /// increment.
    pub root: BuildRoot,
    /// Host paths exposed inside at their own absolute path, so a build that writes
    /// beside its source tree writes back to the host.
    pub binds: Vec<PathBuf>,
}

/// What a stage needs in its build root: the packages to layer over the base, and
/// where they can be resolved from.
///
/// A stage declares its requirements rather than mutating a shared environment. That is
/// what makes the root a function of the declaration, instead of a function of which
/// builds ran in the directory before it.
pub struct BuildRootSpec<'a> {
    /// Debian packages to layer over the base — this stage's build-dependencies.
    ///
    /// Resolved as a delta against the base's own configured set, so only what the
    /// base lacks is downloaded and configured. A package the base already contains
    /// contributes nothing, and an empty delta stages no increment at all.
    pub packages: &'a [&'a str],
    /// A trusted `file://` repository the increment resolves against **in addition**
    /// to the suite mirrors. It contains the build's own `.deb`s, fed forward from an
    /// earlier stage
    /// ([`LocalDistsRepo::file_url`](crate::repo::LocalDistsRepo::file_url)).
    ///
    /// `None` resolves against the suite alone. This is how a stage build-depends on a
    /// package *this build produced*. The pool is a real repository, so the resolver
    /// pulls the package and its transitive dependencies through one resolution. The
    /// `.deb` is not pushed into the tree behind the resolver's back.
    pub pool: Option<&'a str>,
    /// The stage this root belongs to (`userspace`, `ffmpeg`) — determines the overlay
    /// upper's directory and appears in log lines. One root serves a whole stage: the
    /// packages a stage declares are its own, and distinct stages get distinct roots.
    pub stage: &'a str,
}

/// A disposable build root: the shared immutable base overlaid with one stage's
/// increment.
///
/// Returned by [`BuildSandbox::build_root`]. Commands run through
/// [`run`](Self::run) see the merged `base + increment` view. Dropping the value
/// discards the increment and leaves the base as it was.
///
/// `run` lives here rather than on the sandbox because a run has to name the root it
/// happens in. A build root is the only root a build command runs in, and the base
/// itself is never entered.
pub struct BuildRoot {
    /// The base tree — the overlay's read-only lower.
    base: PathBuf,
    /// The staged increment. Held for its [`Drop`], which removes the upper and the
    /// overlay's work directory beside it; the field is otherwise read only for
    /// [`path`](BuildLayer::path).
    layer: BuildLayer,
    /// The increment's resolved plan — every package the layer added, with the
    /// archive-recorded sha256 of each. Reported by the resolution that installed
    /// them, so it describes the set the build actually ran against.
    plan: Plan,
    /// The shared lock on the base, kept for as long as the overlay reads it. Declared
    /// after `layer`, so the increment is gone before the base can be removed.
    _in_use: Arc<LockFile>,
}

impl BuildRoot {
    /// Run one command in this build root per `spec`, streaming its output to `step`
    /// and mapping a non-zero exit to
    /// [`CommandFailed`](EngineError::CommandFailed).
    ///
    /// The command's `/` is the overlay: the base's files plus this stage's packages,
    /// with writes landing in the increment. `spec`'s binds still expose host paths at
    /// their host path, so artifacts land back on the host rather than in the upper.
    pub fn run(&self, spec: &SandboxRun, step: &Step) -> Result<(), EngineError> {
        run_in(self.profile(), spec, step)
    }

    /// Run one command in this build root as [`run`](Self::run) does, but sharing the
    /// host's network: the one exception to "every command runs offline".
    ///
    /// It exists for `update`, never for a build. `update` is the step that resolves
    /// pins, and only a restore that talks to the feed can resolve a `dotnet-deb` app's
    /// NuGet package set. That restore runs here, and its result becomes a pinned
    /// manifest. The build then restores offline, from a folder the engine fills from
    /// those pins. What goes into an image is still fetched by the engine and verified
    /// against a pin. The posture the provenance records for every build command is
    /// unchanged.
    ///
    /// The host's `resolv.conf` is bound into the root for name resolution. Everything
    /// else about the cage is the build profile's.
    pub fn run_networked(&self, spec: &SandboxRun, step: &Step) -> Result<(), EngineError> {
        run_in(self.profile().network(Network::Host), spec, step)
    }

    /// The rooted profile a command in this build root launches under: the shared
    /// [`baseline_overlay`] over this root's base and increment.
    ///
    /// Exposed so [`crate::shell`] composes the profile a compile ran under rather
    /// than restating it — the overlay's two halves are this type's private fields,
    /// and a second site naming them would be a second definition of what a build root
    /// *is*.
    pub(crate) fn profile(&self) -> ferroday_cage::CageBuilder {
        baseline_overlay(&self.base, self.layer.path())
    }

    /// The increment's resolved plan: what this root contains over the base,
    /// sha256-pinned per package.
    ///
    /// The layered counterpart of the base's own manifest
    /// ([`BuildSandbox::base_manifest`]). Together they state the whole of what compiled
    /// a stage's `.deb`s, which is what makes a build root recordable rather than merely
    /// reproducible-in-principle.
    pub fn plan(&self) -> &Plan {
        &self.plan
    }
}

/// An environment in which target-arch package builds run.
///
/// Implemented by [`RootlessSandbox`] — a userland bootstrapped for the build's
/// suite and arch, bootstrapped and entered entirely in-process by [`ferroday_cage`].
/// A stage drives it through these operations and is otherwise agnostic to
/// the backend, so another rootfs provider can satisfy the same contract.
///
/// The base is immutable by construction. Nothing on this trait writes into it once it
/// is published. The only way a stage acquires
/// a package is [`build_root`](Self::build_root), which layers it into an overlay the
/// stage then drops.
pub trait BuildSandbox {
    /// Short label for logs (e.g. `native`, `rootless arm64`).
    fn describe(&self) -> String;

    /// The manifest of the packages the base contains: one
    /// `name version arch sha256` line per package, sha256-pinned from the plan the
    /// bootstrap resolved ([`crate::manifest`]).
    ///
    /// The base is the toolchain that compiles the build's target `.deb`s, and no
    /// source pin covers it. This is therefore the record of what produced them, and it
    /// is what the image's provenance reports. `None` until **this run** has used the
    /// base, which a build with no package stage never does. A tree an earlier command
    /// provisioned is not a root this build compiled in, and does not report itself as
    /// one.
    fn base_manifest(&self) -> Option<PathBuf>;

    /// A disposable build root: the immutable base plus `spec`'s packages, resolved
    /// against the suite and `spec.pool`, layered on with an unprivileged overlay.
    ///
    /// The increment lives in the overlay's upper layer and is discarded when the
    /// returned [`BuildRoot`] drops. The base is therefore never mutated, and a stage's
    /// build-deps cannot leak into the next stage or into the next build. The base is
    /// provisioned first if this run has not used it yet.
    fn build_root(&self, spec: &BuildRootSpec, step: &Step) -> Result<BuildRoot, EngineError>;
}

/// Rootless build sandbox: a Debian userland for the build's suite, bootstrapped and
/// entered without root, and layered per stage.
///
/// Its [`SandboxRole`] decides what it is. One kind is a target-arch root the userspace
/// and ffmpeg stages compile in. The other is a host-arch root with a cross toolchain
/// for the kernel, u-boot and kmod stages. Everything else is the same either way,
/// which is why it is one type.
///
/// The rootfs is bootstrapped once by [`ferroday_cage`]'s Debian provisioner, and
/// reused as the read-only lower of every [`BuildRoot`]. Each command runs in a
/// [`ferroday_cage::Cage`] with that overlay mounted as `/`, so a stage's writes land
/// in its own increment.
///
/// Where the root's arch differs from the host's, its binaries execute via the
/// `F`-flagged `qemu-user` binfmt handler with no interpreter copy. Where they match
/// they run directly, which a cross root always does.
///
/// See the [module docs](self) for why the package stages always compile in here rather
/// than on the host. [`PackagingSandbox`] is the root that archives a staged tree.
pub struct RootlessSandbox {
    /// What this sandbox is for, and so which architecture it is provisioned at and
    /// which packages its base contains.
    role: SandboxRole,
    /// The provisioned userland every [`BuildRoot`] overlays.
    base: SandboxBase,
    /// Directory each stage's overlay upper is created under — one subdirectory per
    /// stage, holding that stage's upper and the overlay's work area beside it.
    ///
    /// Supplied rather than derived from the base's tree, because it is a *host
    /// requirement*. An unprivileged overlay records whiteouts in `user.*`
    /// extended attributes, which not every filesystem supports, and
    /// [`overlay_check`](crate::checks::overlay_check) probes this exact directory
    /// before a build starts. Passing it in is what keeps the directory `doctor`
    /// cleared and the directory a build uses the same one, since both come from
    /// [`build_root_uppers`].
    uppers_dir: PathBuf,
}

impl RootlessSandbox {
    /// A build sandbox in `role`, provisioned from `spec`.
    ///
    /// The spec's architecture is the one the root itself is provisioned at, and it must
    /// be the one `role` implies. That is the target's for [`SandboxRole::Target`], and
    /// the host's for [`SandboxRole::Cross`].
    ///
    /// The archive is the build's own ([`Archive::resolve`](crate::Archive::resolve))
    /// rather than a fixed default, because the toolchain that compiles this build's
    /// `.deb`s lives in this rootfs. Consider a `--snapshot pin` that fixed the image's
    /// userland to a point in time while this sandbox kept bootstrapping from the live
    /// mirror. It would pin the *output* packages and leave the *compiler* that produced
    /// them free to move, which is not what "pinned" reads as.
    ///
    /// `uppers_dir` is where each stage's overlay upper is created, and must be
    /// [`build_root_uppers`] of the build's work dir. That is the directory
    /// [`overlay_check`](crate::checks::overlay_check) probes.
    pub fn new(role: SandboxRole, spec: SandboxSpec, uppers_dir: PathBuf) -> Self {
        RootlessSandbox {
            role,
            base: SandboxBase::for_role(role, spec),
            uppers_dir,
        }
    }

    /// Set what this sandbox does when the archive has moved past the base another run is
    /// using. [`MovedBase::SetUp`] unless set.
    pub fn when_moved(mut self, when_moved: MovedBase) -> Self {
        self.base.when_moved = when_moved;
        self
    }
}

impl BuildSandbox for RootlessSandbox {
    fn describe(&self) -> String {
        match self.role {
            SandboxRole::Target => format!("rootless {}", self.base.arch()),
            // Both arches, because which is which is the whole point of a cross root and
            // a log line naming one would read as the other.
            SandboxRole::Cross { target } => format!("cross {} -> {target}", self.base.arch()),
        }
    }

    fn base_manifest(&self) -> Option<PathBuf> {
        self.base.manifest()
    }

    fn build_root(&self, spec: &BuildRootSpec, step: &Step) -> Result<BuildRoot, EngineError> {
        // The stage has a directory, and the upper sits inside it. The overlay's work
        // area is a sibling of the upper (`.<name>.work`), so one directory contains both
        // and a single removal reclaims the pair — the library's own naming is then not
        // something this side has to reproduce.
        let stage_dir = self.uppers_dir.join(spec.stage);
        let upper = stage_dir.join("upper");
        // `stage_layer` creates the upper but does not clear it, so a leftover from a
        // hard-killed run would present that run's increment as this one's. A leftover
        // that cannot be removed therefore ends the stage.
        discard_upper(&stage_dir)?;
        private_dir(&self.uppers_dir)?;
        std::fs::create_dir_all(&stage_dir)
            .map_err(|source| EngineError::io(&stage_dir, source))?;
        let base = self.base.ensure(step)?;
        step.log(format!(
            "staging the {} build root: {} package(s) over the {} base",
            spec.stage,
            spec.packages.len(),
            self.base.arch()
        ));

        let cache = self.base.open_packages()?;
        let mut builder = self
            .base
            .debian_builder(&cache)?
            .include(spec.packages.iter().copied());
        // The build's own `.deb`s, when an earlier stage fed them forward. A real
        // repository rather than a push into the tree, so the resolver pulls each
        // package *and its transitive dependencies* in one resolution.
        if let Some(pool) = spec.pool {
            builder = builder.repository(crate::repo::trusted_pool(
                self.base.suite(),
                pool,
                spec.stage,
            )?);
        }
        let mut debian = builder.build().map_err(EngineError::bootstrap(format!(
            "configure the {} build root",
            spec.stage
        )))?;

        // The increment's own resolution reports the plan it is about to install, the
        // same way the base bootstrap does — so the record describes the set the build
        // ran against rather than a second resolution's answer.
        let mut resolved: Option<Plan> = None;
        let mut sink = |event: DebianEvent<'_>| {
            if let DebianEvent::Resolved { plan, .. } = &event {
                resolved = Some((*plan).clone());
            }
            forward_bootstrap_event(step, event);
        };
        // The base is the overlay's lower and the resolver's already-installed set, read
        // from its own dpkg status — so the increment closes over only what the base
        // lacks, and the ids the resolver assumes match the files on disk.
        let layer = debian
            .observe(&mut sink)
            .stage_layer(base.path(), &upper)
            .map_err(EngineError::bootstrap(format!(
                "stage the {} build root at {}",
                spec.stage,
                upper.display()
            )))?;
        // The staged tree is checked against its own declared dependencies before any
        // compile runs in it. `stage_layer` installs what the resolver chose, and the
        // resolver reads the base's already-installed set — so a base older than the
        // archive the layer resolved from can leave a dependency unmet with nothing
        // said. See [`check_layer_coherent`].
        check_layer_coherent(spec.stage, &upper)?;
        // Every path into `stage_layer` resolves before it stages, so a staged layer
        // always reported its plan — including the empty-delta case, whose plan is
        // legitimately empty because the base already contained everything asked for.
        let plan = resolved.ok_or_else(|| EngineError::Bootstrap {
            context: format!("stage the {} build root", spec.stage),
            message: "the layer resolution reported no plan".into(),
        })?;
        step.log(format!(
            "{} build root ready: {} package(s) layered over the base",
            spec.stage,
            plan.packages.len()
        ));
        Ok(BuildRoot {
            base: base.path(),
            layer,
            plan,
            _in_use: base.lock(),
        })
    }
}

/// The packaging root: a host-arch Debian userland containing `dpkg` and `xz-utils`, in
/// which a staged tree becomes a `.deb`.
///
/// The u-boot and kmod stages assemble their package trees on the host. The layout,
/// the control text and the mode normalization are all host-side and pure. They
/// then run one `dpkg-deb --build` in here. That is the whole of what this root does,
/// which is why it has neither [`BuildSandbox::build_root`] nor an implementation of
/// that trait:
///
/// - **It is never layered.** Its contents are fixed at bootstrap
///   (`dpkg` and `xz-utils`), so there is no per-stage increment to declare and no
///   undeclared-dependency hazard for an overlay to catch. Commands therefore run
///   directly in the base, under the same cage profile a [`BuildRoot`] run uses. An
///   unprivileged overlay, which the compile sandbox requires, is not a host
///   requirement for a build that only packages.
/// - **It is host-arch.** `dpkg-deb` does not care what architecture the payload
///   targets, so packaging runs natively with no `qemu-user` in the path. Contrast the
///   build sandbox, which is target-arch because `dpkg-shlibdeps` must see the target's
///   libraries. Archiving a pre-staged tree resolves nothing.
///
/// What it provides is that `dpkg-deb`'s version and its `liblzma` become sha256-pinned
/// packages resolved from the build's own mirror list, like every other input. Both do
/// shape the archive bytes, and neither is then a property of whichever distribution
/// ran the build.
///
/// The base is entered read-write, as every cage root is. Nothing written during a
/// packaging run goes into it. The archive goes to a bind-mounted host path, and
/// `dpkg-deb`'s scratch to the cage's own `/tmp` tmpfs. The tree therefore stays what
/// its manifest says it is.
pub struct PackagingSandbox {
    /// The provisioned host-arch userland packaging commands run in.
    base: SandboxBase,
}

impl PackagingSandbox {
    /// A packaging root provisioned from `spec`, whose architecture is the **host's**, so
    /// the root runs natively.
    ///
    /// The archive serves the build's
    /// [`packaging_suite`](boot2deb_core::model::ResolvedBuild::packaging_suite), which
    /// is its image suite where it has one and the device's default otherwise. A
    /// bootloader-only build and that board's image builds therefore share one
    /// provisioned tree.
    ///
    /// It is the build's own archive, for the reason [`RootlessSandbox::new`] takes
    /// one. Under `--snapshot pin` the tool that archives the `.deb`s has to come from
    /// the same point-in-time archive their contents do.
    pub fn new(spec: SandboxSpec) -> Self {
        PackagingSandbox {
            base: SandboxBase::for_packaging(spec),
        }
    }

    /// Set what this root does when the archive has moved past the one another run is
    /// using. [`MovedBase::SetUp`] unless set.
    pub fn when_moved(mut self, when_moved: MovedBase) -> Self {
        self.base.when_moved = when_moved;
        self
    }

    /// Short label for logs, e.g. `packaging amd64 forky`.
    pub fn describe(&self) -> String {
        format!("packaging {} {}", self.base.arch(), self.base.suite())
    }

    /// The manifest of the packages this root contains: one `name version arch sha256`
    /// line per package, sha256-pinned from the plan the bootstrap resolved.
    ///
    /// The record of what archived the build's `.deb`s, and the counterpart of
    /// [`BuildSandbox::base_manifest`] for the compile side. `None` until this run has
    /// used the root, which a build that packages nothing never does.
    pub fn base_manifest(&self) -> Option<PathBuf> {
        self.base.manifest()
    }

    /// Run one command in this root per `spec`, streaming its output to `step` and
    /// mapping a non-zero exit to [`CommandFailed`](EngineError::CommandFailed).
    ///
    /// The command's `/` is the root itself, since there is no increment and so no
    /// overlay. It runs under the same cage profile and the same isolated network
    /// namespace every build command runs under. `spec`'s binds expose host paths at
    /// their host path, which is how the staged tree is read and the finished `.deb`
    /// written back.
    ///
    /// The root is provisioned first if this run has not used it yet, so a build that
    /// packages nothing never provisions one.
    pub fn run(&self, spec: &SandboxRun, step: &Step) -> Result<(), EngineError> {
        run_in(baseline(&self.base.ensure(step)?.path()), spec, step)
    }

    /// This root for an interactive session, which can write anywhere in it. The writes
    /// land in `scratch` and go when the value is dropped, because every build shares the
    /// root itself.
    ///
    /// `scratch` belongs to the caller, one session at a time. A session needs the
    /// unprivileged overlay that a packaging run does without.
    pub(crate) fn session(
        &self,
        scratch: &Path,
        step: &Step,
    ) -> Result<PackagingSession, EngineError> {
        // A killed session leaves its files, which are no part of the next one's root.
        discard_upper(scratch)?;
        private_dir(scratch)?;
        let base = self.base.ensure(step)?;
        Ok(PackagingSession {
            base: base.path(),
            scratch: scratch.to_path_buf(),
            _in_use: base.lock(),
        })
    }
}

/// A packaging root one interactive session has to itself, from
/// [`PackagingSandbox::session`].
///
/// Dropping it removes what the session wrote.
pub(crate) struct PackagingSession {
    /// The shared packaging root, the overlay's read-only lower.
    base: PathBuf,
    /// The directory with the overlay's upper and its work area.
    scratch: PathBuf,
    /// The shared lock on the base, kept for as long as the overlay reads it.
    _in_use: Arc<LockFile>,
}

impl PackagingSession {
    /// The rooted profile the session launches under: the shared [`baseline_overlay`]
    /// over the packaging root and the session's own upper.
    pub(crate) fn profile(&self) -> ferroday_cage::CageBuilder {
        baseline_overlay(&self.base, &self.scratch.join("upper"))
    }
}

impl Drop for PackagingSession {
    fn drop(&mut self) {
        // The next session discards what this one could not.
        let _ = discard_upper(&self.scratch);
    }
}

/// Freeze one run into a [`Cage`] over a rooted [`baseline`]/[`baseline_overlay`]
/// profile: the command, its working directory, its extra environment, and its binds.
///
/// The argv check comes first. `cage` indexes `argv[0]` and slices `argv[1..]`, so
/// [`SandboxRun`]'s stated invariant is enforced at the boundary rather than reached as
/// a panic three frames in — and the struct is public, so a spec can arrive from outside
/// this crate.
///
/// Every run keeps the profile's [`Network::Isolated`] namespace (loopback only): a
/// build root resolves its packages before it is entered and compiles offline, so
/// nothing that runs in one has a reason to reach the network. Per-run `spec.env`
/// entries are applied after the profile's and override [`SANDBOX_ENV`] on collision,
/// and each bind is exposed at its host path, so artifacts written beside a source tree
/// land back on the host.
///
/// Takes the rooted profile rather than a root path, leaving "which root is this" with
/// the caller that knows the answer — and letting [`crate::shell`] hand in the same
/// profile with its standard input reset, which is the one thing an interactive session
/// changes.
pub(crate) fn build_cage(
    profile: ferroday_cage::CageBuilder,
    spec: &SandboxRun,
) -> Result<Cage, EngineError> {
    if spec.argv.is_empty() {
        return Err(EngineError::EmptyArgv {
            context: spec.context.to_string(),
        });
    }
    // The instrumented form, if this run asked for one. It is applied here and not at
    // the call site so `spec.argv` — what the failure message and the event stream name
    // — stays the command the build asked for rather than the wrapper containing it.
    let launched = match spec.probe {
        Some(report) => Cow::Owned(crate::build::probe::wrap(spec.argv, report)),
        None => Cow::Borrowed(spec.argv),
    };
    let mut builder = profile
        .command(&launched[0])
        .args(&launched[1..])
        .current_dir(spec.work);
    for (key, value) in spec.env {
        builder = builder.env(key, value);
    }
    for bind in spec.binds {
        builder = builder.bind(bind, bind);
    }
    builder.build().map_err(|source| EngineError::Sandbox {
        context: spec.context.to_string(),
        source,
    })
}

/// Run one command per `spec` in the root that `profile` describes, streaming its
/// output to `step`.
///
/// Pairing [`build_cage`] with [`run_cage`] is what "run a command in a root" means
/// here, and every root that runs one does it through this: a [`BuildRoot`]'s
/// overlay, a [`PackagingSandbox`], and the fixture root [`crate::tryboot`] harvests
/// in. A caller supplies only the profile, which is the one thing that differs
/// between them.
pub(crate) fn run_in(
    profile: ferroday_cage::CageBuilder,
    spec: &SandboxRun,
    step: &Step,
) -> Result<(), EngineError> {
    run_cage(build_cage(profile, spec)?, spec, step)
}

/// Run a built [`Cage`], relaying its output to `step` and mapping a non-zero exit to
/// [`CommandFailed`](EngineError::CommandFailed) containing the stderr tail.
fn run_cage(cage: Cage, spec: &SandboxRun, step: &Step) -> Result<(), EngineError> {
    let mut observer = StepObserver::new(step);
    let status = cage
        .run_with(&mut observer)
        .map_err(|source| EngineError::Sandbox {
            context: spec.context.to_string(),
            source,
        })?;
    observer.flush();
    if status.success() {
        Ok(())
    } else {
        Err(EngineError::CommandFailed {
            command: spec.argv[0].clone(),
            context: spec.context.to_string(),
            status: status.code(),
            stderr: observer.stderr_tail(),
        })
    }
}

/// Whether a reclaim also takes the `<path>.lock` a provisioned rootfs has beside
/// it.
///
/// Only the caller knows which of the two kinds of directory it gave. The provisioner
/// writes that lock beside a rootfs it publishes. A published tree and a directory
/// *holding* published trees are both just directories, so the path cannot be asked.
///
/// A missing lock is no answer either. A container that has none today looks exactly
/// like a published tree whose lock was already cleared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicationLock {
    /// The target is a rootfs the provisioner published, so the lock beside it is its
    /// own and the two round-trip. Create and destroy leave nothing behind.
    Take,
    /// The target merely *contains* published rootfs trees — a work dir, a cache, a
    /// stage directory holding an overlay upper. There the `.lock` sibling is a path
    /// this removal never created and was never asked to take.
    Keep,
}

/// Remove a tree the sandbox wrote, whatever it contains — the single route by which a
/// build's scratch is always removable.
///
/// A plain `remove_dir_all` runs as the caller and fails on two things the sandbox
/// routinely leaves behind. One is an unprivileged overlay's work area, which the
/// kernel leaves as a mode-`0` directory nothing can descend into. The other is any
/// subtree a subordinate id-map owns, whose files belong to subuids outside the
/// caller's own.
///
/// The provisioner's own removal re-enters the map and handles both. It is idempotent
/// on a missing path and correct on a non-directory, so callers need not distinguish
/// the cases.
///
/// `lock` says whether the publication lock goes with the tree. See
/// [`PublicationLock`] for why that is the caller's to answer and not this function's.
///
pub fn reclaim_tree(path: &Path, lock: PublicationLock) -> Result<(), EngineError> {
    provision::Remove::new(path)
        .remove_lock(lock == PublicationLock::Take)
        .run()
        .map_err(EngineError::bootstrap(format!("remove {}", path.display())))
}

/// Create `dir`, or change it, so that only its owner can enter it.
///
/// A provisioned root contains setuid programs, and they are owned by the user who built
/// it. Any other user of the host who could reach one would run it as that user. The
/// protection is on the directory the roots are in, because the modes inside a root are
/// part of what it is.
///
/// Every process that enters a root is the calling user as the host sees it. The user
/// namespaces of both identity maps give that user the root's uid 0, and that is the
/// uid which resolves the root's path. Parent directories are created with the process's
/// ordinary mode.
pub(crate) fn private_dir(dir: &Path) -> Result<(), EngineError> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let io = |source| EngineError::io(dir, source);
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent).map_err(|source| EngineError::io(parent, source))?;
    }
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(io(e)),
        _ => {}
    }
    if std::fs::metadata(dir).map_err(io)?.permissions().mode() & 0o777 != 0o700 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(io)?;
    }
    Ok(())
}

/// Reclaim a stage's build-root directory — its overlay upper and the work area beside
/// it — before a fresh layer is staged into it.
///
/// A stage directory contains an overlay upper and the work area beside it; nothing
/// published it, so [`PublicationLock::Keep`] — `<stage_dir>.lock` would be a sibling
/// in the uppers directory that no build ever wrote.
///
/// # Errors
///
/// The directory could not be removed. The stage must not go on: the layer staged next
/// would contain the packages and files of the run that left it.
fn discard_upper(stage_dir: &Path) -> Result<(), EngineError> {
    reclaim_tree(stage_dir, PublicationLock::Keep)
}

/// Fail if the staged root does not satisfy its own declared dependencies.
///
/// `dpkg` rewrites the whole status database when it installs into the overlay, so the
/// upper contains the *merged* view — the base's packages and the layer's together —
/// and one read of it describes the tree a compile will actually see.
///
/// The unmet set is reported in full rather than truncated to the first: a skew
/// between archive states usually breaks several packages at once, and the shape of
/// the whole list is what identifies it as a skew rather than one bad package.
///
/// A missing status file is not an error. A layer that installed nothing never
/// triggers a copy-up of the database, and a tree that never staged has nothing to be
/// incoherent about; both are the empty-delta case the caller already allows.
///
/// Split out of [`BuildSandbox::build_root`] so the condition is exercised against a
/// hand-written status database, with no bootstrap and no archive to skew.
fn check_layer_coherent(stage: &str, upper: &Path) -> Result<(), EngineError> {
    let status = upper.join("var/lib/dpkg/status");
    let Ok(text) = std::fs::read_to_string(&status) else {
        return Ok(());
    };
    let packages = boot2deb_core::debdep::parse_status(&text);
    let unmet = boot2deb_core::debdep::unsatisfied(&packages);
    if unmet.is_empty() {
        return Ok(());
    }
    let unmet = unmet
        .iter()
        .map(|u| {
            let have = match &u.installed {
                Some(v) => format!("installed {v}"),
                None => "not installed".to_string(),
            };
            format!(
                "  {} {} requires `{}` — {have}",
                u.package, u.package_version, u.required
            )
        })
        .collect();
    Err(EngineError::LayerIncoherent {
        stage: stage.to_string(),
        unmet,
    })
}

/// The sandbox profile **every** boot2deb cage runs under, over `rootfs`: the package
/// stages here and the OS rootfs customize in [`crate::rootfs`] both start from this and
/// add only their own command, network, and binds.
///
/// The rootfs is mounted as `/` and the cage's managed mounts give the build a working
/// `/proc`, a minimal `/dev`, and a `/tmp`. `base_env(false)` makes the command's
/// environment exactly [`SANDBOX_ENV`], with nothing composed underneath, so what a
/// compile sees is a function of this file alone: a variable the library adds to its own
/// base in a later release cannot reach a build.
///
/// The identity map is left at the library default, which maps the caller to root inside
/// — `dpkg`/`dpkg-buildpackage` require it. The rootfs customize swaps in the subordinate
/// map, which is the one thing about it that is not this profile: it needs a range of ids
/// to give the provisioned tree its real ownership.
///
/// One definition, because [`resolved_inputs`] records what it resolves to as the
/// image's provenance: a second site configuring the same profile by hand could drift
/// from the record without either changing. [`baseline_overlay`] is the same profile
/// over an overlay root, and shares [`profile`] with this one for that reason.
pub(crate) fn baseline(rootfs: &Path) -> ferroday_cage::CageBuilder {
    profile().rootfs(rootfs)
}

/// The same profile as [`baseline`], rooted on an **overlay** of `lower` (a sandbox
/// base, read-only) and `upper` (a staged increment, writable) — the root a
/// [`BuildRoot`] runs its commands in.
///
/// Identical to [`baseline`] in every respect but how the root is composed, which is
/// what keeps a layered build's environment and managed mounts the same as a plain
/// one's. Expressed as a sibling rather than by calling `overlay_rootfs` on
/// [`baseline`]'s result: that would work — the two roots are mutually exclusive
/// builder fields and the last call wins — but it would mean naming a rootfs that is
/// then discarded, and "which root is this" is exactly the thing the layered shape
/// exists to make explicit.
pub(crate) fn baseline_overlay(lower: &Path, upper: &Path) -> ferroday_cage::CageBuilder {
    profile().overlay_rootfs(lower, upper)
}

/// The rootless profile with no root chosen yet: the declared environment, the network
/// and terminal postures, the lifetime, and the `PATH` lookup posture that [`baseline`]
/// and [`baseline_overlay`] share.
///
/// Split out so the two rooting modes cannot drift in anything but the root.
fn profile() -> ferroday_cage::CageBuilder {
    let mut builder = Cage::builder()
        // Declared, not inherited: see [`baseline`].
        .base_env(false)
        // Declared, not defaulted, and here rather than at each call site: an egress
        // surface is not something a build step should acquire because a library default
        // moved, and stating it in the profile is what puts it in the provenance record
        // — a value only the run sites set is a value [`resolved_inputs`] would report
        // the library's default for.
        .network(Network::Isolated)
        // Declared for the reason the environment is: left unset, the sandbox's UTS
        // namespace starts with the build host's own name, which is then what `uname -n`
        // and `hostname` answer to anything a build runs, and what the record would
        // contain.
        .hostname(SANDBOX_HOSTNAME)
        // A build is non-interactive by construction, which is already what the host
        // commands in `crate::build` state; this is the same statement for the
        // sandboxed ones. `/dev/null` gives standard input immediate end-of-file, and
        // — the reason it is here rather than a tidiness — puts the command in a
        // *session of its own*. Inherited, it stays in the caller's, where a maintainer
        // script or a build rule can open `/dev/tty` to read what is typed at the
        // operator's terminal and push characters into its input queue with `TIOCSTI`
        // for the operator's shell to run afterwards. Out of that session `/dev/tty`
        // fails with ENXIO. It also makes `isatty` deterministically false, which is one
        // fewer host property a compile's output can depend on. The output pair is
        // untouched: `run_with` supplies pipes, so it was never the operator's terminal.
        .stdin(Stdio::Null)
        // The cost of the session above, paid back: outside the caller's session a `^C`
        // no longer gets to the command, so the sandbox's lifetime is tied to boot2deb's
        // through a held descriptor instead. `^C` kills boot2deb, which is still in the
        // foreground process group, and the supervisor tears the sandbox down. Without
        // it an abandoned sandbox runs its compile to completion with nobody waiting.
        .stop_with_caller(true)
        // The stages pass bare tool names (`dpkg-buildpackage`, `make`, `apt-get`);
        // the cage resolves them against SANDBOX_ENV's `PATH` inside the root, like
        // a shell.
        .path_lookup(true);
    for (key, value) in SANDBOX_ENV {
        builder = builder.env(key, value);
    }
    builder
}

/// Where a build root's overlay upper layer is created, for a build whose scratch tree
/// is `work_dir`.
///
/// In the build's own directory, since the increment belongs to one build, and
/// deliberately **not** under `TMPDIR`. An unprivileged overlay records its whiteouts and
/// opaque markers in `user.*` extended attributes, which a tmpfs older than Linux 6.6
/// cannot hold. An upper placed in a tmpfs `TMPDIR` therefore fails on a host whose work
/// dir would have supported it.
///
/// Which filesystem this directory is on is a host requirement, and
/// [`overlay_check`](crate::checks::overlay_check) probes this directory rather than
/// `/tmp` for exactly that reason.
pub fn build_root_uppers(work_dir: &Path) -> PathBuf {
    work_dir.join("sandbox").join("layers")
}

/// The sandbox profile as provenance data. It covers the posture the sandbox launches
/// under and the declared environment. It also covers the mounts the sandbox library
/// establishes *inside* the root every build command runs in.
///
/// It is resolved from the profile the stages themselves run in, rather than restated,
/// so the record reports what a command actually sees. That includes the six `/dev`
/// device nodes and five `/dev` symlinks, and the resource limits and hardening
/// controls in force. No accessor other than
/// [`Cage::resolved_inputs`](ferroday_cage::Cage::resolved_inputs) reports any of them.
///
/// The profile is a function of the builder configuration alone, since no mount in it
/// refers to the root. It therefore resolves against an empty stand-in root. That is what
/// makes the record the same for every build. A base image bootstraps no build-sandbox
/// rootfs at all, and its provenance still has to state the profile its rootfs
/// customize ran under.
///
/// **No path a build chose is in the record, and deliberately so.** A package stage
/// compiles in an overlay of the sandbox base plus its own increment (a [`BuildRoot`]),
/// while the rootfs customize uses a plain tree. Both are per-build paths, so recording
/// either would make the record a property of the machine.
///
/// The root therefore contributes its *kind* and nothing else, and the mounts omit it
/// entirely. What matters is that the two rooting modes agree on everything this
/// function does record, which
/// `an_overlay_root_runs_under_the_same_profile_as_a_plain_one` checks.
///
/// A run's own additions are outside the record for the same reason. Its working and
/// artifact binds are per-build paths. The subordinate identity map the rootfs
/// customize adds is the one posture it does not take from this profile.
pub fn resolved_inputs() -> Result<SandboxProvenance, EngineError> {
    let scratch = tempfile::Builder::new()
        .prefix("boot2deb-sandbox-profile-")
        .tempdir()
        .map_err(|source| EngineError::io(&std::env::temp_dir(), source))?;
    let cage = baseline(scratch.path())
        // A command is required to freeze a launch plan and contributes nothing to the
        // environment or the mounts, so any resolvable name serves.
        .command("true")
        .build()
        .map_err(|source| EngineError::Sandbox {
            context: "resolve the sandbox profile".into(),
            source,
        })?;
    Ok(project(cage.resolved_inputs()))
}

/// Project the sandbox library's resolved inputs onto the manifest's shape.
fn project(inputs: ferroday_cage::ResolvedInputs) -> SandboxProvenance {
    SandboxProvenance {
        posture: project_posture(&inputs),
        // Every variable is declared by SANDBOX_ENV from `&str` constants, so the lossy
        // conversion is exact for the environment this profile contains.
        env: inputs
            .env
            .iter()
            .map(|(name, value)| {
                (
                    name.to_string_lossy().into_owned(),
                    value.to_string_lossy().into_owned(),
                )
            })
            .collect(),
        mounts: inputs.mounts.iter().map(project_mount).collect(),
    }
}

/// Project the resolved rooting, identity, run-as identity, network, network filter,
/// PID namespace, hostname, streams, limits and hardening onto the manifest's
/// `[sandbox]`.
///
/// The root and the identity map are recorded as their *kind*. Their fields are a path
/// the build chose or an id range the host allocated, so recording them would make the
/// record a property of the machine. The kind is what a reader can act on: `overlay`
/// versus `plain` is the difference between a layered build and a flat one whatever the
/// paths were.
///
/// The library's resolved types are `#[non_exhaustive]`, so a field it adds compiles
/// here unread. What checks this projection against the whole record instead is
/// `the_projection_decides_every_resolved_key`, which pins every key the library
/// serializes for the profile boot2deb records. A key the library adds fails it until
/// this function records the key or the test states why the record leaves it out.
fn project_posture(inputs: &ferroday_cage::ResolvedInputs) -> SandboxPosture {
    let root = match &inputs.root {
        ResolvedRoot::Host => "host",
        ResolvedRoot::Plain { .. } => "plain",
        ResolvedRoot::Overlay { .. } => "overlay",
        // The enum is `#[non_exhaustive]`, so a rooting mode this release cannot name is
        // still recorded as one it does not know rather than silently rendered as a mode
        // it is not.
        _ => "unknown",
    };
    let identity = match &inputs.identity {
        ResolvedIdentity::Caller => "caller",
        ResolvedIdentity::Single => "single",
        ResolvedIdentity::Ranged { .. } => "ranged",
        _ => "unknown",
    };
    let network = match inputs.network {
        Network::Isolated => "isolated",
        Network::Host => "host",
        Network::None => "none",
        _ => "unknown",
    };
    let mut posture = SandboxPosture {
        root: root.to_string(),
        identity: identity.to_string(),
        network: network.to_string(),
        // The profile declares it, so this is [`SANDBOX_HOSTNAME`] on every build host;
        // only a hostname that is not UTF-8 could be lossy here, and no declared one is.
        hostname: inputs.hostname.to_string_lossy().into_owned(),
        pid_namespace: inputs.pid_namespace,
        no_new_privileges: inputs.no_new_privileges,
        run_as: inputs.run_as.as_ref().map(|identity| SandboxRunAs {
            uid: identity.get_uid(),
            gid: identity.get_gid(),
            groups: identity.get_groups().to_vec(),
        }),
        streams: project_streams(&inputs.streams),
        // Overwritten below when the layer is compiled in; `unavailable` is the honest
        // value when it is not, and it is written either way — an absent key could not
        // be told from one written before the key existed.
        hardening: "unavailable".to_string(),
        seccomp_instructions: None,
        keep_capabilities: None,
        rlimits: inputs
            .rlimits
            .iter()
            .map(|limit| SandboxRlimit {
                resource: limit.resource.spelling().to_string(),
                soft: limit.soft.to_string(),
                hard: limit.hard.to_string(),
            })
            .collect(),
        landlock_fs: Vec::new(),
        landlock_net: Vec::new(),
        landlock_scope: None,
        landlock_abi: None,
        network_filter: inputs
            .network_filter
            .iter()
            .flat_map(|filter| &filter.refusals)
            .map(|refusal| SandboxSyscallRefusal {
                syscall: refusal.syscall.clone(),
                first_argument: refusal.first_argument,
                second_argument: refusal.second_argument,
                third_argument: refusal.third_argument,
                errno: refusal.errno,
            })
            .collect(),
    };
    match &inputs.hardening {
        ResolvedHardening::Unavailable => {}
        ResolvedHardening::Applied {
            landlock_fs,
            landlock_net,
            landlock_scope,
            seccomp_instructions,
            keep_capabilities,
            landlock_abi,
            ..
        } => {
            posture.hardening = "applied".to_string();
            posture.seccomp_instructions = *seccomp_instructions;
            posture.keep_capabilities = keep_capabilities.map(hex_access);
            posture.landlock_scope = Some(hex_access(*landlock_scope));
            posture.landlock_abi = *landlock_abi;
            posture.landlock_fs = landlock_fs
                .iter()
                .map(|grant| SandboxLandlockFs {
                    path: grant.path.display().to_string(),
                    access: hex_access(grant.access),
                })
                .collect();
            posture.landlock_net = landlock_net
                .iter()
                .map(|grant| SandboxLandlockNet {
                    port: grant.port,
                    access: hex_access(grant.access),
                })
                .collect();
        }
        // A hardening disposition this release cannot name still says so, rather than
        // reading as the compiled-out case it is not.
        _ => posture.hardening = "unknown".to_string(),
    }
    posture
}

/// Project the three standard streams onto the manifest's `[sandbox.streams]`.
///
/// A kind per stream and nothing more: [`ResolvedStdio::Fd`] refers to a descriptor the
/// launch supplied, which is a live resource of this run's and not something a record
/// can keep — the same rule the root and the identity map are recorded under.
fn project_streams(streams: &ResolvedStreams) -> SandboxStreams {
    SandboxStreams {
        stdin: stdio_kind(streams.stdin),
        stdout: stdio_kind(streams.stdout),
        stderr: stdio_kind(streams.stderr),
    }
}

/// One stream's disposition as the manifest writes it.
fn stdio_kind(stdio: ResolvedStdio) -> String {
    match stdio {
        ResolvedStdio::Inherit => "inherit",
        ResolvedStdio::Null => "null",
        ResolvedStdio::Fd => "fd",
        // `#[non_exhaustive]`, so a disposition this release cannot name is recorded as
        // one it does not know rather than rendered as a kind it is not.
        _ => "unknown",
    }
    .to_string()
}

/// One 64-bit kernel access mask in the manifest's form: `0x`-prefixed and 16 hex
/// digits, matching how [`hex_flags`] renders a mount's flag word — hex because these
/// are bit sets, and only hex diffs one bit at a time.
fn hex_access(bits: u64) -> String {
    format!("{bits:#018x}")
}

/// Project one resolved mount onto the manifest's one flat shape: `target` is always
/// where the mount is established inside the sandbox, `source` always what is exposed
/// there.
///
/// The variants are `#[non_exhaustive]`, so each arm binds what it reads and elides the
/// rest with `..`. Unlike [`forward_bootstrap_event`], where a progress stream may drop a
/// milestone it has no line for, a record whose value is being complete may not drop an
/// input: `the_projection_decides_every_resolved_key` pins every key a mount in the
/// recorded profile contains, so a field the library adds fails that test rather than
/// going silently missing from every later manifest.
fn project_mount(mount: &ResolvedMount) -> SandboxMount {
    let base = |kind: &str| SandboxMount {
        kind: kind.to_string(),
        target: mount.get_target().display().to_string(),
        source: None,
        fstype: None,
        flags: None,
        options: None,
        read_only: None,
    };
    match mount {
        ResolvedMount::Tmpfs { flags, data, .. } => SandboxMount {
            flags: Some(hex_flags(*flags)),
            options: data_string(data),
            ..base("tmpfs")
        },
        ResolvedMount::Procfs { .. } => base("procfs"),
        ResolvedMount::Devpts { data, .. } => SandboxMount {
            options: data_string(data),
            ..base("devpts")
        },
        ResolvedMount::Bind {
            source, read_only, ..
        } => SandboxMount {
            source: Some(source.display().to_string()),
            read_only: Some(*read_only),
            ..base("bind")
        },
        ResolvedMount::Raw {
            source,
            fstype,
            flags,
            data,
            ..
        } => SandboxMount {
            source: source.as_ref().map(|p| p.display().to_string()),
            fstype: fstype.clone(),
            flags: Some(hex_flags(*flags)),
            options: data.as_deref().and_then(data_string),
            ..base("raw")
        },
        // `get_target()` gives the link itself; the variant's own `target` is what the
        // link points at, which is what this shape calls a source.
        ResolvedMount::Symlink { target, .. } => SandboxMount {
            source: Some(target.display().to_string()),
            ..base("symlink")
        },
        // The enum is `#[non_exhaustive]`, so a kind this release cannot name is still
        // recorded — by the one thing every mount has — rather than dropped.
        _ => base("unknown"),
    }
}

/// One `MS_*` flag word in the manifest's form: `0x`-prefixed and 8 hex digits, matching
/// how the filesystem pin renders a feature word.
fn hex_flags(flags: u64) -> String {
    format!("{flags:#010x}")
}

/// A mount's filesystem data string, or `None` where it contains none: the library
/// freezes an unset one as the empty string, and `options = ""` would read as a value
/// rather than an absence.
fn data_string(data: &str) -> Option<String> {
    (!data.is_empty()).then(|| data.to_string())
}

/// The environment for every sandbox command. With `base_env(false)` on the builder
/// these entries and the per-run `spec.env` are the whole of it — the host env never
/// leaks in (reproducibility, and it avoids `dpkg`/`perl` reading the host
/// `HOME`/locale), and neither does the cage library's own base. Per-run `spec.env`
/// entries are applied afterwards and override these. `TZ=UTC` and `LC_ALL=C.UTF-8`
/// pin timezone and locale so packaged timestamps/collation do not vary with the
/// build host; the host-side [`build::run`] normalizes the same
/// two vars.
const SANDBOX_ENV: &[(&str, &str)] = &[
    ("PATH", "/usr/sbin:/usr/bin:/sbin:/bin"),
    ("HOME", "/root"),
    ("LC_ALL", "C.UTF-8"),
    ("TZ", "UTC"),
    ("DEBIAN_FRONTEND", "noninteractive"),
];

/// The hostname every sandbox command sees, declared rather than inherited from the build
/// host. The same name the kernel stage gives `KBUILD_BUILD_HOST`, so a build that stamps
/// its host stamps the builder's name either way.
const SANDBOX_HOSTNAME: &str = "boot2deb";

/// Relay one Debian-provisioner [`DebianEvent`] to a [`Step`]: the fetch/resolve/
/// download/extract milestones as informational log lines, and a configuring
/// dpkg wave's raw output on its own stream. The dpkg bytes are not
/// line-buffered, so each chunk is logged as one lossy line — good enough for a
/// bootstrap progress channel, which is not the reproducible build output.
pub(crate) fn forward_bootstrap_event(step: &Step, event: DebianEvent<'_>) {
    match event {
        DebianEvent::Fetching { url, .. } => step.log(format!("fetching {url}")),
        DebianEvent::Resolving => step.log("resolving the package set"),
        // The closure the bootstrap itself resolved and is about to install — the
        // build sandbox's only record of what it contains, and the rootfs node's
        // manifest source.
        DebianEvent::Resolved { plan, .. } => step.log(format!(
            "bootstrap resolved {} packages",
            plan.packages.len()
        )),
        DebianEvent::Downloading {
            package,
            index,
            total,
            ..
        } => step.log(format!("downloading {package} ({index}/{total})")),
        DebianEvent::Extracting { package, .. } => step.log(format!("extracting {package}")),
        // One line per dependency the resolution could not satisfy. A resolve reports
        // every refusal before it fails, so the log contains the whole list a user has to
        // correct rather than the first item of it — and it shows it on the way past,
        // where a reader is already looking, instead of only inside the error.
        DebianEvent::Unsatisfiable {
            requirement,
            required_by,
            reason,
            ..
        } => step.log(format!(
            "unsatisfiable: {required_by} requires {requirement}, and {reason}"
        )),
        // One line per pair of packages that cannot be installed together, reported
        // beside the refusals and for the same reason.
        DebianEvent::Conflict {
            stated_by,
            relation,
            against,
            ..
        } => step.log(format!(
            "conflict: {stated_by} states {relation}, which names {against}"
        )),
        // A stanza the resolver left out is a package no resolution can select, so a
        // count above zero is worth a reader's attention. A live archive reports none.
        DebianEvent::Index {
            packages, skipped, ..
        } => step.log(if skipped == 0 {
            format!("the merged index offers {packages} packages")
        } else {
            format!(
                "the merged index offers {packages} packages, and leaves out {skipped} \
                 stanza(s) the resolver cannot act on"
            )
        }),
        DebianEvent::CommandOutput { stream, bytes, .. } => {
            let text = String::from_utf8_lossy(bytes);
            let text = text.trim_end_matches(['\n', '\r']);
            if !text.is_empty() {
                let stream = match stream {
                    DebianStream::Stderr => Stream::Stderr,
                    // Stdout and any future stream default to the stdout tag.
                    _ => Stream::Stdout,
                };
                step.relay(stream, text.to_string());
            }
        }
        // Two levels of openness, and each needs its own escape. The wildcard absorbs a
        // future *variant*; the `..` in every struct arm above absorbs a future *field*
        // within a variant already matched here. Both are required: a milestone this
        // build has no line for is silently ignored rather than breaking the match.
        _ => {}
    }
}

/// An [`Observer`] that relays a cage command's captured output to a [`Step`],
/// line by line, matching the host-side [`build::run`]
/// behavior: each stdout/stderr line becomes an [`Event::Log`](crate::event::Event)
/// as it is produced, and the last [`STDERR_TAIL`](crate::build::STDERR_TAIL)
/// stderr lines are retained for a [`CommandFailed`](EngineError::CommandFailed)
/// message.
///
/// The cage delivers raw byte chunks whose boundaries have no meaning, so this
/// buffers each stream and splits on newlines; [`flush`](Self::flush) emits any
/// trailing partial line after the command exits.
///
/// Shared with the OS rootfs node ([`crate::rootfs::build_rootfs`]), whose post-bootstrap customize steps run in cages too.
pub(crate) struct StepObserver<'a> {
    step: &'a Step<'a>,
    stdout_buf: Vec<u8>,
    stderr_buf: Vec<u8>,
    stderr_tail: VecDeque<String>,
}

impl<'a> StepObserver<'a> {
    /// A fresh observer relaying to `step`.
    pub(crate) fn new(step: &'a Step<'a>) -> Self {
        StepObserver {
            step,
            stdout_buf: Vec::new(),
            stderr_buf: Vec::new(),
            stderr_tail: VecDeque::with_capacity(build::STDERR_TAIL),
        }
    }

    /// Emit one complete line, retaining stderr lines in the tail buffer.
    fn emit_line(&mut self, stream: Stream, line: String) {
        if stream == Stream::Stderr {
            if self.stderr_tail.len() == build::STDERR_TAIL {
                self.stderr_tail.pop_front();
            }
            self.stderr_tail.push_back(line.clone());
        }
        self.step.relay(stream, line);
    }

    /// Append `chunk` to `stream`'s buffer and emit every newly complete line.
    fn ingest(&mut self, stream: Stream, chunk: &[u8]) {
        match stream {
            Stream::Stdout => self.stdout_buf.extend_from_slice(chunk),
            Stream::Stderr => self.stderr_buf.extend_from_slice(chunk),
        }
        loop {
            let newline = {
                let buf = match stream {
                    Stream::Stdout => &self.stdout_buf,
                    Stream::Stderr => &self.stderr_buf,
                };
                buf.iter().position(|&b| b == b'\n')
            };
            let Some(pos) = newline else { break };
            let mut line: Vec<u8> = {
                let buf = match stream {
                    Stream::Stdout => &mut self.stdout_buf,
                    Stream::Stderr => &mut self.stderr_buf,
                };
                buf.drain(..=pos).collect()
            };
            // Strip the trailing newline (and a CR before it, if any).
            while matches!(line.last(), Some(b'\n' | b'\r')) {
                line.pop();
            }
            self.emit_line(stream, String::from_utf8_lossy(&line).into_owned());
        }
    }

    /// Emit any trailing bytes not terminated by a newline (a command whose last
    /// line has no final `\n`). Call once after the command exits.
    pub(crate) fn flush(&mut self) {
        for stream in [Stream::Stdout, Stream::Stderr] {
            let mut line = match stream {
                Stream::Stdout => std::mem::take(&mut self.stdout_buf),
                Stream::Stderr => std::mem::take(&mut self.stderr_buf),
            };
            if line.is_empty() {
                continue;
            }
            while matches!(line.last(), Some(b'\r')) {
                line.pop();
            }
            self.emit_line(stream, String::from_utf8_lossy(&line).into_owned());
        }
    }

    /// The retained stderr tail, joined for a failure message.
    pub(crate) fn stderr_tail(&self) -> String {
        self.stderr_tail
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl Observer for StepObserver<'_> {
    fn stdout(&mut self, chunk: &[u8]) {
        self.ingest(Stream::Stdout, chunk);
    }

    fn stderr(&mut self, chunk: &[u8]) {
        self.ingest(Stream::Stderr, chunk);
    }
}

/// A spec for a root at `arch` from the shipped tree's live archive for `suite`, whose
/// shared directories are under `dir`.
#[cfg(test)]
pub(crate) fn spec_for_tests(dir: &Path, arch: &str, suite: &str) -> SandboxSpec {
    let (archive, components) = crate::bootstrap::test_archive(suite);
    SandboxSpec {
        bases: dir.join("bases"),
        packages: dir.join("packages"),
        arch: arch.into(),
        archive,
        components,
        keyring: crate::bootstrap::test_keyring(),
    }
}

/// A real, provisioned packaging root for the end-to-end tests that archive a `.deb`
/// through one.
///
/// Its shared directories are at a stable path under `target/`, so a second run of the
/// tests reuses the root, and parallel tests meet at its lock as two builds do. It is the
/// *build's* configuration — the shipped suite, the default mirror, the same
/// [`PACKAGING_DEPS`] — so what the tests exercise is the root a build would get.
///
/// `None` where the host cannot provision one (no network, no unprivileged
/// namespaces), through [`hosttool::require_ok`](crate::hosttool::require_ok) — so a
/// tool-minimal dev host skips with a note while a CI job that sets
/// `BOOT2DEB_REQUIRE_HOST_TOOLS` panics rather than passing quietly.
#[cfg(test)]
pub(crate) fn packaging_root_for_tests(step: &Step) -> Option<PackagingSandbox> {
    // Under `target/` rather than a `tempdir`, so the ~30 s bootstrap is paid once per
    // machine instead of once per run. `CARGO_TARGET_TMPDIR` would be the idiomatic
    // spelling but is set only for integration tests, and these are unit tests.
    let shared = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-roots");
    let arch = boot2deb_core::HostInfo::detect().debian_arch()?;
    // The suite the shipped boards package under, so the tests exercise the real
    // configuration rather than a stand-in.
    let root = PackagingSandbox::new(spec_for_tests(&shared, arch, "forky"));
    crate::hosttool::require_ok("provisioning a packaging root", root.base.ensure(step))?;
    Some(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferroday_cage::RawMount;
    use std::collections::BTreeSet;

    /// What a session writes in the packaging root is gone after it, and the root every
    /// build archives with is as it was.
    #[test]
    fn a_session_in_the_packaging_root_leaves_the_shared_root_alone() {
        let sink = |_: crate::event::Event| {};
        let step = Step::start(&sink, "test");
        let Some(root) = packaging_root_for_tests(&step) else {
            return;
        };
        let tmp = tempfile::tempdir_in(root.base.ensure(&step).unwrap().path().parent().unwrap())
            .unwrap();
        let blocker = ferroday_cage::host::overlay_blocker(tmp.path());
        if crate::hosttool::require_ok("an unprivileged overlay", blocker.map_or(Ok(()), Err))
            .is_none()
        {
            return;
        }
        let scratch = tmp.path().join("session");
        let session = root.session(&scratch, &step).unwrap();
        let script = "echo changed > /usr/bin/dpkg-deb && echo new > /usr/session-was-here";
        run_in(
            session.profile(),
            &SandboxRun {
                work: Path::new("/"),
                binds: &[],
                env: &[],
                argv: &["sh".into(), "-c".into(), script.into()],
                context: "write in a session",
                probe: None,
            },
            &step,
        )
        .unwrap();
        let shared = root.base.ensure(&step).unwrap().path();
        assert!(scratch.join("upper/usr/session-was-here").exists());
        assert!(!shared.join("usr/session-was-here").exists());
        assert!(
            std::fs::metadata(shared.join("usr/bin/dpkg-deb"))
                .unwrap()
                .len()
                > 100
        );
        drop(session);
        assert!(!scratch.exists());
    }

    /// A layered build root's environment, managed mounts and launch posture are a plain
    /// rootfs's, exactly — the two rooting modes differ in the root and in nothing else.
    ///
    /// This is what lets the provenance record one profile for a build whose stages run
    /// in overlay roots: [`resolved_inputs`] resolves [`baseline`], so if
    /// [`baseline_overlay`] contained so much as one different variable, mount, limit or
    /// identity, the record would describe an environment no compile ran in.
    ///
    /// The rooting *kind* is the one field that must differ, and the test asserts that
    /// too: a record in which an overlay build and a flat one read identically would be
    /// hiding the difference rather than proving there is none.
    #[test]
    fn an_overlay_root_runs_under_the_same_profile_as_a_plain_one() {
        let tmp = tempfile::tempdir().unwrap();
        let (lower, upper) = (tmp.path().join("base"), tmp.path().join("upper"));
        std::fs::create_dir_all(&lower).unwrap();
        // An unprivileged overlay is a host capability `doctor` gates a media-accel
        // build on; where it is absent this assertion cannot be made at all.
        if let Some(blocker) = ferroday_cage::host::overlay_blocker(tmp.path()) {
            assert!(
                std::env::var_os("BOOT2DEB_REQUIRE_HOST_TOOLS").is_none(),
                "BOOT2DEB_REQUIRE_HOST_TOOLS is set but this host cannot establish an \
                 unprivileged overlay ({blocker}) — a CI job that gates media-accel \
                 builds on the overlay check must be able to establish one"
            );
            eprintln!("skipping: no unprivileged overlay on this host: {blocker}");
            return;
        }

        let resolve = |builder: ferroday_cage::CageBuilder| {
            project(
                builder
                    .command("true")
                    .build()
                    .expect("the profile resolves")
                    .resolved_inputs(),
            )
        };
        let plain = resolve(baseline(&lower));
        let overlaid = resolve(baseline_overlay(&lower, &upper));

        assert_eq!(plain.env, overlaid.env, "the declared environment differs");
        // Compared as the record renders them, since that is what a reader of two
        // images' provenance would diff.
        assert_eq!(plain.mounts, overlaid.mounts, "the managed mounts differ");
        assert_eq!(plain.posture.root, "plain");
        assert_eq!(plain.posture.identity, overlaid.posture.identity);
        assert_eq!(plain.posture.network, overlaid.posture.network);
        assert_eq!(plain.posture.hardening, overlaid.posture.hardening);
        assert_eq!(plain.posture.rlimits, overlaid.posture.rlimits);
        assert_eq!(
            overlaid.posture.root, "overlay",
            "the rooting kind is the one field the two modes must differ in"
        );
    }

    /// The posture the provenance records is the one boot2deb declares, resolved rather
    /// than restated: a network the profile leaves at a library default, or a hardening
    /// key omitted because the feature is compiled out, would each be a record that
    /// silently stopped describing the build.
    ///
    /// `network` is the essential assertion. It is a *declared* posture — [`profile`]
    /// sets it so that this record can state it — and a build step acquiring an egress
    /// surface because a library default moved is exactly what declaring it prevents. The
    /// hardening key is the other: boot2deb selects no `hardening` feature, so
    /// `unavailable` is the honest value, and writing it is what keeps a record readable
    /// without knowing which builder wrote it.
    #[test]
    fn the_recorded_posture_is_the_one_boot2deb_declares() {
        let recorded = resolved_inputs().expect("the profile resolves on any Linux host");
        assert_eq!(
            recorded.posture.network, "isolated",
            "every sandboxed command runs with loopback only"
        );
        assert_eq!(
            recorded.posture.identity, "single",
            "the package stages keep the profile's single-identity map; the rootfs \
             customize adds the subordinate one per run"
        );
        assert_eq!(
            recorded.posture.root, "plain",
            "the stand-in root is a tree"
        );
        assert_eq!(
            recorded.posture.hardening, "unavailable",
            "boot2deb selects no hardening feature, and the record says so rather than \
             omitting the key"
        );
        assert!(recorded.posture.landlock_fs.is_empty());
        assert!(recorded.posture.landlock_net.is_empty());
        assert_eq!(recorded.posture.seccomp_instructions, None);
        assert_eq!(recorded.posture.keep_capabilities, None);
        // Declared for the same reason `network` is, and required for a second: a
        // `/dev/null` standard input puts the command in a session of its own, out of
        // reach of the operator's controlling terminal. Inherited, a maintainer script
        // could open `/dev/tty` and read from it — or push characters into its input
        // queue for the operator's shell to run afterwards.
        assert_eq!(
            recorded.posture.streams.stdin, "null",
            "a build is non-interactive by construction, and out of the caller's session"
        );
        // The profile's plan, not a claim about a compile: `run_with` attaches pipes at
        // each launch, which supersedes this pair at that call site.
        assert_eq!(recorded.posture.streams.stdout, "inherit");
        assert_eq!(recorded.posture.streams.stderr, "inherit");
        // Declared, so what a build reads back from `uname -n` is the builder's name on
        // every host rather than whichever machine ran it.
        assert_eq!(recorded.posture.hostname, SANDBOX_HOSTNAME);
        assert!(
            recorded.posture.pid_namespace,
            "a build's processes are its own"
        );
        // uid 0 inside, which `dpkg-buildpackage` requires, and so nothing that would set
        // the no-new-privileges flag.
        assert_eq!(recorded.posture.run_as, None);
        assert!(!recorded.posture.no_new_privileges);
        // An isolated network is a namespace of its own, so the library's network filter
        // is installed and recorded: on every host it refuses a vsock socket and an
        // io_uring, and on x86 socket creation through `socketcall` as well.
        let refused: Vec<&str> = recorded
            .posture
            .network_filter
            .iter()
            .map(|refusal| refusal.syscall.as_str())
            .collect();
        assert!(
            refused.contains(&"socket") && refused.contains(&"io_uring_setup"),
            "the isolated profile records its network filter: {refused:?}"
        );
    }

    /// Every key the sandbox library's resolved record contains for the profile boot2deb
    /// records is one [`project_posture`] and [`project_mount`] have decided about.
    ///
    /// The library's resolved types are `#[non_exhaustive]`, so a field it adds compiles
    /// in the projection unread and would be silently absent from every later manifest.
    /// This pins the record's keys instead, read through the library's own serialization
    /// of it (its `serde` feature, enabled for tests only). A key that appears here fails
    /// the test until the projection records it, or until this list states why the
    /// record leaves it out.
    ///
    /// Left out by decision, each for the reason the projection's doc gives: the root's
    /// path, which is the stand-in tree this resolved against, and so a property of the
    /// machine. `env` is a map read whole, so its variable names are values here rather
    /// than keys. `cgroup`, `present-as`, `mount-filter` and `process-filter` are `null`
    /// under this profile, which has no cgroup, presents no identity, mounts nothing
    /// inside a writable bind and keeps its own PID namespace. Setting any of them would
    /// bring keys beneath it that fail this test.
    #[test]
    fn the_projection_decides_every_resolved_key() {
        const DECIDED: &[&str] = &[
            // Null: the profile sets no cgroup parent or limit.
            "cgroup",
            "env",
            "hardening",
            "hardening.kind",
            "hostname",
            "identity",
            "identity.kind",
            // Null: no mount of the profile rests on a name the command can move.
            "mount-filter",
            "mounts",
            "mounts[]",
            "mounts[].data",
            "mounts[].flags",
            "mounts[].kind",
            // A symlink's own path, which the record contains as its `target`.
            "mounts[].path",
            "mounts[].read-only",
            "mounts[].source",
            "mounts[].target",
            "network",
            "network-filter",
            "network-filter.refusals",
            "network-filter.refusals[]",
            "network-filter.refusals[].errno",
            "network-filter.refusals[].first-argument",
            "network-filter.refusals[].second-argument",
            "network-filter.refusals[].syscall",
            "network-filter.refusals[].third-argument",
            "no-new-privileges",
            "pid-namespace",
            // Null: the profile presents the caller as no other identity.
            "present-as",
            // Null: the command has a PID namespace of its own.
            "process-filter",
            "rlimits",
            "root",
            "root.kind",
            // Left out: a path on the build host. The record contains the kind.
            "root.path",
            "run-as",
            "streams",
            "streams.stderr",
            "streams.stdin",
            "streams.stdout",
        ];

        fn walk(path: &str, value: &serde_json::Value, keys: &mut BTreeSet<String>) {
            match value {
                serde_json::Value::Object(map) => {
                    for (key, inner) in map {
                        let here = match path {
                            "" => key.clone(),
                            _ => format!("{path}.{key}"),
                        };
                        keys.insert(here.clone());
                        if here != "env" {
                            walk(&here, inner, keys);
                        }
                    }
                }
                serde_json::Value::Array(items) => {
                    for item in items {
                        let here = format!("{path}[]");
                        keys.insert(here.clone());
                        walk(&here, item, keys);
                    }
                }
                _ => {}
            }
        }

        let scratch = tempfile::tempdir().unwrap();
        let inputs = baseline(scratch.path())
            .command("true")
            .build()
            .expect("the profile resolves")
            .resolved_inputs();
        let mut keys = BTreeSet::new();
        walk("", &serde_json::to_value(&inputs).unwrap(), &mut keys);

        let decided: BTreeSet<String> = DECIDED.iter().map(|k| k.to_string()).collect();
        let new: Vec<&String> = keys.difference(&decided).collect();
        let gone: Vec<&String> = decided.difference(&keys).collect();
        assert!(
            new.is_empty() && gone.is_empty(),
            "the sandbox library's resolved record moved: new keys {new:?} need a \
             decision in project_posture/project_mount, and keys {gone:?} are no longer \
             reported"
        );
    }

    /// A cross base has exactly one compiler for the target, and the choice of it is
    /// what keeps two targets — and a native root — in trees of their own.
    ///
    /// Asserted through [`base_root_name`] as well as the set, because the set only
    /// matters here insofar as it affects the name: that is what decides whether a build
    /// provisions a root or silently compiles in the wrong one.
    #[test]
    fn a_cross_base_names_one_compiler_for_its_target() {
        let arm64 = SandboxRole::Cross { target: "arm64" }.base_packages("amd64");
        assert_eq!(arm64.first().unwrap(), "crossbuild-essential-arm64");
        // Plus the shared set, whose own `build-essential` is the *host* compiler kbuild
        // and u-boot build their `scripts/` and `mkimage` with.
        assert_eq!(arm64.len(), CROSS_DEPS.len() + 1);
        assert!(arm64.iter().any(|p| p == "build-essential"));

        // A root whose target is its own architecture adds nothing: `build-essential` is
        // already the compiler it wants, and declaring it twice would be a package set
        // that does not describe a tree.
        let native = SandboxRole::Cross { target: "amd64" }.base_packages("amd64");
        assert_eq!(
            native,
            CROSS_DEPS.iter().map(|p| p.to_string()).collect::<Vec<_>>()
        );

        let (archive, _) = crate::bootstrap::test_archive("forky");
        let name = |role| base_root_name(role, "amd64", &archive);
        let cross_arm64 = name(SandboxRole::Cross { target: "arm64" });
        assert_ne!(cross_arm64, name(SandboxRole::Cross { target: "armhf" }));
        assert_ne!(cross_arm64, name(SandboxRole::Cross { target: "amd64" }));
        // And no cross root is ever a target root, whatever their package sets digest to.
        assert_ne!(cross_arm64, name(SandboxRole::Target));
        assert!(
            cross_arm64.starts_with("cross-amd64-forky-"),
            "{cross_arm64}"
        );
    }

    /// An empty argv is refused before anything is built, rather than reaching the
    /// `argv[0]` index inside the cage builder as a panic. [`SandboxRun`] is public, so
    /// a spec can arrive from outside this crate.
    #[test]
    fn an_empty_argv_is_an_error_not_a_panic() {
        let spec = SandboxRun {
            work: Path::new("/"),
            binds: &[],
            env: &[],
            argv: &[],
            context: "a spec with no program",
            probe: None,
        };
        // Fails on the empty argv, not on the bogus root — the check runs first.
        match build_cage(baseline(Path::new("/nonexistent")), &spec).unwrap_err() {
            EngineError::EmptyArgv { context } => assert_eq!(context, "a spec with no program"),
            other => panic!("expected EmptyArgv, got {other}"),
        }
    }

    #[test]
    fn step_observer_splits_lines_and_keeps_a_stderr_tail() {
        use crate::event::{Event, EventSink};
        use std::cell::RefCell;

        // A sink that records every emitted (stream, line) so the observer's line
        // splitting and stderr-tail retention can be asserted.
        #[derive(Default)]
        struct Recorder(RefCell<Vec<(Stream, String)>>);
        impl EventSink for Recorder {
            fn emit(&self, event: Event) {
                if let Event::Log { stream, line, .. } = event {
                    self.0.borrow_mut().push((stream, line));
                }
            }
        }

        let sink = Recorder::default();
        let step = Step::start(&sink, "cage");
        let mut obs = StepObserver::new(&step);

        // Chunks split mid-line: "one\ntw" then "o\n" must yield lines "one","two".
        obs.stdout(b"one\ntw");
        obs.stdout(b"o\n");
        // A stderr line with no trailing newline is emitted by flush().
        obs.stderr(b"warn: bad\ntrailing-no-newline");
        obs.flush();

        let events = sink.0.borrow();
        assert!(events.contains(&(Stream::Stdout, "one".to_string())));
        assert!(events.contains(&(Stream::Stdout, "two".to_string())));
        assert!(events.contains(&(Stream::Stderr, "warn: bad".to_string())));
        assert!(events.contains(&(Stream::Stderr, "trailing-no-newline".to_string())));
        // The failure tail contains the stderr lines, in order, and no stdout.
        assert_eq!(obs.stderr_tail(), "warn: bad\ntrailing-no-newline");
    }

    #[test]
    fn describe_names_the_arch_a_root_is_provisioned_at() {
        let sandbox = |role, arch: &str| {
            RootlessSandbox::new(
                role,
                spec_for_tests(Path::new("/w"), arch, "forky"),
                PathBuf::from("/w/sandbox/layers"),
            )
        };
        assert_eq!(
            sandbox(SandboxRole::Target, "arm64").describe(),
            "rootless arm64"
        );
        // A cross root names both arches, because naming one would read as the other:
        // this is an amd64 tree that emits arm64.
        assert_eq!(
            sandbox(SandboxRole::Cross { target: "arm64" }, "amd64").describe(),
            "cross amd64 -> arm64"
        );
    }

    /// The directory the roots are in is the owner's alone, whether it is new or an
    /// earlier run left it open. Its parent keeps the modes it has, since a group can have
    /// been given a file further along the same path.
    #[test]
    fn a_directory_of_build_roots_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        std::fs::create_dir(&work).unwrap();
        std::fs::set_permissions(&work, std::fs::Permissions::from_mode(0o755)).unwrap();
        let sandbox = work.join("sandbox");
        private_dir(&sandbox).unwrap();
        assert_eq!((mode(&sandbox), mode(&work)), (0o700, 0o755));
        std::fs::set_permissions(&sandbox, std::fs::Permissions::from_mode(0o755)).unwrap();
        private_dir(&sandbox).unwrap();
        assert_eq!((mode(&sandbox), mode(&work)), (0o700, 0o755));
    }

    /// A layer that cannot be removed ends the stage. Staging over it would put the
    /// packages of the run that left it into this one.
    #[test]
    fn a_layer_that_cannot_be_removed_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let stage = tmp.path().join("ffmpeg");
        discard_upper(&stage).expect("nothing there is nothing to remove");
        std::fs::create_dir_all(stage.join("upper/usr")).unwrap();
        discard_upper(&stage).unwrap();
        assert!(!stage.exists());
        // A path the removal refuses whoever runs the test.
        std::fs::create_dir_all(stage.join("upper")).unwrap();
        assert!(discard_upper(&stage.join("upper/..")).is_err());
        assert!(stage.exists());
    }

    /// Writes a dpkg status database into a throwaway upper and returns its root.
    fn upper_with_status(body: &str) -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("var/lib/dpkg");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("status"), body).unwrap();
        tmp
    }

    #[test]
    fn a_layer_that_staged_nothing_is_not_incoherent() {
        // The empty-delta case: no install, so no copy-up of the database.
        let tmp = tempfile::tempdir().unwrap();
        assert!(check_layer_coherent("ffmpeg", tmp.path()).is_ok());
    }

    #[test]
    fn a_coherent_staged_tree_passes() {
        let body = [
            "Package: thing",
            "Status: install ok installed",
            "Version: 1",
            "Depends: libc6 (>= 2.0)",
            "",
            "Package: libc6",
            "Status: install ok installed",
            "Version: 2.43-1",
            "",
        ]
        .join("\n");
        let tmp = upper_with_status(&body);
        assert!(check_layer_coherent("ffmpeg", tmp.path()).is_ok());
    }

    #[test]
    fn an_archive_skew_is_named_with_both_versions() {
        // The real failure this exists for: the layer's glib wants a libc the cached
        // base does not contain, and the compile that follows blames something else.
        let body = [
            "Package: libglib2.0-0t64",
            "Status: install ok installed",
            "Version: 2.88.3-3",
            "Depends: libc6 (>= 2.43)",
            "",
            "Package: libc6",
            "Status: install ok installed",
            "Version: 2.42-17",
            "",
        ]
        .join("\n");
        let tmp = upper_with_status(&body);
        let err = check_layer_coherent("ffmpeg", tmp.path()).unwrap_err();
        let rendered = err.to_string();
        assert!(rendered.contains("libglib2.0-0t64"), "{rendered}");
        assert!(rendered.contains("libc6 (>= 2.43)"), "{rendered}");
        assert!(rendered.contains("2.42-17"), "{rendered}");
        assert!(rendered.contains("ffmpeg"), "names the stage: {rendered}");
        // An error a reader can act on states what to do.
        assert!(
            rendered.contains("Run the build again"),
            "names the remedy: {rendered}"
        );
    }

    /// The recorded profile is what the manifest claims it is: the declared environment
    /// entire, and a mount set that contains nothing belonging to the build host — so two
    /// manifests differing here differ because the *builder* changed, not because the
    /// machines did.
    #[test]
    fn the_recorded_profile_is_declared_and_host_independent() {
        let profile = resolved_inputs().expect("the profile resolves");

        // `base_env(false)` in force: SANDBOX_ENV is the whole environment, with nothing
        // composed underneath it. An entry appearing here that this file does not
        // declare means the library's own base reached a compile.
        assert_eq!(profile.env.len(), SANDBOX_ENV.len());
        for (key, value) in SANDBOX_ENV {
            assert_eq!(profile.env.get(*key).map(String::as_str), Some(*value));
        }

        // The only host paths the profile exposes are the six /dev character devices,
        // which cannot be created inside an unprivileged namespace. Anything else — the
        // stand-in root this resolved against above all — would make the record a
        // property of the machine that built the image.
        for mount in &profile.mounts {
            assert!(
                mount.target.starts_with('/'),
                "mount target is not a path inside the sandbox: {mount:?}"
            );
            if mount.kind == "bind" {
                let source = mount.source.as_deref().expect("a bind names its source");
                assert!(
                    source.starts_with("/dev/"),
                    "the profile binds a host path: {source}"
                );
            }
        }

        // The five /dev symlinks, which no other accessor reports and which a consumer
        // cannot re-create by hand — the reason the mount half is the payload.
        let links: Vec<&str> = profile
            .mounts
            .iter()
            .filter(|m| m.kind == "symlink")
            .map(|m| m.target.as_str())
            .collect();
        for link in [
            "/dev/stdin",
            "/dev/stdout",
            "/dev/stderr",
            "/dev/fd",
            "/dev/ptmx",
        ] {
            assert!(links.contains(&link), "missing {link} in {links:?}");
        }
    }

    /// The flat shape contains every kind's parameters: `raw` is the widest, and the one
    /// kind whose source, filesystem type, and data string are each optional.
    ///
    /// The library's resolved mounts cannot be constructed outside it, so each case is a
    /// real cage containing the raw mount, resolved, and its mount read back by target.
    #[test]
    fn a_raw_mount_projects_its_whole_parameter_set() {
        let scratch = tempfile::tempdir().unwrap();
        let resolve = |mount: RawMount| -> SandboxMount {
            let inputs = baseline(scratch.path())
                .command("true")
                .raw_mount(mount)
                .build()
                .expect("a cage with one raw mount resolves")
                .resolved_inputs();
            let resolved = inputs
                .mounts
                .iter()
                .find(|m| m.get_target() == Path::new("/run"))
                .expect("the raw mount is in the resolved set");
            project_mount(resolved)
        };

        let full = resolve(
            RawMount::new("/run")
                .source("tmpfs")
                .fstype("tmpfs")
                .flags(6)
                .data("mode=0755"),
        );
        assert_eq!(full.kind, "raw");
        assert_eq!(full.target, "/run");
        assert_eq!(full.source.as_deref(), Some("tmpfs"));
        assert_eq!(full.fstype.as_deref(), Some("tmpfs"));
        // Hex, because the word is a bit set and only hex diffs one bit at a time.
        assert_eq!(full.flags.as_deref(), Some("0x00000006"));
        assert_eq!(full.options.as_deref(), Some("mode=0755"));

        // An unset parameter is absent from the record; a zero flag word is not unset,
        // so it is recorded rather than dropped.
        let bare = resolve(RawMount::new("/run"));
        assert_eq!(bare.source, None);
        assert_eq!(bare.fstype, None);
        assert_eq!(bare.options, None);
        assert_eq!(bare.flags.as_deref(), Some("0x00000000"));
    }
}
