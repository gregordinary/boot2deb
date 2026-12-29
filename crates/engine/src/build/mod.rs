//! The compile stages of the build graph. They are `git`/`make` steps wrapped as
//! engine subprocess stages that read the resolved [`Lock`] and emit the
//! structured [`Event`](crate::event::Event) stream.
//!
//! These stages build the device's kernel, bootloader, out-of-tree modules, and media
//! stack. They are [`kernel`] (`git am` series + `make bindeb-pkg`), [`uboot`] with the
//! [`tfa`] BL31 it packs, and [`kmod`]. The media stack is the [`userspace`] MPP/RGA
//! `.deb`s and the [`ffmpeg`] `ffmpeg-rk` `.deb`. They drive
//! the compile invocations directly rather than reimplementing them. The value here is
//! the typed orchestration, the lock-driven pins, and the event stream, not a new
//! build system.
//!
//! **No `.deb` is archived on the host.** The userspace and ffmpeg stages compile *and*
//! package inside a target-arch [`BuildSandbox`]. The
//! u-boot and kmod stages stage their trees on the host, where layout, control text and
//! mode normalization are pure and testable. They then archive them through one
//! `dpkg-deb --build` in the host-arch [`PackagingSandbox`]. Only the kernel is still
//! packaged host-side, by its own `make bindeb-pkg`.
//!
//! [`Lock`]: boot2deb_core::lock::Lock

pub mod app;
mod elf;
pub mod ffmpeg;
pub mod kernel;
pub mod kmod;
pub(crate) mod nodes;
pub(crate) mod probe;
pub mod rkboot;
pub mod tfa;
pub mod uboot;
pub mod userspace;

pub use nodes::{node, nodes, Node, NodeKind};

use crate::error::EngineError;
use crate::event::{Step, Stream};
use crate::sandbox::{
    BuildRoot, BuildRootSpec, BuildSandbox, CompileRoot, PackagingSandbox, SandboxRole, SandboxRun,
};
use crate::signature::{Signature, SignatureBuilder, SignatureManifest};
use crate::{git, patches};
use boot2deb_core::lock::{AppliedSeries, Lock};
use boot2deb_core::pins::PinKind;
use boot2deb_core::series::{Scope, SeriesSet};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Sender};

/// How many trailing stderr lines to keep for a [`EngineError::CommandFailed`]
/// message. The full output already reached the caller as [`Event::Log`](crate::event::Event::Log)
/// events; this is just a self-contained error summary.
pub(crate) const STDERR_TAIL: usize = 40;

/// Host/target build parameters shared by the compile stages.
#[derive(Debug, Clone, Default)]
pub struct BuildEnv {
    /// `CROSS_COMPILE` prefix, `Some` when the host arch differs from the target.
    /// It is `None` for a native build (no prefix passed to `make`).
    pub cross_compile: Option<String>,
    /// Parallelism cap for the whole build. `None` lets each stage default to the
    /// host's available parallelism.
    ///
    /// It bounds every concurrent thing the build does, because the flag means "for
    /// this build", not "for `make`". That is `make -j`, the
    /// `DEB_BUILD_OPTIONS=parallel=` a `dpkg-buildpackage` sees, and the image's `.xz`
    /// worker pool. On a shared or constrained machine an unbounded compression pass is
    /// as unwelcome as an unbounded compile.
    ///
    /// Deliberately **not** in any signature. That is a separate question from
    /// bounding concurrency. A build system whose *output* depends on its job count is
    /// a build system with a bug. Folding it would fragment the artifact cache by
    /// machine size, to key something that is supposed to be invariant. It is recorded
    /// in the provenance manifest instead. A difference between two images from one
    /// lock can be seen there without being paid for on every cache lookup.
    pub jobs: Option<usize>,
    /// The machine's commit-addressed source cache ([`crate::srcfetch`]), which each
    /// stage copies its tree from. `None` fetches straight into the work directory.
    ///
    /// Not in any signature: a tree is its commit, wherever the commit came from.
    pub source_cache: Option<PathBuf>,
    /// Identity of the **cross root** that compiles the kernel, u-boot and the
    /// out-of-tree modules ([`cross_identity`]). It is folded into those three stages'
    /// Tier-2 output signatures, so an artifact built with one compiler is not restored
    /// for a build using another.
    ///
    /// The compiler is a package of that root rather than a host binary. This is
    /// therefore the root's own identity, taken as the name of its tree. That is its
    /// architecture, the target it emits for, its suite and its mirror list.
    ///
    /// Nothing about the build host is in it,
    /// which is the point. Two hosts resolving one lock resolve one compiler.
    pub toolchain_id: String,
    /// Identity of everything host-side that shapes a **sandbox-built** `.deb` — the
    /// userspace and ffmpeg nodes — folded into their output signatures.
    ///
    /// Two inputs, because two things outside the source pins decide those bytes:
    ///
    ///  - The **base the sandbox is provisioned as**: its architecture, suite, ordered
    ///    mirror list and package set, taken as the name of its own tree. The sandbox's
    ///    `gcc` is the compiler for these packages, and the suite alone does not
    ///    identify it. A testing suite's toolchain moves under a fixed suite
    ///    name. What pins it is the mirror, so under `--snapshot pin` two builds at
    ///    different snapshots key differently. Against a *live* mirror the compiler can
    ///    still move under an unchanged key. That residual is what the snapshot exists
    ///    to close, and it cannot be closed from here.
    ///
    ///    Empty for a build that stands up no sandbox at all, which is every build that
    ///    resolves no suite. Such a build runs neither node, so the field is unread
    ///    rather than defaulted. An empty string is no tree's name, so it cannot
    ///    collide with one.
    ///  - The **`qemu-user` interpreter**, where the host cannot execute the target's
    ///    binaries, which is what then executes that compiler
    ///    ([`qemu_identity`](crate::toolchain::HostToolchain::qemu_identity)). A host
    ///    that runs them directly folds no interpreter segment at all rather than an
    ///    empty one. It can therefore never key alike with an emulated build whose qemu
    ///    is merely missing.
    ///
    ///    "Cannot execute" is narrower than "cross". An arm64 host building armhf
    ///    compiles through a cross toolchain and then runs the result natively, so it
    ///    folds no interpreter. Keying on the toolchain question instead would name a
    ///    binary that never ran.
    pub sandbox_id: String,
    /// Identity of the [`PackagingSandbox`] that archives the u-boot and kmod `.deb`s
    /// ([`packaging_identity`]), folded into their output signatures.
    ///
    /// `dpkg-deb`'s version and its `liblzma` shape the archive bytes, and both are
    /// packages of that root. What it resolved to is therefore an input to the output,
    /// in the way [`sandbox_id`](Self::sandbox_id) is for a compiled `.deb`. Two roots
    /// with the same identity hold the same `dpkg`, so their archives are
    /// interchangeable and the cache can serve one for the other. Two that differ
    /// cannot.
    ///
    /// Distinct from `sandbox_id` rather than folded into it, because the two roots move
    /// independently. They contain different package sets, at different architectures,
    /// and the packaging root's suite is not always the image's.
    pub packaging_id: String,
}

/// Compose a [`BuildEnv::sandbox_id`] from the build sandbox's architecture and the
/// build's archive, plus the interpreter that executes what it compiles.
///
/// The first segment is the base root's key
/// ([`base_root_name`](crate::sandbox::base_root_name)). Its digest covers the archive,
/// the base package set and the base recipe version, and its prefix contains the arch and
/// suite. The signature input comes from the function that chooses the directory name,
/// which is what keeps the two from disagreeing. A build keyed on one claim while
/// compiling in a differently-provisioned tree is exactly the failure that digest exists
/// to prevent. A package added to or removed from the base changes what `./configure`
/// detects, so it has to change the key as well as the path.
///
/// The interpreter segment follows where the host cannot execute the target's binaries,
/// because it then runs every compiler invocation. A build that runs them directly folds
/// no segment at all, not an empty one. It can therefore never key alike with an
/// emulated build whose `qemu-user` is merely missing. [`packaging_identity`] has no
/// counterpart for it, since that root is host-arch and nothing is ever interpreted
/// there.
///
/// Lives here, beside the field it fills, rather than at the call sites. It decides when
/// two sandbox-built `.deb`s can be restored for each other, and that is a property of
/// the signature, not of the CLI.
pub fn sandbox_identity(
    arch: &str,
    archive: &crate::bootstrap::Archive,
    toolchain: &crate::toolchain::HostToolchain,
) -> String {
    let base = crate::sandbox::base_root_name(SandboxRole::Target, arch, archive);
    match toolchain.qemu_identity() {
        Some(qemu) => format!("{base} | {qemu}"),
        None => base,
    }
}

/// Compose a [`BuildEnv::toolchain_id`] from the cross sandbox's own architecture, the
/// `target` its toolchain emits for, and the build's archive.
///
/// It is the cross root's key ([`base_root_name`](crate::sandbox::base_root_name) at
/// [`SandboxRole::Cross`]), for the reason the other two identities are their roots'
/// keys. The compiler that produces the kernel, u-boot and module bytes *is* a package
/// of that root. What the root resolved to therefore shapes the output. Deriving the
/// key from the function that chooses the directory name is what stops a claim and a tree
/// from disagreeing.
///
/// `target` is part of the name through the toolchain package
/// (`crossbuild-essential-<target>`), so two targets never share a key any more than
/// they share a root.
///
/// No interpreter segment, for the same reason [`packaging_identity`] has none. A cross
/// root is host-arch, so `qemu-user` is never in the path. That it is *derived* rather
/// than probed is what lets `why-rebuild` ask the artifact store this question offline.
/// No root is provisioned and none has to be. It is also what backs it with a
/// sha256-pinned package manifest instead of a `--version` line.
pub fn cross_identity(
    arch: &str,
    target: &'static str,
    archive: &crate::bootstrap::Archive,
) -> String {
    crate::sandbox::base_root_name(SandboxRole::Cross { target }, arch, archive)
}

/// Compose a [`BuildEnv::packaging_id`] from the packaging root's architecture and
/// the build's archive.
///
/// It is the root's key ([`packaging_root_name`](crate::sandbox::packaging_root_name)).
/// Its digest already covers the archive, the package set and the recipe version, and its
/// prefix contains the arch and suite. Deriving the signature input from the same
/// function that chooses the directory name is what keeps the two from disagreeing. A
/// claim keyed on one while the tree is provisioned under the other is exactly the
/// failure the tree name's own digest exists to prevent.
///
/// No interpreter segment, unlike [`sandbox_identity`]. The packaging root is host-arch,
/// so `qemu-user` is never in the path.
///
/// Takes the pieces rather than a [`PackagingSandbox`], because `why-rebuild` asks the
/// artifact store this question offline, with no root provisioned and none to provision.
pub fn packaging_identity(arch: &str, archive: &crate::bootstrap::Archive) -> String {
    crate::sandbox::packaging_root_name(arch, archive)
}

impl BuildEnv {
    /// Resolved job count: the configured value or the host's available
    /// parallelism (falling back to 1). Public because the provenance manifest
    /// records the number the build actually ran at, which is only knowable here
    /// when [`jobs`](Self::jobs) is `None`.
    pub fn jobs(&self) -> usize {
        self.jobs.unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
        })
    }

    /// The environment that tells a `make` which cross compiler to use.
    pub fn cross_env(&self) -> Vec<(String, String)> {
        cross_env(self.cross_compile.as_deref())
    }

    /// Fold what every cross-compiled output depends on besides its own inputs: whether
    /// the compile is cross, and the identity of the root the compiler is a package of.
    fn fold_cross(&self, b: &mut SignatureBuilder) {
        b.fold_scalar("cross", self.cross_compile.as_deref().unwrap_or(""))
            .fold_scalar("toolchain", &self.toolchain_id);
    }
}

/// `CROSS_COMPILE` as a one-entry environment, or empty where the cross root is already
/// the target's architecture and the compile is native.
///
/// A `Vec` rather than an `Option` because every caller concatenates it onto the
/// invocation's own variables, and an empty list concatenates without a branch.
pub(crate) fn cross_env(prefix: Option<&str>) -> Vec<(String, String)> {
    prefix
        .map(|prefix| ("CROSS_COMPILE".to_string(), prefix.to_string()))
        .into_iter()
        .collect()
}

/// The two cache keys of one compile node, computed together.
///
/// Each stage module has a `keys` function that returns this. The stage builds and
/// stores under it and [`plan`](crate::plan) predicts from it. What a build does and what
/// `why-rebuild` says it will do are therefore one value.
#[derive(Debug, Clone)]
pub struct Keys {
    /// The Tier-1 manifest, stamped beside the fetched and patched source tree.
    pub tree: SignatureManifest,
    /// The Tier-2 manifest the artifact store has the node's outputs under. It folds
    /// `tree`, then everything else that affects the produced bytes.
    pub output: SignatureManifest,
}

/// The lock's kernel pin, or a typed error if this build compiles no kernel.
///
/// A lock omits a pin exactly when the build has no such dependency — a
/// distro-package kernel is installed from the mirror, so there is no commit to
/// pin — and the CLI schedules the compile nodes from the *resolved build*, which
/// agrees. So a stage reaching here with no pin means the lock and the config have
/// drifted apart (a lock written before the kernel's flavor changed), and re-running
/// `update` is the fix. These accessors are where that mismatch is reported, once,
/// instead of every field access having to cope with an absence that should not
/// happen.
pub(crate) fn kernel_pin(lock: &Lock) -> Result<&boot2deb_core::lock::KernelPin, EngineError> {
    lock.kernel.as_ref().ok_or(EngineError::MissingPin {
        what: "kernel",
        stage: "kernel",
    })
}

/// The lock's u-boot pin, or a typed error if this build's boot method compiles none.
pub(crate) fn uboot_pin(lock: &Lock) -> Result<&boot2deb_core::lock::UbootPin, EngineError> {
    lock.uboot.as_ref().ok_or(EngineError::MissingPin {
        what: "uboot",
        stage: "uboot",
    })
}

/// The suite of the image `stage` builds packages for.
///
/// # Errors
///
/// [`EngineError::MissingPin`] for a lock with no `[rootfs]` table. Only an image has the
/// packages a caller builds, and an image's lock pins its suite, so the lock and the
/// config have drifted apart.
pub(crate) fn image_suite<'a>(lock: &'a Lock, stage: &'static str) -> Result<&'a str, EngineError> {
    match &lock.rootfs {
        Some(rootfs) => Ok(&rootfs.suite),
        None => Err(EngineError::MissingPin {
            what: "rootfs",
            stage,
        }),
    }
}

/// Set up the build root a stage compiles in. It is the sandbox's base with the packages
/// `spec` declares layered over it, and its commands see the host paths in `binds`.
///
/// Every stage gets its root here, on the first command it has to run, so a stage whose
/// outputs are all cached provisions nothing.
///
/// The binds are made absolute. A bind is established inside the root at its own path,
/// and a cage has no working directory to resolve a relative one against. The default
/// `--root .` makes config-tree paths relative.
pub fn stage_root(
    sandbox: &dyn BuildSandbox,
    spec: &BuildRootSpec,
    binds: &[PathBuf],
    step: &Step,
) -> Result<CompileRoot, EngineError> {
    let root = sandbox.build_root(spec, step)?;
    let binds = binds
        .iter()
        .map(|path| std::path::absolute(path).map_err(|s| EngineError::io(path, s)))
        .collect::<Result<_, _>>()?;
    Ok(CompileRoot { root, binds })
}

/// `make` in `tree` with `jobs` parallel jobs, ready for its variables and targets.
pub(crate) fn make_argv(tree: &Path, jobs: usize) -> Vec<String> {
    vec![
        "make".to_string(),
        "-C".to_string(),
        tree.display().to_string(),
        format!("-j{jobs}"),
    ]
}

/// Run one command inside a provisioned build root, with `work` as its working directory.
///
/// The compile counterpart of [`run`], and the choke point every compile and every
/// target-arch packaging command goes through. It exists as a named function rather than
/// as a [`SandboxRun`] built in each stage so the stages cannot drift in what a
/// compile is: the same root, the same cage profile, the same isolated network, and the
/// same rule that a host path is visible inside at its own absolute path — which is what
/// lets `make` write its output back beside the source tree on the host.
///
/// `probe` is where the lookup probe appends what the command searched for and did not
/// find ([`SandboxRun::probe`]), for the stages that are instrumented.
///
/// Nothing normalizes the environment here, unlike [`run`], because there is nothing to
/// normalize: the cage composes the command's environment from
/// [`SANDBOX_ENV`](crate::sandbox) alone, so a variable exported in the build user's
/// shell cannot reach a compile in the first place. `env` is exactly what the stage
/// declares.
pub(crate) fn run_in_root(
    cr: &CompileRoot,
    work: &Path,
    argv: &[String],
    env: &[(String, String)],
    context: &str,
    probe: Option<&Path>,
    step: &Step,
) -> Result<(), EngineError> {
    cr.root.run(
        &SandboxRun {
            work,
            binds: &cr.binds,
            env,
            argv,
            context,
            probe,
        },
        step,
    )
}

/// Run `command` to completion, relaying every stdout/stderr line to `step` as a
/// [`Event::Log`](crate::event::Event) as it is produced, and mapping a non-zero
/// exit to [`EngineError::CommandFailed`] (with a tail of stderr for context).
///
/// stdout and stderr are read on separate threads, so a chatty stage cannot
/// deadlock on a full pipe. The sink is only touched on the calling thread, so it
/// need not be `Send`. `tool` is the program's name for errors (`make`, `git`), and
/// `context` describes the invocation.
///
/// This is the single host-side command choke point. What still comes through it is
/// the *git* work, the clone and the `git am` of a patch series, plus `tar` on the
/// image path. Every compile runs in a provisioned root instead, and does not pass
/// through here at all.
///
/// It normalizes the determinism-relevant environment. `TZ=UTC` and `LC_ALL=C.UTF-8`
/// match the sandbox's built-from-scratch `SANDBOX_ENV` discipline, so a host's
/// timezone and locale cannot leak into packaged output.
///
/// The kbuild-honored flag variables (`KCFLAGS`/`KAFLAGS`/`KCPPFLAGS`) plus
/// `MAKEFLAGS`/`GNUMAKEFLAGS` are removed. A flag exported in the host shell therefore
/// cannot silently shape the kernel/u-boot bytes a lock-keyed cache entry claims to
/// reproduce. A full `env_clear` is unsafe on the host, since it would drop the
/// `PATH`/`HOME` the tools need. The caller's own env (e.g. `SOURCE_DATE_EPOCH`) is
/// already set and preserved.
///
/// **stdin is `/dev/null`.** A build is non-interactive by construction. A tool that
/// decides to ask a question must fail or take its default. It must not block forever
/// on a terminal that need not even be attached. The live example is kbuild's `conf`,
/// dropping into `oldaskconfig` on an out-of-date `.config`.
pub fn run(
    mut command: Command,
    tool: &str,
    context: &str,
    step: &Step,
) -> Result<(), EngineError> {
    command.env("TZ", "UTC").env("LC_ALL", "C.UTF-8");
    for flag_var in [
        "KCFLAGS",
        "KAFLAGS",
        "KCPPFLAGS",
        "MAKEFLAGS",
        "GNUMAKEFLAGS",
    ] {
        command.env_remove(flag_var);
    }
    command.stdin(Stdio::null());
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|source| EngineError::CommandSpawn {
            command: tool.to_string(),
            context: context.to_string(),
            source,
        })?;
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");

    let (tx, rx) = mpsc::channel::<(Stream, String)>();
    let mut stderr_tail: VecDeque<String> = VecDeque::with_capacity(STDERR_TAIL);
    // Reader threads own their sender and drop it at EOF; when both are gone the
    // channel closes and the receive loop below ends.
    std::thread::scope(|scope| {
        let tx_out = tx.clone();
        scope.spawn(move || forward(stdout, Stream::Stdout, tx_out));
        scope.spawn(move || forward(stderr, Stream::Stderr, tx));
        for (stream, line) in rx {
            if stream == Stream::Stderr {
                if stderr_tail.len() == STDERR_TAIL {
                    stderr_tail.pop_front();
                }
                stderr_tail.push_back(line.clone());
            }
            step.relay(stream, line);
        }
    });

    let status = child.wait().map_err(|source| EngineError::CommandSpawn {
        command: tool.to_string(),
        context: format!("waiting for {context}"),
        source,
    })?;
    if status.success() {
        Ok(())
    } else {
        Err(EngineError::CommandFailed {
            command: tool.to_string(),
            context: context.to_string(),
            status: status.code(),
            stderr: stderr_tail.into_iter().collect::<Vec<_>>().join("\n"),
        })
    }
}

/// Read `reader` line by line, sending each line (newline stripped) on `tx`.
/// Stops on EOF, read error, or a closed channel.
///
/// Reads raw bytes and decodes with [`String::from_utf8_lossy`] rather than
/// `BufRead::lines` (which yields an error and *ends the stream* on the first
/// non-UTF-8 byte): a build tool that prints a stray non-UTF-8 byte must not sever
/// the reader thread and starve the child of its pipe.
fn forward<R: Read>(reader: R, stream: Stream, tx: Sender<(Stream, String)>) {
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break, // EOF
            Ok(_) => {
                // Strip the trailing newline (and a CR before it, if any).
                while matches!(buf.last(), Some(b'\n' | b'\r')) {
                    buf.pop();
                }
                let line = String::from_utf8_lossy(&buf).into_owned();
                if tx.send((stream, line)).is_err() {
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

/// Reject a config-derived `make` target (a defconfig name) that GNU make would
/// read as something other than a target: a leading `-` is parsed as an option,
/// and an embedded `=` is a variable assignment (`CC=<cmd>` injects an arbitrary
/// tool). Legitimate defconfig targets are bare identifiers, so both shapes are
/// refused before the value is passed to `make`; call sites additionally pass the target
/// after `--` so make cannot reinterpret it. Pure, so it is unit-testable.
pub(crate) fn reject_unsafe_make_target(
    what: &'static str,
    value: &str,
) -> Result<(), EngineError> {
    if value.starts_with('-') || value.contains('=') {
        Err(EngineError::UnsafeMakeTarget {
            what,
            value: value.to_string(),
        })
    } else {
        Ok(())
    }
}

/// The `patches` checkout a build reads its series from.
///
/// One checkout serves every tree of the build, because the lock pins the repository once.
/// Which series a tree gets is the lock's to say ([`PatchSource::of`]).
#[derive(Debug, Clone, Copy)]
pub struct PatchCheckout<'a> {
    /// The checkout's root.
    pub root: &'a Path,
    /// The checkout was chosen with `--patches-path` for co-development. Its working tree
    /// is then applied as it is, with a warning where that is not what the lock pins.
    pub dev: bool,
}

/// The patches of one tree: the series the lock records for it, and where to read them.
#[derive(Debug, Clone, Copy)]
pub struct PatchSource<'a> {
    /// The checkout the series are read from.
    pub checkout: PatchCheckout<'a>,
    /// The commit of the `patches` repository the lock pins.
    pub commit: &'a str,
    /// The source whose tree or trees they patch.
    pub kind: &'a PinKind,
    /// The series, and the digest of the patches they come to.
    pub applied: &'a AppliedSeries,
    /// The version the series select their patches by ([`Lock::series_version`]).
    pub version: &'a str,
}

impl<'a> PatchSource<'a> {
    /// The patches `lock` records for `kind`, read from `checkout`. `None` for a source
    /// that applies none.
    ///
    /// # Errors
    ///
    /// [`EngineError::NoPatchesCheckout`] for a source that applies a series in a build
    /// that has no checkout.
    pub fn of(
        lock: &'a Lock,
        kind: &'a PinKind,
        checkout: Option<PatchCheckout<'a>>,
    ) -> Result<Option<Self>, EngineError> {
        let Some(applied) = lock.applied(kind) else {
            return Ok(None);
        };
        let (Some(checkout), Some(pin)) = (checkout, &lock.patches) else {
            return Err(EngineError::NoPatchesCheckout { kind: kind.clone() });
        };
        Ok(Some(PatchSource {
            checkout,
            commit: &pin.commit,
            kind,
            applied,
            version: lock.series_version(kind).unwrap_or_default(),
        }))
    }

    /// Whether the checkout's patches are the ones the lock records, by their digest.
    ///
    /// Its commit is not compared. A checkout at another commit that has the same patches
    /// for this source makes the same tree.
    ///
    /// # Errors
    ///
    /// [`series_digest`](patches::series_digest)'s, for a series that is not in the
    /// checkout among others.
    pub(crate) fn matches_lock(&self) -> Result<bool, EngineError> {
        let (root, scopes) = (self.checkout.root, self.kind.patch_scopes());
        let found = patches::series_digest(root, &self.applied.series, scopes, self.version)?;
        Ok(found == self.applied.sha256)
    }

    /// Refuse a checkout that has uncommitted changes, or whose patches are not the ones
    /// the lock records.
    ///
    /// A co-development checkout passes whatever it contains. It is reported where its
    /// patches differ from the lock's.
    fn verify(&self, step: &Step) -> Result<(), EngineError> {
        let PatchCheckout { root, dev } = self.checkout;
        if dev {
            if !self.matches_lock()? {
                step.emit(
                    Stream::Stderr,
                    crate::event::LogOrigin::Stage,
                    format!(
                        "warning: the patches of {} in {} are not the ones the lock records. \
                         The working tree's are applied (--patches-path)",
                        self.kind,
                        root.display(),
                    ),
                );
            }
            return Ok(());
        }
        let head = git::rev_parse_head(root)?;
        if !git::is_clean(root)? {
            return Err(EngineError::PatchesWorktreeDirty {
                root: root.display().to_string(),
                commit: head,
            });
        }
        // At another commit a series can be missing or not load, which is one way for the
        // patches to differ. At the pinned one it is an error of its own.
        let at_pin = head == self.commit;
        match self.matches_lock() {
            Ok(true) => Ok(()),
            Err(e) if at_pin => Err(e),
            _ => Err(EngineError::PatchesMismatch {
                of: format!("{} ({})", self.kind, self.applied.series.join(", ")),
                root: root.display().to_string(),
                expected: self.commit.to_string(),
                relation: (!at_pin).then(|| git::pin_relation(root, self.commit, &head)),
                actual: head,
            }),
        }
    }
}

/// The checkout a co-development build reads its patches from, or `None` for one that
/// applies the pinned series or none. It is what a stage's `keys` take, since only then
/// do the files on disk rather than the lock's digest identify the patches.
pub(crate) fn dev_patches<'a>(patches: Option<PatchCheckout<'a>>) -> Option<&'a Path> {
    patches.filter(|p| p.dev).map(|p| p.root)
}

/// The inputs for [`apply_series_scope`]: an already-checked-out `tree`, and which
/// patches to apply to it.
pub(crate) struct ApplyScope<'a> {
    /// The source tree to apply the series onto, in place. The caller has already
    /// checked it out at the locked commit and must have it clean.
    pub tree: &'a Path,
    /// The series to apply, or `None` for a tree the lock records no patches for.
    pub patches: Option<PatchSource<'a>>,
    /// Which of the series' lists is this tree's.
    pub scope: Scope,
    /// Message label for the patched tree (e.g. `"kernel @ v7.1.1"`).
    pub target: &'a str,
}

/// Apply the locked series' patches for `scope` to an already-checked-out `tree`, in
/// place, leaving the fully-patched source the build compiles.
///
/// Every stage patches its tree here, once [`PatchSource::verify`] has passed the
/// checkout. The composition is
/// [`SeriesSet::compose`], so a series whose declared range does not cover the scope's
/// version refuses the build before the tree is touched.
///
/// A tree that applies no series (`spec.patches` is `None`) reads no `patches` checkout,
/// so a fully-upstream board builds with the `patches` repo absent entirely.
///
/// A failure leaves the tree half patched. [`reuse_or_refresh_tree`] removes it.
pub(crate) fn apply_series_scope(spec: &ApplyScope, step: &Step) -> Result<(), EngineError> {
    let Some(patches) = spec.patches else {
        step.log(format!("{}: no patch series to apply", spec.target));
        return Ok(());
    };
    patches.verify(step)?;
    let root = patches.checkout.root;
    let set = SeriesSet::load(root, &patches.applied.series)?;
    let labels = set.compose(spec.scope, patches.version)?;
    let n = patches::apply_tree(root, &labels, spec.tree, spec.scope.as_str(), spec.target)?;
    step.log(format!(
        "{}: applied {n} {} patch(es) ({})",
        spec.target,
        spec.scope.as_str(),
        patches.applied.series.join(", ")
    ));
    Ok(())
}

/// The restored path for `role` in an [`artstore`](crate::artstore) restore result,
/// or `None` if the entry did not contain that role (a foreign/older layout — the
/// caller then falls through to a rebuild rather than trusting a partial restore).
pub(crate) fn role_path(restored: &[(String, PathBuf)], role: &str) -> Option<PathBuf> {
    restored
        .iter()
        .find(|(r, _)| r == role)
        .map(|(_, p)| p.clone())
}

/// The files of `node`'s cache entry under `sig`, copied into `dest`, in `roles` order.
///
/// `None` with the store off, on a miss, and for an entry without **every** role in
/// `roles`. The caller then makes the outputs itself.
pub(crate) fn restore_entry(
    store_root: Option<&Path>,
    node: &str,
    sig: &Signature,
    dest: &Path,
    roles: &[&str],
) -> Result<Option<Vec<PathBuf>>, EngineError> {
    let Some(root) = store_root else {
        return Ok(None);
    };
    let store = crate::artstore::ArtifactStore::open(root)?;
    let Some(files) = store.restore(node, sig.as_str(), dest)? else {
        return Ok(None);
    };
    Ok(roles.iter().map(|role| role_path(&files, role)).collect())
}

/// Tier-2 early exit shared by the compile stages: [`restore_entry`] into `out_dir`, and
/// the step's record that it restored rather than compiled.
///
/// One implementation for every stage keeps the restore semantics provably
/// identical (all-roles-or-nothing, same log shape); per-stage copies of this
/// block are how stage behavior drifts.
pub(crate) fn restore_stage_outputs(
    store_root: Option<&Path>,
    node: &str,
    sig: &Signature,
    out_dir: &Path,
    roles: &[&str],
    step: &Step,
) -> Result<Option<Vec<PathBuf>>, EngineError> {
    let Some(paths) = restore_entry(store_root, node, sig, out_dir, roles)? else {
        return Ok(None);
    };
    // This node came back whole, so the step did not compile it: recorded here rather
    // than at each caller, which is what keeps the claim identical across the stages.
    // Its counterpart in [`store_stage_outputs`] records the other half.
    step.restored();
    step.log(format!(
        "restored {node} outputs from the artifact cache (signature {})",
        sig.short()
    ));
    Ok(Some(paths))
}

/// Tier-2 store side of [`restore_stage_outputs`]: put `node`'s built outputs
/// under signature `sig` so a later build restores instead of recompiling. A
/// disabled store (`None`) is a no-op.
///
/// Reaching here means this run produced `files`, so this is also where the step
/// records [`Step::compiled`] — the symmetric half of the [`Step::restored`] that
/// [`restore_stage_outputs`] records on a hit. A multi-node stage that restores one
/// node and builds another therefore reports [`StepOutcome::Mixed`](crate::event::StepOutcome::Mixed)
/// on its own, without each stage having to remember to say so.
///
/// A disabled store returns before that call, which cannot understate the outcome:
/// [`Step::restored`] is reachable only through the store, so with no store nothing
/// is ever restored and the step reports
/// [`Built`](crate::event::StepOutcome::Built) either way.
pub(crate) fn store_stage_outputs(
    store_root: Option<&Path>,
    node: &str,
    sig: &Signature,
    files: &[(&str, &Path)],
    step: &Step,
) -> Result<(), EngineError> {
    let Some(root) = store_root else {
        return Ok(());
    };
    let store = crate::artstore::ArtifactStore::open(root)?;
    store.put(node, sig.as_str(), files)?;
    step.compiled();
    step.log(format!("stored {node} outputs to the artifact cache"));
    Ok(())
}

/// Tier-1 gate shared by the compile stages: keep the source tree at `tree` only when it
/// is stamped with `man`'s signature. Otherwise bring it to its new inputs and stamp it.
/// Returns `true` when the tree was reused — a stage whose configure step must
/// clean a previously-built tree keys on it.
///
/// `fetch` leaves the pinned source in `tree`, and `apply` puts the build's patches on it.
/// `fetch` finds a stale tree where it is, since [`place_tree`](crate::srcfetch) resets one
/// that has the pinned commit in seconds. That is the ordinary case after a change to a
/// patch series. A `fetch` that cannot start from what is there removes it first.
///
/// **A tree is stamped or absent, never half made.** The stamp goes before the tree it
/// describes is touched, and a failed `fetch` or `apply` takes the tree with it. So neither an
/// interrupted run nor a failing patch can leave a tree beside a stamp that is not its
/// own, and no stage or fetcher cleans up after itself.
///
/// A lock or patch bump changes the signature, so a stale tree is refreshed
/// rather than silently reused; the compile steps re-run regardless, so the
/// signature covers only the tree-shaping fetch/patch inputs.
pub(crate) fn reuse_or_refresh_tree(
    tree: &Path,
    man: &SignatureManifest,
    what: &str,
    step: &Step,
    fetch: impl FnOnce() -> Result<(), EngineError>,
    apply: impl FnOnce() -> Result<(), EngineError>,
) -> Result<bool, EngineError> {
    if crate::signature::is_fresh(tree, man) {
        step.log(format!(
            "reusing {what} tree at {} (signature {})",
            tree.display(),
            man.signature().short()
        ));
        return Ok(true);
    }
    if tree.exists() {
        step.log(format!(
            "{what} tree at {} is stale (inputs changed) — refreshing",
            tree.display()
        ));
    }
    crate::signature::remove_manifest(tree)?;
    if let Err(e) = fetch().and_then(|()| apply()) {
        // The cause is what the caller needs. A tree this cannot remove is unstamped,
        // so the next run refreshes it.
        let _ = remove_tree(tree);
        return Err(e);
    }
    crate::signature::write_manifest(tree, man)?;
    Ok(false)
}

/// A directory that exists for one step of a stage and is removed when the step is over,
/// including on the `?` of a step that fails partway through it.
pub(crate) struct ScratchDir(PathBuf);

impl ScratchDir {
    /// `path`, emptied of what an interrupted run left there. The step creates it.
    pub(crate) fn new(path: PathBuf) -> Result<Self, EngineError> {
        remove_tree(&path)?;
        Ok(ScratchDir(path))
    }

    /// Where it is.
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Remove the directory tree at `path`, where an absent one is already removed.
pub(crate) fn remove_tree(path: &Path) -> Result<(), EngineError> {
    match std::fs::remove_dir_all(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(EngineError::io(path, e)),
        _ => Ok(()),
    }
}

/// Reset a reused git tree to the source it was stamped as: its `HEAD`, which contains
/// the patch series, with every file a build added removed, ignored ones included.
///
/// For a stage whose build writes into its own source tree and whose patches are
/// commits. A build after this one starts from the bytes a fresh fetch would give it, so
/// a configuration or an object file of an earlier build cannot reach the output.
pub(crate) fn restore_pristine_tree(
    tree: &Path,
    what: &str,
    step: &Step,
) -> Result<(), EngineError> {
    step.log(format!(
        "{what}: removing the previous build's files from the tree"
    ));
    git::reset_hard(tree, "HEAD")?;
    git::clean_untracked(tree)
}

/// The lowercase-hex sha256 of a file's contents, for folding an in-repo input
/// (a kconfig fragment) directly into an output signature — git does not
/// pin these for us, so their bytes are hashed.
pub(crate) fn file_fingerprint(path: &Path) -> Result<String, EngineError> {
    crate::blobs::sha256_file(path).map(|(_, sha256)| sha256)
}

/// Fold what `kind`'s tree is patched with into its Tier-1 signature, as one scalar.
///
/// It is the digest the lock records for the tree ([`AppliedSeries::sha256`]), or `none`
/// for a tree that applies no series. The digest covers what the patches are, so neither
/// the `patches` commit nor the version that selected them is folded beside it. A commit
/// that changes no patch of this tree leaves its key alone.
///
/// `dev` is the checkout of a co-development build ([`dev_patches`]). The files on disk
/// are then what gets applied, so the digest is computed from them, by the same function.
///
/// # Errors
///
/// Those of [`series_digest`](patches::series_digest), for a co-development build.
pub(crate) fn fold_patches(
    b: &mut SignatureBuilder,
    lock: &Lock,
    kind: &PinKind,
    dev: Option<&Path>,
) -> Result<(), EngineError> {
    let digest = match (lock.applied(kind), dev) {
        (None, _) => "none".to_string(),
        (Some(applied), None) => applied.sha256.clone(),
        (Some(applied), Some(root)) => {
            let version = lock.series_version(kind).unwrap_or_default();
            patches::series_digest(root, &applied.series, kind.patch_scopes(), version)?
        }
    };
    b.fold_scalar("patches", &digest);
    Ok(())
}

/// The `Maintainer` of every `.deb` this build writes the control text of, and of the
/// packages the kernel's own scripts write.
pub(crate) const DEB_MAINTAINER: &str = "boot2deb <boot2deb@localhost>";

/// Copy `src` into `out_dir` (created if needed) under its own name, returning the
/// destination path. Used to stage a built artifact out of a scratch tree.
///
/// See [`stage_artifact_as`] for the publish's atomicity contract, and for the case
/// where the published name is not the source's.
fn stage_artifact(out_dir: &Path, src: &Path) -> Result<PathBuf, EngineError> {
    stage_artifact_as(out_dir, src, &crate::publish::file_name(src))
}

/// Copy `src` into `out_dir` (created if needed) as `file_name`, returning the
/// destination path.
///
/// The published name is separate from the source's because the two serve different
/// purposes: a build tree calls a file by what it *is* (`idbloader.img`), while the
/// output dir calls it by the build point it belongs to
/// ([`BuildPoint::artifact_stem`](boot2deb_core::buildpoint::BuildPoint::artifact_stem)),
/// so several recipes can share one `--out-dir` without overwriting each other. The
/// same split lets the artifact cache store one copy under the canonical name and
/// serve it to every point whose signature matches.
///
/// The file is published whole ([`crate::publish::copy`]). An interrupted copy never leaves
/// a truncated `.deb` at a valid name. Such a file would overwrite a previously-staged good
/// artifact whose recorded digest then no longer matches it, and the stage that consumes
/// it would refuse it.
fn stage_artifact_as(out_dir: &Path, src: &Path, file_name: &str) -> Result<PathBuf, EngineError> {
    std::fs::create_dir_all(out_dir).map_err(|source| EngineError::io(out_dir, source))?;
    let dest = out_dir.join(file_name);
    crate::publish::copy(src, &dest)?;
    Ok(dest)
}

/// Set the unix mode of a single staged file/dir, so the host umask does not leak into
/// a `.deb`'s packaged metadata. The rootfs stage forces the same discipline on
/// its generated config.
pub(crate) fn set_mode(path: &Path, mode: u32) -> Result<(), EngineError> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .map_err(|s| EngineError::io(path, s))
}

/// The compressor the `.deb`s boot2deb archives *itself* are built with, stated rather
/// than inherited: the u-boot, kmod and ffmpeg packages through [`write_deb`], and the
/// kernel through its `KDEB_COMPRESS` (see [`kernel::kbuild_env`]).
///
/// `dpkg-deb`'s default compressor is a *distribution* choice, not a `dpkg` constant:
/// Debian's dpkg defaults to `xz`, Ubuntu-derived dpkg to `zstd`. Stating it is what
/// makes the archive's structure a property of this file rather than of whichever suite
/// supplies the `dpkg`, alongside the [`normalize_data_tree`] + `SOURCE_DATE_EPOCH` work
/// these packages do to be byte-identical. `xz` is also the compressor every dpkg since
/// 1.15.6 can read, so a stated `xz` is the portable choice as well as the reproducible
/// one.
///
/// **Not** every `.deb` in the image: the userspace and app packages are archived by
/// their own `dpkg-buildpackage` without these flags, so they take the build root's
/// default. That is a weaker guarantee but not a host-dependent one — the root is
/// provisioned from the build's pinned mirror list like any other input.
pub(crate) const DEB_COMPRESSOR: &str = "xz";
/// Compression level for [`DEB_COMPRESSOR`]. Stated for the same reason as the
/// compressor: it is a `dpkg-deb` default, and a default is a thing that can move.
const DEB_COMPRESS_LEVEL: &str = "6";

/// The `DEBIAN/control` of a package this build writes itself.
///
/// One writer for every such package, so they state their fields in one order and the
/// maintainer once.
pub(crate) struct ControlStanza<'a> {
    /// The package name.
    pub package: &'a str,
    /// The Debian version.
    pub version: &'a str,
    /// The archive section (`kernel`, `admin`, `video`).
    pub section: &'a str,
    /// The Debian architecture, or `all`.
    pub architecture: &'a str,
    /// The `Depends:` value, or `None` for a package that needs nothing.
    pub depends: Option<&'a str>,
    /// The one-line synopsis.
    pub synopsis: String,
    /// The extended description, one entry per line, without the space each line is
    /// indented by in the file.
    pub description: Vec<String>,
}

impl ControlStanza<'_> {
    /// The archive's file name, `<package>_<version>_<architecture>.deb`.
    pub(crate) fn file_name(&self) -> String {
        format!(
            "{}_{}_{}.deb",
            self.package, self.version, self.architecture
        )
    }

    /// The control file's text.
    pub(crate) fn text(&self) -> String {
        let depends = self
            .depends
            .map(|d| format!("Depends: {d}\n"))
            .unwrap_or_default();
        let description: String = self.description.iter().map(|l| format!(" {l}\n")).collect();
        format!(
            "Package: {}\n\
             Version: {}\n\
             Section: {}\n\
             Priority: optional\n\
             Architecture: {}\n\
             {depends}\
             Maintainer: {DEB_MAINTAINER}\n\
             Description: {}\n\
             {description}",
            self.package, self.version, self.section, self.architecture, self.synopsis,
        )
    }
}

/// The root a staged package tree is archived in.
#[derive(Clone, Copy)]
pub(crate) enum Archiver<'a> {
    /// The build's host-arch packaging root, for a tree staged on the host.
    Packaging(&'a PackagingSandbox),
    /// The target-arch build root the tree was compiled in.
    BuildRoot(&'a BuildRoot),
}

/// Write `control` and the maintainer `scripts` (name, text) into the staged package
/// tree `pkg_stage`, archive it, and return the `.deb`, which is written into `work`.
///
/// `work` is the directory that contains `pkg_stage`, and the one host path the run
/// sees. The payload's own modes are the caller's to set ([`normalize_data_tree`]). The
/// `DEBIAN` directory's are set here, so the host umask does not leak into it.
///
/// Everything that shapes the archive bytes beyond the staged content itself is fixed
/// here:
///
/// - **The tool.** `dpkg-deb` and its `liblzma` come from the `archiver`'s root, a
///   sha256-pinned package resolved from the build's own mirror list. The archiver is
///   therefore an input the lock describes rather than whatever the build host
///   installed.
/// - **Ownership.** The root maps the caller to uid 0, so the staged tree stats as
///   `root:root` inside and is archived with the ownership a `.deb` must have. No
///   `fakeroot`: there is nothing left to fake.
/// - **Time.** `epoch` (a locked commit's committer date) makes `dpkg-deb` clamp every
///   member's mtime to it, so the `.deb` contains the lock's timestamp rather than the
///   build clock. Passed as an environment variable because that is the only interface
///   `dpkg-deb` has for it.
/// - **The compression.** [`DEB_COMPRESSOR`] and [`DEB_COMPRESS_LEVEL`], stated rather
///   than left to the root's own default.
///
/// The kernel's packages do not come through here: `make bindeb-pkg` runs
/// `dpkg-buildpackage` inside the kernel tree.
pub(crate) fn write_deb(
    archiver: Archiver,
    work: &Path,
    pkg_stage: &Path,
    control: &ControlStanza,
    scripts: &[(&str, String)],
    epoch: u64,
    step: &Step,
) -> Result<PathBuf, EngineError> {
    write_control(pkg_stage, control, scripts)?;
    let deb_out = work.join(control.file_name());
    let argv = [
        "dpkg-deb",
        "--build",
        "-Z",
        DEB_COMPRESSOR,
        "-z",
        DEB_COMPRESS_LEVEL,
        &pkg_stage.to_string_lossy(),
        &deb_out.to_string_lossy(),
    ]
    .map(str::to_string);
    let run = SandboxRun {
        // The staged tree, which `dpkg-deb` never writes into.
        work: pkg_stage,
        binds: &[work.to_path_buf()],
        env: &[("SOURCE_DATE_EPOCH".to_string(), epoch.to_string())],
        argv: &argv,
        context: &format!("dpkg-deb --build {}", control.package),
        probe: None,
    };
    match archiver {
        Archiver::Packaging(root) => {
            // Which root archived it, on the line before it happens: the archiver is an
            // input to the output, so a build log that does not name it cannot answer
            // what produced the `.deb` it just published.
            step.log(format!("archiving in the {} root", root.describe()));
            root.run(&run, step)?;
        }
        Archiver::BuildRoot(root) => root.run(&run, step)?,
    }
    Ok(deb_out)
}

/// Write the `DEBIAN` directory of a staged package tree: the control file at `0644` and
/// each maintainer script at `0755`.
fn write_control(
    pkg_stage: &Path,
    control: &ControlStanza,
    scripts: &[(&str, String)],
) -> Result<(), EngineError> {
    let debian = pkg_stage.join("DEBIAN");
    std::fs::create_dir_all(&debian).map_err(|s| EngineError::io(&debian, s))?;
    set_mode(&debian, 0o755)?;
    let control = [("control", control.text(), 0o644)];
    let scripts = scripts
        .iter()
        .map(|(name, text)| (*name, text.clone(), 0o755));
    for (name, text, mode) in control.into_iter().chain(scripts) {
        let path = debian.join(name);
        std::fs::write(&path, text).map_err(|s| EngineError::io(&path, s))?;
        set_mode(&path, mode)?;
    }
    Ok(())
}

/// The environment of a `dpkg-buildpackage` run, followed by the stage's own `extra`
/// variables.
///
/// `noddebs` and `nocheck`, because nothing installs a debug-symbol package and a
/// target-arch test suite runs under emulation. Neither reaches an installed package:
/// `dh_strip` strips and links the binaries the same either way.
///
/// `jobs` is the build's parallelism and `epoch` the locked commit's date, which the
/// packages' members and changelog are stamped with.
pub(crate) fn dpkg_buildpackage_env(
    jobs: usize,
    epoch: u64,
    extra: impl IntoIterator<Item = (String, String)>,
) -> Vec<(String, String)> {
    let mut env = vec![
        (
            "DEB_BUILD_OPTIONS".to_string(),
            format!("{DEB_BUILD_OPTIONS} parallel={jobs}"),
        ),
        ("SOURCE_DATE_EPOCH".to_string(), epoch.to_string()),
    ];
    env.extend(extra);
    env
}

/// What every `dpkg-buildpackage` run leaves out ([`dpkg_buildpackage_env`]).
const DEB_BUILD_OPTIONS: &str = "noddebs nocheck";

/// The `debian/changelog` entry a package built from a git pin is versioned by, dated at
/// `epoch` and followed by a newline. `what` is the pin as `<name> <ref> (<commit>)`,
/// with anything else the entry says after it.
pub(crate) fn changelog_entry(source: &str, version: &str, what: &str, epoch: u64) -> String {
    format!(
        "{source} ({version}) unstable; urgency=medium\n\n  \
         * Built by boot2deb from {what}.\n\n -- {DEB_MAINTAINER}  {}\n",
        boot2deb_core::datetime::format_rfc2822(epoch)
    )
}

/// The umask every boot2deb build runs under, declared rather than inherited.
///
/// The umask is the one build-host setting no environment variable covers. It is a
/// process attribute, so it passes through `base_env(false)`, through the cage, and
/// into every `mkdir` a build makes. Left inherited it affects the image.
///
/// `mkdir -p` asks for `0777`, so a `002` umask (the Ubuntu/Pop!_OS default) creates
/// `0775` directories. That is how a `make install` staging tree comes to ship
/// group-writable directories inside a `.deb`. It is also how `dpkg`'s own state files
/// come to be group-writable in the rootfs. `022` is Debian's default and the mode every
/// such directory is meant to have.
///
/// This covers modes created *during* the build.
/// [`normalize_staged`](crate::rootfs) covers the other half, modes that
/// already exist on disk. A git checkout materializes an overlay tree at the
/// developer's umask before boot2deb runs at all. Neither subsumes the other.
///
/// Called once from the CLI entry point. It mutates process-global state, so it
/// belongs at the top of a program. A library call is the wrong place, since a caller
/// with its own threads did not ask to be reconfigured.
pub fn declare_umask() {
    rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o022));
}

/// Normalize every mode in a staged package tree so the host umask does not leak into
/// the `.deb` payload: each directory to `0755`, each file to `0644`, symlinks
/// left alone. Valid **only for data-only packages** (no executables or maintainer
/// scripts) — the u-boot deb ships payload blobs plus config text, so a uniform data
/// mode is correct and makes the packaged tree byte-identical regardless of the build
/// host's umask (a package with executables would need per-file modes and must not use
/// this).
pub(crate) fn normalize_data_tree(root: &Path) -> Result<(), EngineError> {
    let meta = std::fs::symlink_metadata(root).map_err(|s| EngineError::io(root, s))?;
    if meta.file_type().is_symlink() {
        return Ok(());
    }
    if meta.is_dir() {
        set_mode(root, 0o755)?;
        let mut children: Vec<PathBuf> = std::fs::read_dir(root)
            .map_err(|s| EngineError::io(root, s))?
            .map(|e| e.map(|e| e.path()).map_err(|s| EngineError::io(root, s)))
            .collect::<Result<_, _>>()?;
        // Deterministic recursion order (cosmetic; modes are order-independent).
        children.sort();
        for child in children {
            normalize_data_tree(&child)?;
        }
    } else {
        set_mode(root, 0o644)?;
    }
    Ok(())
}

/// The entry among `names` with the highest version, of those whose file name starts with
/// `prefix` and ends with `.deb`. Pure, so the artifact selection is testable without a
/// build.
///
/// The version is the file name's own (`<name>_<version>_<arch>.deb`), ordered as dpkg
/// orders it. The names it chooses among have **one** version per prefix: a stage
/// directory, which [`purge_stage_debs`] clears of the prefix before the compile writes
/// into it, or the packages one stage published. Two packages of one version differ by a
/// suffix (`linux-image-<release>` and its `-dbg`), and the one without it wins, since
/// `_` sorts after `-`.
fn pick_deb(names: &[String], prefix: &str) -> Option<String> {
    let version = |name: &str| name.split('_').nth(1).unwrap_or_default().to_string();
    names
        .iter()
        .filter(|n| n.starts_with(prefix) && n.ends_with(".deb"))
        .max_by(|a, b| {
            boot2deb_core::debdep::compare_versions(&version(a), &version(b)).then_with(|| a.cmp(b))
        })
        .cloned()
}

/// `.deb` file names directly under `dir` (non-recursive), sorted, for artifact
/// selection with [`pick_deb`].
///
/// Sorted so the enumeration order does not depend on the filesystem's `read_dir`
/// order — the downstream selection ([`pick_deb`]) and dependency install order are
/// stable rather than host-dependent.
fn deb_names(dir: &Path) -> Result<Vec<String>, EngineError> {
    let mut names = Vec::new();
    let entries = std::fs::read_dir(dir).map_err(|source| EngineError::io(dir, source))?;
    for entry in entries.flatten() {
        if let Some(name) = entry.file_name().to_str() {
            if name.ends_with(".deb") {
                names.push(name.to_string());
            }
        }
    }
    names.sort();
    Ok(names)
}

/// Remove every `.deb` under `dir` whose name starts with one of `prefixes`.
///
/// The stale-output sweep every stage runs over a directory it later *scans* for
/// `.deb`s: [`pick_deb`] picks the highest version and `select_debs` copies every
/// match among whatever is present, so a leftover from a build at different pins
/// (e.g. a higher-versioned kernel before a repin down) must be removed before
/// fresh outputs land, or it can be selected and shipped in place of them.
/// Prefix-scoped so one stage's sweep cannot touch another stage's
/// artifacts in a shared directory. An absent `dir` is a no-op.
pub(crate) fn purge_stage_debs(dir: &Path, prefixes: &[&str]) -> Result<(), EngineError> {
    if !dir.exists() {
        return Ok(());
    }
    for name in deb_names(dir)? {
        if prefixes.iter().any(|p| name.starts_with(p)) {
            let path = dir.join(&name);
            std::fs::remove_file(&path).map_err(|s| EngineError::io(&path, s))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{Event, StepOutcome};
    use crate::test_support::null_step;
    use crate::testrepo::TestRepo;
    use std::cell::RefCell;

    #[test]
    fn run_normalizes_timezone_and_locale() {
        // Every host-side command runs with a pinned TZ/LC_ALL so the host's does not
        // leak into packaged output.
        let log = RefCell::new(Vec::new());
        let sink = |e: Event| log.borrow_mut().push(e);
        let step = Step::start(&sink, "t");
        let mut cmd = Command::new("sh");
        // Deliberately set a bogus host value to prove run() overrides it.
        cmd.args(["-c", "printf 'TZ=%s LC_ALL=%s\\n' \"$TZ\" \"$LC_ALL\""])
            .env("TZ", "America/New_York");
        run(cmd, "sh", "env probe", &step).unwrap();
        let logged: String = log
            .borrow()
            .iter()
            .filter_map(|e| match e {
                Event::Log { line, .. } => Some(line.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(logged.contains("TZ=UTC LC_ALL=C.UTF-8"), "got: {logged}");
    }

    #[test]
    fn run_streams_stdout_and_stderr_lines() {
        let log = RefCell::new(Vec::new());
        let sink = |e: Event| log.borrow_mut().push(e);
        let step = Step::start(&sink, "t");
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo out1; echo err1 >&2; echo out2"]);
        run(cmd, "sh", "echo test", &step).unwrap();

        let lines: Vec<(Stream, String)> = log
            .borrow()
            .iter()
            .filter_map(|e| match e {
                Event::Log { stream, line, .. } => Some((*stream, line.clone())),
                _ => None,
            })
            .collect();
        // All three lines arrive; stdout ordering is preserved among themselves.
        assert!(lines.contains(&(Stream::Stdout, "out1".into())));
        assert!(lines.contains(&(Stream::Stdout, "out2".into())));
        assert!(lines.contains(&(Stream::Stderr, "err1".into())));
        let stdout_only: Vec<_> = lines
            .iter()
            .filter(|(s, _)| *s == Stream::Stdout)
            .map(|(_, l)| l.clone())
            .collect();
        assert_eq!(stdout_only, vec!["out1", "out2"]);
    }

    #[test]
    fn run_maps_nonzero_exit_to_command_failed_with_stderr_tail() {
        let step = null_step();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo boom >&2; exit 3"]);
        let err = run(cmd, "sh", "failing", &step).unwrap_err();
        match err {
            EngineError::CommandFailed { status, stderr, .. } => {
                assert_eq!(status, Some(3));
                assert!(stderr.contains("boom"));
            }
            other => panic!("expected CommandFailed, got {other:?}"),
        }
    }

    #[test]
    fn deb_names_returns_sorted_names() {
        let tmp = tempfile::tempdir().unwrap();
        for n in ["c.deb", "a.deb", "b.deb", "notes.txt"] {
            std::fs::write(tmp.path().join(n), b"x").unwrap();
        }
        // Sorted regardless of read_dir order; the non-.deb is excluded.
        assert_eq!(
            deb_names(tmp.path()).unwrap(),
            vec!["a.deb", "b.deb", "c.deb"]
        );
    }

    #[test]
    fn pick_deb_selects_highest_version() {
        let names = vec![
            "linux-image-7.1.1-1-arm64_7.1.1-9_arm64.deb".to_string(),
            "linux-image-7.1.1-1-arm64_7.1.1-10_arm64.deb".to_string(),
            "linux-headers-7.1.1-1-arm64_7.1.1-10_arm64.deb".to_string(),
            "some-unrelated.deb".to_string(),
        ];
        // -10 sorts after -9 numerically, not lexically.
        assert_eq!(
            pick_deb(&names, "linux-image-").as_deref(),
            Some("linux-image-7.1.1-1-arm64_7.1.1-10_arm64.deb")
        );
        assert_eq!(
            pick_deb(&names, "linux-headers-").as_deref(),
            Some("linux-headers-7.1.1-1-arm64_7.1.1-10_arm64.deb")
        );
        assert_eq!(pick_deb(&names, "nonexistent-"), None);

        // A release is above its candidate, as dpkg orders them.
        let names = ["p_1.0-1_arm64.deb", "p_1.0~rc1-9_arm64.deb"].map(String::from);
        assert_eq!(pick_deb(&names, "p_").as_deref(), Some("p_1.0-1_arm64.deb"));
        // At one version, the package itself and not its `-dbg`.
        let names = [
            "linux-image-7.4.0-2-arm64_7.4.0-2_arm64.deb",
            "linux-image-7.4.0-2-arm64-dbg_7.4.0-2_arm64.deb",
        ]
        .map(String::from);
        assert_eq!(pick_deb(&names, "linux-image-"), Some(names[0].clone()));
    }

    #[test]
    fn reuse_or_refresh_tree_reuses_stamped_and_rebuilds_stale() {
        let tmp = tempfile::tempdir().unwrap();
        let tree = tmp.path().join("tree");
        let step = null_step();
        let man_for = |pin: &str| {
            let mut b = SignatureBuilder::new("t", 1);
            b.fold_scalar("pin", pin);
            b.manifest()
        };
        let ran = std::cell::Cell::new(0);

        // `reuse_or_refresh_tree` for `man`, with a fetch that writes one file.
        let refresh = |man: &SignatureManifest, apply: &dyn Fn() -> Result<(), EngineError>| {
            let fetch = || {
                let run = ran.replace(ran.get() + 1);
                // A stale tree is there to be reset, with no stamp to vouch for it.
                assert_eq!(tree.join("f").exists(), run == 1 || run == 2);
                assert!(!crate::signature::stamp_path(&tree).exists());
                std::fs::create_dir_all(&tree).map_err(|s| EngineError::io(&tree, s))?;
                std::fs::write(tree.join("f"), "fetched").map_err(|s| EngineError::io(&tree, s))
            };
            reuse_or_refresh_tree(&tree, man, "test", &step, fetch, apply)
        };
        let applied = || std::fs::write(tree.join("f"), "patched").map_err(|_| unreachable!());

        // Absent tree: fetched, then patched, and stamped; not a reuse.
        let man_v1 = man_for("v1");
        assert!(!refresh(&man_v1, &applied).unwrap());
        assert_eq!(ran.get(), 1);
        assert_eq!(std::fs::read_to_string(tree.join("f")).unwrap(), "patched");

        // Unchanged signature: reused, nothing runs.
        assert!(refresh(&man_v1, &|| unreachable!()).unwrap());
        assert_eq!(ran.get(), 1);

        // Pin bump: made again.
        assert!(!refresh(&man_for("v2"), &applied).unwrap());
        assert_eq!(ran.get(), 2);

        // A patch that does not apply leaves neither the tree nor a stamp, so no later run
        // takes a half-patched tree for either pin's.
        let failed = refresh(&man_v1, &|| {
            Err(EngineError::ArtifactMissing {
                what: "a hunk".into(),
                location: "f".into(),
            })
        });
        assert!(failed.is_err());
        assert!(!tree.exists());
        assert!(!crate::signature::stamp_path(&tree).exists());
        assert!(!refresh(&man_for("v2"), &applied).unwrap());
        assert_eq!(ran.get(), 4);
    }

    #[test]
    fn stage_output_store_roundtrip_requires_every_role() {
        let tmp = tempfile::tempdir().unwrap();
        let store_root = tmp.path().join("store");
        let out = tmp.path().join("out");
        let step = null_step();
        let sig = SignatureBuilder::new("t", 1).finish();
        let empty: &[(&str, &Path)] = &[];

        // Disabled store (None): storing is a no-op, restoring always misses.
        store_stage_outputs(None, "t", &sig, empty, &step).unwrap();
        assert!(restore_stage_outputs(None, "t", &sig, &out, &["a"], &step)
            .unwrap()
            .is_none());

        // Miss before anything is stored.
        assert!(
            restore_stage_outputs(Some(&store_root), "t", &sig, &out, &["a"], &step)
                .unwrap()
                .is_none()
        );

        // Roundtrip: paths come back in the caller's role order.
        let a = tmp.path().join("a.deb");
        let b = tmp.path().join("b.deb");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        store_stage_outputs(Some(&store_root), "t", &sig, &[("a", &a), ("b", &b)], &step).unwrap();
        let paths = restore_stage_outputs(Some(&store_root), "t", &sig, &out, &["b", "a"], &step)
            .unwrap()
            .expect("full hit");
        assert_eq!(std::fs::read(&paths[0]).unwrap(), b"b");
        assert_eq!(std::fs::read(&paths[1]).unwrap(), b"a");

        // An entry missing a requested role is a miss, never a partial restore.
        assert!(restore_stage_outputs(
            Some(&store_root),
            "t",
            &sig,
            &out,
            &["a", "missing"],
            &step
        )
        .unwrap()
        .is_none());
    }

    /// A multi-node stage (kmod: a module node and a firmware node) must report what it
    /// actually did per node. Restoring one and building the other is `Mixed`, not
    /// `Restored` — the latter reads as "nothing was compiled", which would make a
    /// genuinely stale output indistinguishable from a freshly built one in the log.
    #[test]
    fn a_stage_that_restores_one_node_and_builds_another_reports_mixed() {
        let tmp = tempfile::tempdir().unwrap();
        let store_root = tmp.path().join("store");
        let out = tmp.path().join("out");
        let sig_a = SignatureBuilder::new("node-a", 1).finish();
        let sig_b = SignatureBuilder::new("node-b", 1).finish();
        let deb = tmp.path().join("x.deb");
        std::fs::write(&deb, b"x").unwrap();

        // Seed only node-a, so a later run hits on it and misses on node-b.
        {
            let sink = |_e: Event| {};
            let seed = Step::start(&sink, "seed");
            store_stage_outputs(Some(&store_root), "a", &sig_a, &[("deb", &deb)], &seed).unwrap();
        }

        let outcome = |f: &dyn Fn(&Step)| {
            let seen = RefCell::new(None);
            let sink = |e: Event| {
                if let Event::StepFinished { outcome, .. } = e {
                    *seen.borrow_mut() = Some(outcome);
                }
            };
            let step = Step::start(&sink, "kmod");
            f(&step);
            step.finish();
            seen.into_inner().expect("the step reports an outcome")
        };

        // node-a restores, node-b misses and is built+stored.
        assert_eq!(
            outcome(&|step| {
                assert!(restore_stage_outputs(
                    Some(&store_root),
                    "a",
                    &sig_a,
                    &out,
                    &["deb"],
                    step
                )
                .unwrap()
                .is_some());
                assert!(restore_stage_outputs(
                    Some(&store_root),
                    "b",
                    &sig_b,
                    &out,
                    &["deb"],
                    step
                )
                .unwrap()
                .is_none());
                store_stage_outputs(Some(&store_root), "b", &sig_b, &[("deb", &deb)], step)
                    .unwrap();
            }),
            StepOutcome::Mixed
        );

        // Both nodes now hit: nothing is compiled, so the claim is a plain restore.
        assert_eq!(
            outcome(&|step| {
                for (node, sig) in [("a", &sig_a), ("b", &sig_b)] {
                    assert!(restore_stage_outputs(
                        Some(&store_root),
                        node,
                        sig,
                        &out,
                        &["deb"],
                        step
                    )
                    .unwrap()
                    .is_some());
                }
            }),
            StepOutcome::Restored
        );

        // A store the stage never restored from is a plain build, not a mixed one.
        assert_eq!(
            outcome(&|step| {
                let fresh = tmp.path().join("store2");
                store_stage_outputs(Some(&fresh), "b", &sig_b, &[("deb", &deb)], step).unwrap();
            }),
            StepOutcome::Built
        );
    }

    #[test]
    fn purge_stage_debs_removes_only_matching_prefixes() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        for n in [
            "linux-image-7.1.2-1-arm64_7.1.2-1_arm64.deb",
            "linux-headers-7.1.2-1-arm64_7.1.2-1_arm64.deb",
            "u-boot-turing-rk1_2026.04_arm64.deb",
            "notes.txt",
        ] {
            std::fs::write(dir.join(n), b"x").unwrap();
        }
        purge_stage_debs(dir, &["linux-image-", "linux-headers-"]).unwrap();
        // The swept prefixes are gone; another stage's deb and non-deb files stay.
        assert!(!dir
            .join("linux-image-7.1.2-1-arm64_7.1.2-1_arm64.deb")
            .exists());
        assert!(!dir
            .join("linux-headers-7.1.2-1-arm64_7.1.2-1_arm64.deb")
            .exists());
        assert!(dir.join("u-boot-turing-rk1_2026.04_arm64.deb").exists());
        assert!(dir.join("notes.txt").exists());
        // An absent dir is a no-op, not an error.
        purge_stage_debs(&dir.join("missing"), &["linux-image-"]).unwrap();
    }

    /// Commit whatever `dir` contains, making it a repository, and return the commit.
    fn commit_all(dir: &Path) -> String {
        TestRepo::init(dir).commit("base")
    }

    /// A committed `patches` checkout holding one series manifest, returned with its
    /// HEAD so a [`PatchSource`] can pin it. The `TempDir` is returned so the caller
    /// keeps the checkout alive.
    fn patches_checkout(name: &str, manifest: &str) -> (tempfile::TempDir, String) {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("series")).unwrap();
        std::fs::write(
            tmp.path().join("series").join(format!("{name}.toml")),
            manifest,
        )
        .unwrap();
        let head = commit_all(tmp.path());
        (tmp, head)
    }

    #[test]
    fn the_uboot_scope_gates_its_envelope_against_the_uboot_ref() {
        // The gate must fire against the *u-boot* ref, and a node that handed over no
        // reference at all would leave this arm — and `applies_to_uboot` with it —
        // unreachable. The kernel envelope below excludes v2026.04, so reading that one
        // here would refuse a u-boot the series does claim.
        let (patches, head) = patches_checkout(
            "rk3576-loader",
            "applies_to_kernel = \">=7.0, <7.2\"\n\
             applies_to_uboot  = \">=2026.01, <2027.01\"\n\
             uboot = []\n",
        );
        let applied = AppliedSeries {
            series: vec!["rk3576-loader".to_string()],
            sha256: patches::series_digest(
                patches.path(),
                &["rk3576-loader".to_string()],
                &[Scope::Uboot],
                "v2026.04",
            )
            .unwrap(),
        };
        // A real repo: the apply pass runs `git` against the tree it patches, so an
        // in-envelope run has to reach a tree it can actually inspect.
        let tree = tempfile::tempdir().unwrap();
        commit_all(tree.path());
        let step = null_step();
        let scope = |version: &'static str| ApplyScope {
            tree: tree.path(),
            patches: Some(PatchSource {
                checkout: PatchCheckout {
                    root: patches.path(),
                    dev: false,
                },
                commit: &head,
                kind: &PinKind::Uboot,
                applied: &applied,
                version,
            }),
            scope: Scope::Uboot,
            target: "u-boot",
        };
        // In envelope: the (empty) series applies, so nothing is rejected.
        apply_series_scope(&scope("v2026.04"), &step).unwrap();
        // Out of envelope: refused before the tree is touched.
        let err = apply_series_scope(&scope("v2027.04"), &step).unwrap_err();
        assert!(
            err.to_string().contains("does not target u-boot v2027.04"),
            "{err}"
        );
    }

    #[test]
    fn reject_unsafe_make_target_guards_defconfig() {
        // Real defconfig targets are bare identifiers.
        assert!(
            reject_unsafe_make_target("uboot_defconfig", "turing-rk1-rk3588_defconfig").is_ok()
        );
        assert!(reject_unsafe_make_target("make target", "olddefconfig").is_ok());
        // A leading dash would be read as a make option.
        assert!(matches!(
            reject_unsafe_make_target("make target", "-j99"),
            Err(EngineError::UnsafeMakeTarget { .. })
        ));
        // An `=` would be read as a variable assignment (CC=<cmd> tool injection).
        assert!(matches!(
            reject_unsafe_make_target("base_defconfig", "CC=/tmp/evil"),
            Err(EngineError::UnsafeMakeTarget { .. })
        ));
    }

    /// The sandbox identity separates what must not share an artifact-cache entry.
    ///
    /// A native build folds no interpreter segment at all, so it can never collide
    /// with a cross build whose `qemu-user` is simply absent — the two produce
    /// genuinely different `.deb`s and a shared key would restore the wrong one.
    #[test]
    fn the_sandbox_identity_separates_userland_and_interpreter() {
        use crate::toolchain::HostToolchain;
        use boot2deb_core::lock::SnapshotMode;
        let (live, _) = crate::bootstrap::test_archive("forky");
        let snapshot =
            |mode| crate::bootstrap::test_snapshot_archive("forky", "20260628T083000Z", mode);
        // A cross build whose interpreter cannot be run still folds a fallback naming
        // it; a native build folds nothing, so the two are never equal.
        let cross = HostToolchain::probe(Some("boot2deb-no-such-arch"));
        let native = HostToolchain::probe(None);
        let id = |archive: &crate::bootstrap::Archive, tc: &HostToolchain| {
            sandbox_identity("arm64", archive, tc)
        };
        assert_ne!(id(&live, &cross), id(&live, &native));
        // A snapshot-pinned userland is a different compiler than the live mirror's.
        let pin = snapshot(SnapshotMode::Pin);
        assert_ne!(id(&live, &cross), id(&pin, &cross));
        // A fallback archive is neither of the two single-mirror identities.
        let fallback = snapshot(SnapshotMode::Fallback);
        for one in [&live, &pin] {
            assert_ne!(id(&fallback, &cross), id(one, &cross));
        }
        // And the arch and suite separate too: the same archive bootstraps a different
        // compiler for each, and only the tree name contains that.
        assert_ne!(
            id(&live, &native),
            sandbox_identity("armhf", &live, &native)
        );
        let (trixie, _) = crate::bootstrap::test_archive("trixie");
        assert_ne!(id(&live, &native), id(&trixie, &native));
    }

    /// Both identities are the name of the tree they describe, so a claim can never be
    /// keyed on a base the build did not actually provision.
    ///
    /// The property that matters is the coupling, not the string: asserting a literal
    /// would pass just as well if the two functions computed it independently, which is
    /// the failure mode. So each is compared against the naming function it must
    /// track — including the base package set, which affects the digest and which
    /// nothing else in either signature covers.
    #[test]
    fn each_identity_is_the_name_of_the_tree_it_describes() {
        use crate::toolchain::HostToolchain;
        let (archive, _) = crate::bootstrap::test_archive("forky");
        let native = HostToolchain::probe(None);

        assert_eq!(
            sandbox_identity("arm64", &archive, &native),
            crate::sandbox::base_root_name(SandboxRole::Target, "arm64", &archive),
            "the build sandbox's identity is its base root's key"
        );
        assert_eq!(
            packaging_identity("amd64", &archive),
            crate::sandbox::packaging_root_name("amd64", &archive),
            "and so is the packaging root's"
        );
        assert_eq!(
            cross_identity("amd64", "arm64", &archive),
            crate::sandbox::base_root_name(
                SandboxRole::Cross { target: "arm64" },
                "amd64",
                &archive
            ),
            "and so is the cross root's"
        );
        // No two roles key alike even at one arch and archive: they are different
        // trees holding different packages. Asserted as a set, because the defect this
        // guards against is two identities computed independently and agreeing by
        // accident.
        let at_amd64 = [
            sandbox_identity("amd64", &archive, &native),
            packaging_identity("amd64", &archive),
            cross_identity("amd64", "arm64", &archive),
        ];
        let distinct: std::collections::BTreeSet<&String> = at_amd64.iter().collect();
        assert_eq!(distinct.len(), at_amd64.len(), "{at_amd64:?}");
    }

    /// The declared umask is what keeps a directory the *build itself* creates at
    /// `0755`, whatever the host's own umask is.
    ///
    /// Asserted through the consequence rather than the mask value, because the
    /// consequence is the defect: `mkdir` asks for `0777` and takes what the umask
    /// leaves, so under a `002` host umask a `make install` staging tree puts `0775`
    /// directories in the shipped `.deb` and no per-file mode in the packaging touches
    /// them.
    #[test]
    fn the_declared_umask_keeps_a_build_made_directory_at_0755() {
        use std::os::unix::fs::PermissionsExt;

        declare_umask();
        let tmp = tempfile::tempdir().unwrap();
        // `std::fs::create_dir` requests 0o777, exactly as `mkdir -p` does.
        let dir = tmp.path().join("made-by-the-build");
        std::fs::create_dir(&dir).unwrap();
        assert_eq!(
            dir.metadata().unwrap().permissions().mode() & 0o7777,
            0o755,
            "a directory the build created followed the host umask into the image"
        );
    }

    #[test]
    fn normalize_data_tree_forces_0755_dirs_and_0644_files() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("pkg");
        std::fs::create_dir_all(root.join("usr/lib")).unwrap();
        std::fs::write(root.join("usr/lib/blob.img"), b"payload").unwrap();
        std::fs::write(root.join("usr/lib/install.conf"), b"conf").unwrap();
        // Odd starting modes stand in for a permissive host umask.
        set_mode(&root.join("usr"), 0o777).unwrap();
        set_mode(&root.join("usr/lib/blob.img"), 0o600).unwrap();

        normalize_data_tree(&root).unwrap();

        let mode = |p: &str| {
            std::fs::metadata(root.join(p))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode("usr"), 0o755);
        assert_eq!(mode("usr/lib"), 0o755);
        assert_eq!(mode("usr/lib/blob.img"), 0o644);
        assert_eq!(mode("usr/lib/install.conf"), 0o644);
    }

    #[test]
    fn stage_artifact_publishes_atomically_without_leftover_temp() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("linux-image-1_arm64.deb");
        std::fs::write(&src, b"deb-bytes").unwrap();
        let out_dir = tmp.path().join("artifacts");

        let dest = stage_artifact(&out_dir, &src).unwrap();
        assert_eq!(dest, out_dir.join("linux-image-1_arm64.deb"));
        assert_eq!(std::fs::read(&dest).unwrap(), b"deb-bytes");
        // No `.partial` temp survives a successful publish.
        let strays: Vec<_> = std::fs::read_dir(&out_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".partial"))
            .collect();
        assert!(strays.is_empty(), "stage left a temp behind: {strays:?}");
    }

    /// A reused tree goes back to its last commit, which for a patched tree is the end of
    /// its series: edits, new files and ignored objects are gone, and the patches are not.
    #[test]
    fn restore_pristine_tree_removes_everything_a_build_wrote() {
        let tmp = tempfile::tempdir().unwrap();
        let tree = tmp.path();
        std::fs::write(tree.join(".gitignore"), "*.o\n").unwrap();
        std::fs::write(tree.join("targets"), "one\ntwo\n").unwrap();
        commit_all(tree);
        std::fs::write(tree.join("patched.c"), "int p;\n").unwrap();
        commit_all(tree);

        std::fs::write(tree.join("targets"), "one\n").unwrap();
        std::fs::write(tree.join("patched.o"), "object").unwrap();
        std::fs::write(tree.join("stray"), "").unwrap();
        restore_pristine_tree(tree, "mpp", &null_step()).unwrap();

        assert_eq!(
            std::fs::read_to_string(tree.join("targets")).unwrap(),
            "one\ntwo\n"
        );
        assert!(tree.join("patched.c").exists());
        assert!(!tree.join("patched.o").exists());
        assert!(!tree.join("stray").exists());
    }

    /// A build applies the patches the lock records, or none. What the checkout has is
    /// compared by digest: one at another commit with the same patches is accepted, and one
    /// whose patches differ is refused with the source they are for and what to do.
    #[test]
    fn a_checkout_is_accepted_by_its_patches_and_not_by_its_commit() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = TestRepo::init(tmp.path());
        repo.write(
            "series/s.toml",
            "kernel = [\"1.patch\", { path = \"2.patch\", kernels = \">=7.5\" }]\n",
        );
        repo.write("1.patch", "one");
        repo.write("2.patch", "two");
        let pinned = repo.commit("base");
        let series = ["s".to_string()];
        let digest = |version: &str| {
            patches::series_digest(tmp.path(), &series, &[Scope::Kernel], version).unwrap()
        };
        let applied = AppliedSeries {
            series: series.to_vec(),
            sha256: digest("v7.4"),
        };
        let step = null_step();
        let verify = |commit: &str, version: &str, dev: bool| {
            let root = tmp.path();
            PatchSource {
                checkout: PatchCheckout { root, dev },
                commit,
                kind: &PinKind::Kernel,
                applied: &applied,
                version,
            }
            .verify(&step)
        };
        let refusal = |commit: &str, version: &str| {
            let refused = verify(commit, version, false).unwrap_err();
            assert!(
                matches!(refused, EngineError::PatchesMismatch { .. }),
                "{refused:?}"
            );
            let said = refused.to_string();
            assert!(said.contains("patches of kernel (s)"), "{said}");
            said
        };
        verify(&pinned, "v7.4", false).unwrap();
        // The version selects another set of patches from the same files, so a lock with
        // the digest of one is wrong at its own commit.
        assert_ne!(applied.sha256, digest("v7.5"));
        assert_eq!(applied.sha256, digest("v7.4.1"));
        let said = refusal(&pinned, "v7.5");
        assert!(said.contains("boot2deb update"), "{said}");
        verify(&pinned, "v7.5", true).unwrap();

        // Another collection, and the patch another kernel selects. The commit is not the
        // pinned one, nor is a pin this repository has never had.
        repo.write("other/1.patch", "new");
        repo.write("2.patch", "edited");
        repo.commit("unrelated");
        verify(&pinned, "v7.4", false).unwrap();
        verify(&"0".repeat(40), "v7.4", false).unwrap();

        // A patch this source applies.
        repo.write("1.patch", "edited");
        let ahead = repo.commit("applied");
        let said = refusal(&pinned, "v7.4");
        assert!(said.contains("ahead of the pin"), "{said}");
        assert!(said.contains("boot2deb update"), "{said}");
        assert!(refusal(&"0".repeat(40), "v7.4").contains("re-pin with"));

        // Behind the pin, in a commit that has no such series yet either.
        repo.git(&["rm", "-q", "series/s.toml"]);
        let without = repo.commit("no series");
        assert!(refusal(&ahead, "v7.4").contains("ahead of the pin"));
        repo.write("series/s.toml", "kernel = [\"1.patch\"]\n");
        let restored = repo.commit("series");
        repo.git(&["checkout", "-q", &without]);
        let said = refusal(&restored, "v7.4");
        assert!(said.contains(&format!("checkout {restored}")), "{said}");

        // An edited patch that no commit has yet. Only a co-development build takes it.
        repo.git(&["checkout", "-q", &pinned]);
        repo.write("1.patch", "uncommitted");
        let dirty = verify(&pinned, "v7.4", false).unwrap_err();
        assert!(
            matches!(dirty, EngineError::PatchesWorktreeDirty { .. }),
            "{dirty:?}"
        );
        assert!(dirty.to_string().contains("commit them"), "{dirty}");
        verify(&pinned, "v7.4", true).unwrap();
    }

    /// A tree the lock records patches for is not built without them.
    #[test]
    fn a_patched_source_needs_a_checkout() {
        let lock = boot2deb_core::testsupport::full_lock();
        for kind in [
            PinKind::Kernel,
            PinKind::Uboot,
            PinKind::App("jellyfin".into()),
        ] {
            let missing = PatchSource::of(&lock, &kind, None).unwrap_err();
            assert!(
                matches!(missing, EngineError::NoPatchesCheckout { .. }),
                "{missing:?}"
            );
        }
        let librga = PinKind::Userspace("librga".into());
        assert!(PatchSource::of(&lock, &librga, None).unwrap().is_none());
    }

    /// Every field is under its own name, a package without dependencies has no `Depends`,
    /// and the description's lines are continuations of its field.
    #[test]
    fn a_control_stanza_has_every_field_once() {
        let stanza = |depends| ControlStanza {
            package: "aic8800-firmware",
            version: "1:1.0-2",
            section: "kernel",
            architecture: "all",
            depends,
            synopsis: "firmware".into(),
            description: vec!["One line.".into(), "Another.".into()],
        };
        let text = stanza(Some("kmod")).text();
        assert_eq!(
            text,
            "Package: aic8800-firmware\nVersion: 1:1.0-2\nSection: kernel\n\
             Priority: optional\nArchitecture: all\nDepends: kmod\n\
             Maintainer: boot2deb <boot2deb@localhost>\nDescription: firmware\n \
             One line.\n Another.\n"
        );
        assert!(!stanza(None).text().contains("Depends"));
        assert!(stanza(None).file_name().ends_with("_all.deb"));
    }

    /// The maintainer scripts are executable beside a control file that is not, and a
    /// staging tree that a second run reuses has only its own.
    #[test]
    fn the_control_directory_has_the_scripts_as_programs() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let control = ControlStanza {
            package: "p",
            version: "1",
            section: "misc",
            architecture: "all",
            depends: None,
            synopsis: "s".into(),
            description: Vec::new(),
        };
        write_control(tmp.path(), &control, &[("postinst", "#!/bin/sh\n".into())]).unwrap();
        let mode = |name: &str| {
            let file = tmp.path().join("DEBIAN").join(name);
            std::fs::metadata(file).unwrap().permissions().mode() & 0o777
        };
        assert_eq!(mode("control"), 0o644);
        assert_eq!(mode("postinst"), 0o755);
    }

    #[test]
    fn a_dpkg_buildpackage_run_skips_debug_packages_and_tests() {
        let env = dpkg_buildpackage_env(4, 1700, [("A".to_string(), "b".to_string())]);
        let get = |key: &str| env.iter().find(|(k, _)| k == key).unwrap().1.as_str();
        assert_eq!(get("DEB_BUILD_OPTIONS"), "noddebs nocheck parallel=4");
        assert_eq!(get("SOURCE_DATE_EPOCH"), "1700");
        assert_eq!(get("A"), "b");
    }

    /// The scratch directory starts empty and is gone after the step, whichever way the
    /// step ends.
    #[test]
    fn a_scratch_directory_lasts_for_its_step() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("scratch");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("left"), "").unwrap();
        {
            let scratch = ScratchDir::new(path.clone()).unwrap();
            assert!(!scratch.path().exists(), "a killed run's files are gone");
            std::fs::create_dir(scratch.path()).unwrap();
        }
        assert!(!path.exists());
    }
}
