//! Kernel compile stage, producing the `linux-image` / `linux-headers` `.deb`s:
//!
//! 1. Clone the pinned tree and apply the locked patch series (`git am`).
//! 2. Install the board's loose device-tree sources.
//! 3. Lay down the fragment-derived `.config`.
//! 4. Run `make bindeb-pkg`.
//!
//! The `.config` is generated exactly as the parity check does ([`crate::kconfig`]).
//! The base defconfig and fragments are merged out-of-tree, then copied into the tree,
//! so the shipped kernel is configured from the same fragments `verify-config` checks.
//!
//! A board whose `.dts` is not yet upstream keeps it in `device_dts`. Those sources are
//! an overlay on the patched tree. They are copied into the in-tree DT dir, and the board
//! DTB is registered in that dir's `Makefile`. `bindeb-pkg` then ships it in the
//! `linux-image` deb like any in-tree board. [`build_dtb`] rebuilds just that DTB for the
//! bring-up edit → reflash loop.
//!
//! The tree has two more readers than the packages. [`ensure_module_tree`] leaves it
//! ready for an out-of-tree module, and [`build_dtb`] for one device tree. So the stage
//! records how far the tree is made (`TreeState`) and which device-tree sources are in
//! it, each beside the tree.

use crate::build::{
    self, deb_names, file_fingerprint, nodes, pick_deb, stage_artifact, ApplyScope, BuildEnv,
    NodeKind, PatchCheckout, PatchSource, ScratchDir,
};
use crate::error::EngineError;
use crate::event::{EventSink, Step};
use crate::git::PinnedTree;
use crate::kconfig;
use crate::package_inputs::Inputs;
use crate::sandbox::{BuildRootSpec, BuildSandbox, CompileRoot};
use crate::signature::{Signature, SignatureBuilder, SignatureManifest};
use crate::srcfetch::place_tree;
use boot2deb_core::lock::{KernelPin, Lock};
use boot2deb_core::model::ResolvedCompiledKernel;
use boot2deb_core::pins::PinKind;
use boot2deb_core::series::Scope;
use boot2deb_core::ResolvedBuild;
use std::path::{Path, PathBuf};

/// The artifact-store node this stage keys its outputs under, and the label
/// [`why-rebuild`](crate::plan) predicts against.
///
/// A constant because the two have to be the *same string*. The store is keyed by
/// `(node, signature)`. A prediction computed under a different node name would
/// answer a question about an entry no build ever wrote. It is the counterpart of the
/// path helper above — one says where the tree is, this says where the artifacts are.
pub const NODE: &str = "kernel";

/// Stage-recipe version for the kernel tree signature: bump when the
/// clone/patch logic that shapes the reused tree changes, so an old stamp is
/// treated as stale and the tree is rebuilt.
const CLONE_STAGE_VERSION: u32 = 3;

/// `.deb` name prefixes `make bindeb-pkg` drops into the work dir (beside the
/// tree). [`Stage::compile_tree`] sweeps these before each compile so [`collect`]'s
/// highest-version pick can only see the `.deb`s the current compile produced —
/// a leftover from a build at different pins must not outrank them.
/// Covers everything `bindeb-pkg` emits, not just the two `collect` stages.
const KERNEL_DEB_PREFIXES: &[&str] = &["linux-image-", "linux-headers-", "linux-libc-dev"];

/// Build-dependencies this stage layers over the cross root's base. They are what a
/// kernel build wants that the toolchain, `make`, `bc`, `bison`, `flex` and
/// `libssl-dev` already in that base do not supply:
///
/// - `debhelper`, because `bindeb-pkg` ends in `dh_builddeb`
/// - `libelf-dev` and `libdw-dev`, for `objtool` and BTF
/// - `rsync` and `cpio`, for the headers package and the initramfs staging
/// - `kmod`, for `depmod`
///
/// Declared rather than folded into the base because only this stage needs them. A
/// u-boot-only build has no reason to include `libdw-dev`. A declaration is what makes
/// an undeclared dependency fail loudly instead of compiling against a leftover.
///
/// It has three readers. The [`BuildRootSpec`] stages the layer, and the kmod stage
/// declares this same set because an out-of-tree module build *is* a kbuild
/// invocation. [`crate::shell`] stages it for an interactive session in either root.
pub const BUILD_DEPS: &[&str] = &[
    "debhelper",
    "libelf-dev",
    "libdw-dev",
    "rsync",
    "cpio",
    "kmod",
];

/// Stage-recipe version for the kernel **output** signature (Tier-2 artifact cache):
/// this stage's own logic, folded in as an input.
///
/// An entry stored under a different version is never restored. Bump it when the
/// compile or package logic changes the produced `.deb`s in a way the folded inputs do
/// not already capture — a changed `make` invocation, a `.config` generated under
/// different toolchain variables, a different archive compressor.
const OUTPUT_STAGE_VERSION: u32 = 8;

/// Filesystem inputs for the kernel stage. The lock and resolved build contain the
/// pins and axes, and these are the on-disk locations.
pub struct KernelOptions<'a> {
    /// Git URL or local path to clone the kernel from, at the locked ref. A local
    /// clone (e.g. `../linux`) makes the shallow clone near-instant.
    pub source: &'a str,
    /// The checkout the kernel's series is read from, or `None` in a build that applies
    /// none. The tree is then compiled exactly as cloned.
    pub patches: Option<PatchCheckout<'a>>,
    /// Resolved kconfig fragment files in merge order (base → soc → accel →
    /// device), as produced from the resolved build's fragment names.
    pub fragments: &'a [PathBuf],
    /// Resolved `device_dts` sources (the board `.dts` plus any board `.dtsi`), in
    /// authored order, as produced from the resolved build's `device_dts` names.
    /// Empty for a board whose DTB is already upstream.
    pub device_dts: &'a [PathBuf],
    /// Scratch directory holding the kernel clone (`<work>/linux`) and the `.deb`s
    /// `bindeb-pkg` drops beside it.
    pub work_dir: &'a Path,
    /// The host-arch cross root every `make` in this stage runs in
    /// ([`SandboxRole::Cross`](crate::sandbox::SandboxRole::Cross)).
    ///
    /// The compiler, `dpkg-buildpackage` and `dh_builddeb` are all packages of this
    /// root. The host therefore needs none of them, and what they resolved to is a
    /// property of the lock's mirror list. Bootstrapped lazily: a Tier-2 cache hit
    /// returns before the stage asks for a build root, so a build that restores its
    /// kernel provisions nothing.
    pub cross: &'a dyn BuildSandbox,
    /// Directory the produced `.deb`s are staged into.
    pub out_dir: &'a Path,
    /// Root of the Tier-2 artifact store ([`crate::artstore`]), or `None` to
    /// disable output caching. On a hit the built `.deb`s are restored instead of
    /// recompiled. On a miss they are stored after the build.
    pub store: Option<&'a Path>,
}

/// The kernel `.deb`s produced by [`build_kernel`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelArtifacts {
    /// The `linux-image-*` package (kernel + modules + DTBs).
    pub image_deb: PathBuf,
    /// The `linux-headers-*` package.
    pub headers_deb: PathBuf,
}

/// The kernel source tree the [`build_kernel`] stage clones and reuses under
/// `work_dir` (`<work_dir>/linux`). Exposed so other nodes can read the tree — above
/// all [`source_date_epoch`] — without duplicating the layout literal.
pub fn tree_dir(work_dir: &Path) -> PathBuf {
    work_dir.join("linux")
}

/// The locked kernel commit's committer date as a `SOURCE_DATE_EPOCH`, read from the
/// cloned tree under `work_dir`. It is the kernel's own epoch, which [`kbuild_env`]
/// turns into the timestamps a kernel build writes. The interactive kernel shell reads it
/// here so a command re-run by hand stamps what the stage stamped.
///
/// `None` when there is no such date to read: the lock pins no kernel commit, or the
/// tree is absent from this `work_dir`.
///
/// The rootfs takes its epoch from the lock instead
/// ([`RootfsPin::source_date_epoch`](boot2deb_core::lock::RootfsPin::source_date_epoch)),
/// because a rootfs build often has no kernel tree to read.
///
/// # Errors
///
/// A tree that is there and whose locked commit cannot be read. A command run without
/// the date would write the wall clock where the stage writes the commit's time.
pub fn source_date_epoch(work_dir: &Path, lock: &Lock) -> Result<Option<u64>, EngineError> {
    let tree = tree_dir(work_dir);
    match &lock.kernel {
        Some(pin) if tree.is_dir() => crate::git::commit_epoch(&tree, &pin.commit).map(Some),
        _ => Ok(None),
    }
}

/// Run the kernel stage, emitting its [`Event`](crate::event::Event)s to `sink`.
///
/// Reads only the [`Lock`] for pins: the kernel ref/commit, the patch series and its
/// commit. A reused `<work>/linux` keeps its cloned and patched source, and is
/// configured and compiled from the start.
pub fn build_kernel(
    build: &ResolvedBuild,
    lock: &Lock,
    opts: &KernelOptions,
    env: &BuildEnv,
    sink: &dyn EventSink,
) -> Result<KernelArtifacts, EngineError> {
    let stage = Stage::new(build, lock, opts, env, NODE)?;
    let step = Step::start(sink, NODE);

    // Restored beside the work dir's own files and staged from there, since the entry
    // also has what only a module build reads.
    let restored = ScratchDir::new(opts.work_dir.join(RESTORE_DIR))?;
    let hit = build::restore_stage_outputs(
        opts.store,
        NODE,
        &stage.keys.output.signature(),
        restored.path(),
        &STORED_ROLES,
        &step,
    )?;
    let debs = match hit.as_deref() {
        Some([image, headers, ..]) => [image.clone(), headers.clone()],
        _ => {
            stage.prepare_source(&step)?;
            step.progress(30);
            stage.compile_tree(&stage.root(&step)?, &step)?
        }
    };
    let [image_deb, headers_deb] = &debs;
    let artifacts = KernelArtifacts {
        image_deb: stage_artifact(opts.out_dir, image_deb)?,
        headers_deb: stage_artifact(opts.out_dir, headers_deb)?,
    };
    step.log(format!(
        "staged {} and {}",
        artifacts.image_deb.display(),
        artifacts.headers_deb.display()
    ));
    step.progress(100);
    step.finish();
    Ok(artifacts)
}

/// Leave a kernel tree an out-of-tree module can be built against at
/// `tree_dir(work_dir)`, and return its path.
///
/// `make M=` against `CONFIG_MODVERSIONS=y` needs the tree's configuration, its generated
/// headers, and `Module.symvers`, the symbol CRCs of the kernel that will load the
/// module. The tree is one of three things, each tried in turn:
///
/// - **The tree on disk**, when its last run was for this kernel. In a `--stage all`
///   build the kernel stage has just compiled it.
/// - **The configured source and the store's symbol table.** The kernel's cache entry
///   has the `.config` and the `Module.symvers` its compile left. With those,
///   `make modules_prepare` gives the tree everything a module build reads, in place of a
///   whole compile. This is the case after a cache hit on the kernel.
/// - **A whole compile**, whose packages go to the store. This is `--stage kmod` with no
///   kernel built, and the few configurations a prepared tree cannot serve.
///
/// The recorded state is compared by [`KernelKeys::linked`]. The source tree alone cannot
/// tell. The configuration, the revision and the compiler are not part of it, and each of
/// them changes what a module links against.
pub fn ensure_module_tree(
    build: &ResolvedBuild,
    lock: &Lock,
    opts: &KernelOptions,
    env: &BuildEnv,
    step: &Step,
) -> Result<PathBuf, EngineError> {
    let stage = Stage::new(build, lock, opts, env, NodeKind::Kmod.as_str())?;
    if stage.serves_modules() {
        step.log(format!(
            "reusing the kernel tree at {} for the module build",
            stage.tree.display()
        ));
        return Ok(stage.tree);
    }
    stage.prepare_source(step)?;
    let cr = stage.root(step)?;
    if !stage.prepare_for_modules(&cr, step)? {
        stage.compile_tree(&cr, step)?;
    }
    Ok(stage.tree)
}

/// The cache keys of one kernel.
#[derive(Debug, Clone)]
pub struct KernelKeys {
    /// The Tier-1 manifest of the cloned and patched source tree.
    pub tree: SignatureManifest,
    /// What a module built against this kernel is linked to: the source, the
    /// configuration, the release and the compiler. It is the output key without the
    /// board's device trees, which no module reads. A module's own key folds it, and so
    /// does the record of what the tree on disk was configured as.
    pub linked: SignatureManifest,
    /// The Tier-2 manifest of the kernel's packages, under [`NODE`].
    pub output: SignatureManifest,
}

/// The cache keys of `build`'s kernel. The stage, the module tree check, the kmod stage
/// and [`plan`](crate::plan) all take them from here.
///
/// `fragments` and `device_dts` are the files the build's configuration names, in its
/// order. `dev` is the patches checkout of a co-development build. What each key folds:
///
/// - The tree key folds the commit and the digest of the patches applied to it. The source
///   URL is not in it, since a commit content-addresses the tree.
/// - Both others fold the tree key and the kernel's inputs, then the `LOCALVERSION`, which
///   contains the lock's revision, and the cross root's identity. `SOURCE_DATE_EPOCH` is
///   the commit's, which the tree key covers.
///
/// # Errors
///
/// [`EngineError::StageNotApplicable`] for a build that compiles no kernel, and
/// [`EngineError::Io`] for a fragment or a device-tree source that cannot be read.
pub fn keys(
    build: &ResolvedBuild,
    lock: &Lock,
    fragments: &[PathBuf],
    device_dts: &[PathBuf],
    dev: Option<&Path>,
    env: &BuildEnv,
) -> Result<KernelKeys, EngineError> {
    let kernel = nodes::kernel(build).map_err(|why| NodeKind::Kernel.not_applicable(why))?;
    let pin = build::kernel_pin(lock)?;
    let mut b = SignatureBuilder::new(NODE, CLONE_STAGE_VERSION);
    b.fold_scalar("kernel.commit", &pin.commit);
    build::fold_patches(&mut b, lock, &PinKind::Kernel, dev)?;
    let tree = b.manifest();
    let output = |node: &str, inputs: &Inputs| {
        let mut b = SignatureBuilder::new(node, OUTPUT_STAGE_VERSION);
        b.fold_dep(&tree.signature());
        inputs.fold_into(&mut b);
        b.fold_scalar("localversion", &localversion(build, pin.revision));
        env.fold_cross(&mut b);
        b.manifest()
    };
    Ok(KernelKeys {
        linked: output("kernel:linked", &linked_inputs(build, kernel, fragments)?),
        output: output("kernel:out", &inputs(build, kernel, fragments, device_dts)?),
        tree,
    })
}

/// What the kernel is configured and compiled from, apart from the lock's own pins.
///
/// The base root's identity covers what the toolchain is, and the `build_dep` record what
/// is layered over it. kbuild probes for what is present: `libelf` decides whether objtool
/// builds BTF.
fn linked_inputs(
    build: &ResolvedBuild,
    kernel: &ResolvedCompiledKernel,
    fragments: &[PathBuf],
) -> Result<Inputs, EngineError> {
    // Destructured in full, so a field added to the kernel definition is a compile error
    // here until its part in the digest and the cache keys is decided.
    let ResolvedCompiledKernel {
        base_defconfig,
        config_fragments,
        // The lock pins the source and the series, and the tree key folds those.
        id: _,
        flavor: _,
        source: _,
        track: _,
        patch_series: _,
        patches_url: _,
        patches_ref: _,
        libre: _,
    } = kernel;
    let mut inputs = Inputs::new();
    inputs
        .one("base_defconfig", base_defconfig)
        .ordered("fragment", named_contents(config_fragments, fragments)?)
        .one("kernel_arch", &build.kernel_arch)
        .one("kbuild_image", &build.kbuild_image)
        .set("build_dep", BUILD_DEPS.iter().copied());
    Ok(inputs)
}

/// What the kernel's packages are built from, apart from the lock's own pins:
/// [`linked_inputs`], and the board's device-tree sources with the directory they are
/// installed into.
pub(crate) fn inputs(
    build: &ResolvedBuild,
    kernel: &ResolvedCompiledKernel,
    fragments: &[PathBuf],
    device_dts: &[PathBuf],
) -> Result<Inputs, EngineError> {
    let mut inputs = linked_inputs(build, kernel, fragments)?;
    if !build.device_dts.is_empty() {
        inputs
            .ordered("device_dts", named_contents(&build.device_dts, device_dts)?)
            .one("dt_dir", &build.dt_dir);
    }
    Ok(inputs)
}

/// The digest of a compiled kernel's inputs, as the lock records it in
/// [`KernelPin::config_sha256`]. It covers the base defconfig, and the contents of each
/// fragment and each board device-tree source. `None` for a build that compiles no kernel.
///
/// `fragments` and `device_dts` are the files the build's configuration names, in its
/// order. `update` records the digest and `build` compares against it.
///
/// # Errors
///
/// [`EngineError::Io`] for a file that cannot be read.
pub fn config_digest(
    build: &ResolvedBuild,
    fragments: &[PathBuf],
    device_dts: &[PathBuf],
) -> Result<Option<String>, EngineError> {
    nodes::kernel(build)
        .ok()
        .map(|kernel| Ok(inputs(build, kernel, fragments, device_dts)?.digest()))
        .transpose()
}

/// Each of `files` as `<name> <sha256>`, under the name the configuration gives it.
///
/// # Panics
///
/// When there are not as many files as names. The caller resolves the one from the other.
fn named_contents(names: &[String], files: &[PathBuf]) -> Result<Vec<String>, EngineError> {
    assert_eq!(
        names.len(),
        files.len(),
        "one file for each configured name"
    );
    names
        .iter()
        .zip(files)
        .map(|(name, file)| Ok(format!("{name} {}", file_fingerprint(file)?)))
        .collect()
}

/// The roles of the kernel's cache entry: its two packages, then what
/// [`Stage::prepare_for_modules`] reads.
const STORED_ROLES: [&str; 4] = ["image_deb", "headers_deb", "config", "module_symvers"];

/// Where a cache entry is restored to under the work dir, for as long as a step reads it.
const RESTORE_DIR: &str = "kernel-restore";

/// How far the tree at [`tree_dir`] is made for one kernel, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TreeState {
    /// It has the `.config`, so kbuild will compile any one target in it.
    Configured,
    /// It has everything an out-of-tree module build reads as well.
    Modules,
    /// It is a completed compile.
    Built,
}

impl TreeState {
    const ALL: [TreeState; 3] = [TreeState::Configured, TreeState::Modules, TreeState::Built];

    fn as_str(self) -> &'static str {
        match self {
            TreeState::Configured => "configured",
            TreeState::Modules => "modules",
            TreeState::Built => "built",
        }
    }
}

/// Where the [`TreeState`] is recorded, with the [`KernelKeys::linked`] signature it is
/// for: `<work>/linux.state`.
///
/// Beside the tree rather than in it, so `make mrproper` and a `git status` of the tree
/// do not meet it.
fn state_path(work_dir: &Path) -> PathBuf {
    work_dir.join("linux.state")
}

/// Where the device-tree sources in the tree are recorded: `<work>/linux.dts`. Absent for
/// a tree that has only its own.
fn overlay_path(work_dir: &Path) -> PathBuf {
    work_dir.join("linux.dts")
}

/// The record of a device-tree directory whose sources are being replaced. No list of
/// sources writes the same, so an interrupted run's directory is restored by the next.
const OVERLAY_INCOMPLETE: &str = "incomplete\n";

/// Remove the file at `path`, where an absent one is already removed.
fn remove_record(path: &Path) -> Result<(), EngineError> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(EngineError::io(path, e)),
        _ => Ok(()),
    }
}

/// Whether a module can be built in a tree that `make modules_prepare` made, given the
/// kernel's own `Module.symvers` and this `config`.
///
/// `modules_prepare` makes the generated headers, the host tools and the module linker
/// script. The vermagic comes from the release and the configuration, and `modpost` reads
/// the symbol CRCs from `Module.symvers`. So the module is the one a compiled tree gives,
/// except where the compile leaves something else that a module build reads:
///
/// - `DEBUG_INFO_BTF_MODULES` reads the type information of `vmlinux`.
/// - `MODULE_SIG` signs with a key the compile generates, which the kernel contains.
/// - `RANDSTRUCT` lays structures out by a seed the compile generates.
fn prepared_tree_serves_modules(config: &str) -> bool {
    !config.lines().any(|line| {
        matches!(
            line,
            "CONFIG_DEBUG_INFO_BTF_MODULES=y" | "CONFIG_MODULE_SIG=y" | "CONFIG_RANDSTRUCT=y"
        )
    })
}

/// The kernel release in the name of a `linux-image-<release>_<version>_<arch>.deb`.
fn image_deb_release(deb: &Path) -> Option<&str> {
    let name = deb.file_name()?.to_str()?;
    Some(name.strip_prefix("linux-image-")?.split_once('_')?.0)
}

/// One build's kernel: what is compiled, in which tree, and the keys of the result.
///
/// Every entry of the module starts from one of these, so "the source prepared" and "a
/// tree suitable for external modules" each have one definition.
struct Stage<'a> {
    build: &'a ResolvedBuild,
    kernel: &'a ResolvedCompiledKernel,
    lock: &'a Lock,
    pin: &'a KernelPin,
    opts: &'a KernelOptions<'a>,
    env: &'a BuildEnv,
    /// [`tree_dir`] of the options' work dir.
    tree: PathBuf,
    keys: KernelKeys,
}

impl<'a> Stage<'a> {
    /// The kernel of `build`, or the error of a `stage` that has none to work on.
    fn new(
        build: &'a ResolvedBuild,
        lock: &'a Lock,
        opts: &'a KernelOptions<'a>,
        env: &'a BuildEnv,
        stage: &'static str,
    ) -> Result<Self, EngineError> {
        let kernel =
            nodes::kernel(build).map_err(|why| EngineError::StageNotApplicable { stage, why })?;
        Ok(Stage {
            build,
            kernel,
            lock,
            pin: build::kernel_pin(lock)?,
            opts,
            env,
            tree: tree_dir(opts.work_dir),
            keys: keys(
                build,
                lock,
                opts.fragments,
                opts.device_dts,
                build::dev_patches(opts.patches),
                env,
            )?,
        })
    }

    /// Leave the cloned and patched source at the tree path, reusing the one there when it
    /// is stamped with this build's tree key.
    ///
    /// The records of the tree's state and of its device-tree sources are about the tree
    /// that was there, so they go before the patches are applied.
    fn prepare_source(&self, step: &Step) -> Result<(), EngineError> {
        let (pin, opts) = (self.pin, self.opts);
        build::reuse_or_refresh_tree(
            &self.tree,
            &self.keys.tree,
            NODE,
            step,
            || {
                let source = PinnedTree {
                    what: NODE,
                    url: opts.source,
                    reference: &pin.reference,
                    commit: &pin.commit,
                };
                place_tree(&source, self.env.source_cache.as_deref(), &self.tree, step)
            },
            || {
                remove_record(&state_path(opts.work_dir))?;
                remove_record(&overlay_path(opts.work_dir))?;
                build::apply_series_scope(
                    &ApplyScope {
                        tree: &self.tree,
                        patches: PatchSource::of(self.lock, &PinKind::Kernel, opts.patches)?,
                        scope: Scope::Kernel,
                        target: &format!("{} @ {}", pin.id, pin.reference),
                    },
                    step,
                )
            },
        )?;
        Ok(())
    }

    /// Stand up the build root this stage compiles in, and the host paths its commands
    /// must see.
    ///
    /// The work dir covers the source tree, the generated-config scratch and where
    /// `bindeb-pkg` drops its `.deb`s — one bind for all three, since they are one tree.
    /// The fragments are bound individually because they live in the config root, outside
    /// the work dir, and `merge_config.sh` reads them from inside by absolute path.
    fn root(&self, step: &Step) -> Result<CompileRoot, EngineError> {
        let mut binds = vec![self.opts.work_dir.to_path_buf()];
        binds.extend_from_slice(self.opts.fragments);
        build::stage_root(
            self.opts.cross,
            &BuildRootSpec {
                packages: BUILD_DEPS,
                // Nothing this build produced: a kernel build-depends only on the archive.
                pool: None,
                stage: NODE,
            },
            &binds,
            step,
        )
    }

    /// The command line of a `make` in the tree. Each has the `LOCALVERSION`, since kbuild
    /// writes the release again for targets as small as one device tree, and a module is
    /// later built for the release it finds.
    fn make_args(&self, args: &[String]) -> Vec<String> {
        let mut argv = build::make_argv(&self.tree, self.env.jobs());
        argv.push(format!("LOCALVERSION={}", self.localversion()));
        argv.extend_from_slice(args);
        argv
    }

    /// What this kernel's release and packages have after the version.
    fn localversion(&self) -> String {
        localversion(self.build, self.pin.revision)
    }

    /// Run `make` in the tree with `args`, under the environment every make of this kernel
    /// shares, and `extra`.
    ///
    /// The timestamps come from the locked base commit, not from the tree's own files (the
    /// time of the clone) or its `HEAD` (a patch commit stamped when it was applied).
    fn make(
        &self,
        cr: &CompileRoot,
        args: &[String],
        extra: Vec<(String, String)>,
        context: &str,
        step: &Step,
    ) -> Result<(), EngineError> {
        let argv = self.make_args(args);
        let epoch = crate::git::commit_epoch(&self.tree, &self.pin.commit)?;
        let mut vars = kbuild_env(self.build, Some(epoch), self.pin.revision, &[&self.tree]);
        vars.extend(extra);
        vars.extend(self.env.cross_env());
        build::run_in_root(cr, &self.tree, &argv, &vars, context, None, step)
    }

    /// Configure and compile the tree, and store what came out: both packages, and the
    /// configuration and symbol table a module build needs of this kernel. Returns the
    /// image and the headers package, in the work dir.
    ///
    /// It always starts from a clean configuration, whatever the tree already contains. An
    /// object of an earlier compile is not what this one's inputs give.
    fn compile_tree(&self, cr: &CompileRoot, step: &Step) -> Result<[PathBuf; 2], EngineError> {
        let work_dir = self.opts.work_dir;
        self.overlay_device_dts(step)?;
        self.configure(cr, step)?;
        // Sweep the kernel `.deb`s a previous build left beside the tree. `collect` picks
        // by highest version among whatever is there, so a leftover of a higher pin would
        // silently ship.
        build::purge_stage_debs(work_dir, KERNEL_DEB_PREFIXES)?;
        self.package(cr, step)?;
        self.record_state(TreeState::Built)?;

        let debs = collect(work_dir)?;
        let (config, symvers) = (self.tree.join(".config"), self.symvers());
        let stored: [&Path; 4] = [&debs[0], &debs[1], &config, &symvers];
        build::store_stage_outputs(
            self.opts.store,
            NODE,
            &self.keys.output.signature(),
            &std::array::from_fn::<_, 4, _>(|i| (STORED_ROLES[i], stored[i])),
            step,
        )?;
        Ok(debs)
    }

    /// Make the tree ready for a module build from this kernel's cache entry, and return
    /// whether it is. There is none with the store off or the kernel never compiled, and
    /// [`prepared_tree_serves_modules`] says which kernels need a compiled tree.
    ///
    /// The release `make` gives the tree has to be the stored package's, since a module is
    /// installed under it and its vermagic has it.
    fn prepare_for_modules(&self, cr: &CompileRoot, step: &Step) -> Result<bool, EngineError> {
        let restored = ScratchDir::new(self.opts.work_dir.join(RESTORE_DIR))?;
        let entry = build::restore_entry(
            self.opts.store,
            NODE,
            &self.keys.output.signature(),
            restored.path(),
            &STORED_ROLES,
        )?;
        let Some([image, _, config, symvers]) = entry.as_deref() else {
            return Ok(false);
        };
        let text = std::fs::read_to_string(config).map_err(|s| EngineError::io(config, s))?;
        if !prepared_tree_serves_modules(&text) {
            step.log("this kernel's configuration needs a compiled tree for its modules");
            return Ok(false);
        }
        step.log("preparing the kernel tree for the module build from the kernel's cache entry");
        self.clean_tree(cr, step)?;
        let copy = |from: &Path, to: &Path| {
            std::fs::copy(from, to)
                .map(|_| ())
                .map_err(|s| EngineError::io(to, s))
        };
        copy(config, &self.tree.join(".config"))?;
        self.make(
            cr,
            &["olddefconfig".into(), "modules_prepare".into()],
            Vec::new(),
            "make modules_prepare",
            step,
        )?;
        copy(symvers, &self.symvers())?;
        let release = release(&self.tree)?;
        if image_deb_release(image) != Some(&release) {
            step.log(format!(
                "the prepared tree is {release}, which is not the stored kernel: compiling it"
            ));
            return Ok(false);
        }
        self.record_state(TreeState::Modules)?;
        Ok(true)
    }

    /// The symbol versions of the last compile in the tree, which `make M=` reads.
    fn symvers(&self) -> PathBuf {
        self.tree.join("Module.symvers")
    }

    /// Whether the tree on disk is one a module of this kernel can be built against. The
    /// release is read as well as the record, because the module is packaged under it.
    fn serves_modules(&self) -> bool {
        matches!(self.state(), Some(TreeState::Modules | TreeState::Built))
            && self.symvers().exists()
            && release(&self.tree).is_ok_and(|r| r.ends_with(&self.localversion()))
    }

    /// How far the tree on disk is made for this kernel, or `None` when its source is
    /// another's or it was last configured as another.
    fn state(&self) -> Option<TreeState> {
        if !crate::signature::is_fresh(&self.tree, &self.keys.tree) {
            return None;
        }
        let recorded = std::fs::read_to_string(state_path(self.opts.work_dir)).ok()?;
        TreeState::ALL
            .into_iter()
            .find(|state| recorded == state_record(*state, &self.keys.linked.signature()))
    }

    /// Record that the tree is now `state` for this kernel.
    fn record_state(&self, state: TreeState) -> Result<(), EngineError> {
        let record = state_record(state, &self.keys.linked.signature());
        crate::publish::write(&state_path(self.opts.work_dir), record.as_bytes())
    }

    /// Leave the build's own device-tree sources in the tree, and none of another build's.
    ///
    /// The sources are an overlay: `git am` has already run, so a patch that touches the
    /// directory's `Makefile` keeps its change and the board's rule is added after it. When
    /// the sources differ from the recorded ones, the directory is first restored from the
    /// tree's `HEAD`, which has the patches.
    fn overlay_device_dts(&self, step: &Step) -> Result<(), EngineError> {
        let sources = self.opts.device_dts;
        let record = overlay_path(self.opts.work_dir);
        let installed = match std::fs::read_to_string(&record) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(EngineError::io(&record, e)),
        };
        let mut wanted = format!("{}\n", self.build.dt_dir);
        for (name, source) in self.build.device_dts.iter().zip(sources) {
            wanted.push_str(&format!("{name} {}\n", file_fingerprint(source)?));
        }
        let unchanged = match &installed {
            Some(installed) => !sources.is_empty() && *installed == wanted,
            None => sources.is_empty(),
        };
        if unchanged {
            return Ok(());
        }
        crate::publish::write(&record, OVERLAY_INCOMPLETE.as_bytes())?;
        if installed.is_some() {
            step.log("the device-tree sources changed: restoring the kernel's own");
            // Every vendor's directory, since the board's may have changed with it.
            let dts = Path::new("arch")
                .join(&self.build.kernel_arch)
                .join("boot/dts");
            crate::git::restore_dir(&self.tree, &dts)?;
        }
        if sources.is_empty() {
            return remove_record(&record);
        }
        install_device_dts(self.build, sources, &self.tree, step)?;
        crate::publish::write(&record, wanted.as_bytes())
    }

    /// Generate the fragment-merged `.config` (identical to the parity check's)
    /// and copy it into the tree as `.config`.
    fn configure(&self, cr: &CompileRoot, step: &Step) -> Result<(), EngineError> {
        self.clean_tree(cr, step)?;
        let inputs = kconfig::ConfigInputs {
            tree: &self.tree,
            arch: &self.build.kernel_arch,
            // Resolve the config in the same toolchain context the kernel compiles in,
            // so cross-toolchain-probed symbols (ARM64_BTI/E0PD/…) are resolved here and
            // `make bindeb-pkg` never prompts via an interactive oldconfig.
            cross_compile: self.env.cross_compile.as_deref(),
            base_defconfig: &self.kernel.base_defconfig,
            fragments: self.opts.fragments,
            cr,
        };
        let config_out = self.opts.work_dir.join("config-gen");
        let generated = kconfig::generate(&inputs, &config_out, step)?;
        for sym in &generated.unmet {
            step.emit(
                crate::event::Stream::Stderr,
                crate::event::LogOrigin::Stage,
                format!("warning: fragment symbol not in final .config: {sym}"),
            );
        }
        let src = config_out.join(".config");
        let dst = self.tree.join(".config");
        std::fs::copy(&src, &dst).map_err(|source| EngineError::io(&src, source))?;
        step.log(format!(
            "configured kernel .config ({} symbols) from {} fragments",
            generated.config.len(),
            self.opts.fragments.len()
        ));
        self.record_state(TreeState::Configured)
    }

    /// `make mrproper` the tree if a previous in-tree build left state behind.
    ///
    /// The `.config` is generated by an out-of-tree (`O=`) build so the same code can
    /// configure a *shared* verify-tree without dirtying it — but kbuild refuses an `O=`
    /// build whose source tree contains in-tree build output, and [`configure`](Self::configure)
    /// itself ends by copying the generated `.config` into the tree for `make bindeb-pkg`.
    /// So the second configure of any reused tree — a rebuild after a fragment edit, a
    /// resumed interrupted build — would fail with kbuild's "The source tree is not clean"
    /// unless the tree is reset first. The Tier-1 clone/patch work is still reused; only
    /// the build output is discarded, which a changed `.config` would have invalidated
    /// anyway.
    ///
    /// The tree stops being any [`TreeState`] here, so the record goes first. An
    /// interrupted run then leaves a tree that no module is linked against.
    fn clean_tree(&self, cr: &CompileRoot, step: &Step) -> Result<(), EngineError> {
        remove_record(&state_path(self.opts.work_dir))?;
        if !in_tree_build_state(self.build, &self.tree)
            .iter()
            .any(|p| p.exists())
        {
            return Ok(());
        }
        step.log("kernel tree contains a previous in-tree build — mrproper before configuring");
        self.make(cr, &["mrproper".into()], Vec::new(), "make mrproper", step)
    }

    /// Run `make bindeb-pkg` in the configured tree.
    fn package(&self, cr: &CompileRoot, step: &Step) -> Result<(), EngineError> {
        write_changelog_hook(self.opts.work_dir)?;
        let args = [
            "bindeb-pkg".to_string(),
            format!("KBUILD_IMAGE={}", self.build.kbuild_image),
            // `dpkg-checkbuilddeps` checks something this build checks elsewhere, and
            // better. Its oracle is a *dpkg database*, and the database it reads is the
            // cross root's — while what the root contains is decided by [`BUILD_DEPS`],
            // resolved and installed before `make` starts. So the gate can only disagree
            // with the declaration, and the declaration is the stronger statement: a
            // missing build-dependency fails at layer-staging time with the package given,
            // rather than here.
            //
            // The disagreement is not hypothetical. The generated `debian/control`
            // build-depends on `libssl-dev` unqualified — which resolves to the *target*
            // architecture — while the only openssl this build links is the one its host
            // tools (`sign-file`, `extract-cert`) use, and that is `libssl-dev:native`,
            // which the base includes. It also build-depends on `python3:native` and on
            // `gcc-<target-triple>`, neither of which this configuration invokes.
            // Satisfying any of them would mean multi-arch-enabling the root and
            // installing packages nothing reads.
            //
            // Unconditional, not cross-only: the root is a provisioned root on both paths,
            // so a native build reads exactly the same database and hits the same unmet
            // `python3:native`. Gating on `cross_compile` would leave an arm64 host
            // building an arm64 board failing a check about packages its compile never
            // opens.
            format!("DPKG_FLAGS={}", dpkg_flags()),
        ];
        let version = package_version_var(&self.tree, self.pin.revision)?;
        self.make(cr, &args, vec![version], "make bindeb-pkg", step)
    }
}

/// The text of the state record: the state and the kernel it is for.
fn state_record(state: TreeState, linked: &Signature) -> String {
    format!("{} {}\n", state.as_str(), linked.as_str())
}

/// The release of the kernel in `tree`, as kbuild last computed it. A module's directory,
/// its package name and its vermagic all have it.
///
/// # Errors
///
/// [`EngineError::Io`] for a tree no `make` has prepared.
pub(crate) fn release(tree: &Path) -> Result<String, EngineError> {
    let path = tree.join("include/config/kernel.release");
    let text = std::fs::read_to_string(&path).map_err(|s| EngineError::io(&path, s))?;
    Ok(text.trim().to_string())
}

/// Rebuild only the board DTB (`make <dt_dir>/<board>.dtb`) in the already-patched tree,
/// and stage it into `out_dir`. This is the bring-up fast path.
///
/// Prepares the source exactly as [`build_kernel`] does and installs the `device_dts`,
/// then compiles the one DTB instead of the whole kernel. The build system needs a
/// `.config` before it builds a DTB, so a tree without one for this kernel is configured
/// first. An edit to the board `.dts` therefore gives a flashable DTB in seconds.
///
/// Neither artifact cache tier applies. The output is one small file, and its input is a
/// source the developer is actively editing.
pub fn build_dtb(
    build: &ResolvedBuild,
    lock: &Lock,
    opts: &KernelOptions,
    env: &BuildEnv,
    sink: &dyn EventSink,
) -> Result<PathBuf, EngineError> {
    let stage = Stage::new(build, lock, opts, env, "dtb")?;
    let step = Step::start(sink, "dtb");
    stage.prepare_source(&step)?;
    stage.overlay_device_dts(&step)?;
    step.progress(40);

    let cr = stage.root(&step)?;
    if stage.state().is_none() {
        stage.configure(&cr, &step)?;
    }
    // `kernel_dtb` is already `<dt_dir>/<board>.dtb`, which is exactly how kbuild's
    // `%.dtb` rule refers to a DTB (relative to `arch/<arch>/boot/dts`).
    build::reject_unsafe_make_target("kernel_dtb", &build.kernel_dtb)?;
    stage.make(
        &cr,
        &["--".into(), build.kernel_dtb.clone()],
        Vec::new(),
        "make <board>.dtb",
        &step,
    )?;

    let built = dt_source_dir(build, &stage.tree)
        .join(Path::new(&build.kernel_dtb).file_name().unwrap_or_default());
    if !built.exists() {
        return Err(EngineError::ArtifactMissing {
            what: build.kernel_dtb.clone(),
            location: built.display().to_string(),
        });
    }
    let staged = stage_artifact(opts.out_dir, &built)?;
    step.log(format!("staged {}", staged.display()));
    step.progress(100);
    step.finish();
    Ok(staged)
}

/// The in-tree device-tree source directory for a build: `arch/<arch>/boot/dts/<dt_dir>`.
/// This is where `device_dts` sources land and where `kernel_dtb` is compiled, so both
/// the install and the [`build_dtb`] fast path derive their paths from it.
fn dt_source_dir(build: &ResolvedBuild, tree: &Path) -> PathBuf {
    tree.join("arch")
        .join(&build.kernel_arch)
        .join("boot")
        .join("dts")
        .join(&build.dt_dir)
}

/// Copy the board's loose device-tree sources into the kernel's DT dir and register
/// the board DTB with kbuild, so `bindeb-pkg` compiles and ships it like any in-tree
/// board.
///
/// Copy-into-tree rather than a standalone `dtc` run: a forked board `.dts`'s
/// `#include "<soc>.dtsi"` then resolves for free, and the DTB ships in the
/// `linux-image` deb with the kernel it was built against.
///
/// A source that would overwrite an existing in-tree file is refused
/// ([`EngineError::DeviceDtsShadowsUpstream`]) — that is a patch's job, not this
/// mechanism's. Only `.dts` sources are registered in the `Makefile`; a `.dtsi` is an
/// include, compiled through whatever `.dts` pulls it in.
fn install_device_dts(
    build: &ResolvedBuild,
    sources: &[PathBuf],
    tree: &Path,
    step: &Step,
) -> Result<(), EngineError> {
    if sources.is_empty() {
        return Ok(());
    }
    let dt_dir = dt_source_dir(build, tree);
    std::fs::create_dir_all(&dt_dir).map_err(|s| EngineError::io(&dt_dir, s))?;

    for src in sources {
        let name = crate::publish::file_name(src);
        let dest = dt_dir.join(&name);
        if dest.exists() {
            return Err(EngineError::DeviceDtsShadowsUpstream {
                src: src.display().to_string(),
                dest: dest.display().to_string(),
            });
        }
        std::fs::copy(src, &dest).map_err(|s| EngineError::io(src, s))?;
        if let Some(board) = name.strip_suffix(".dts") {
            register_dtb(&dt_dir, &format!("{board}.dtb"))?;
        }
    }
    step.log(format!(
        "installed {} device-tree source(s) into {}",
        sources.len(),
        dt_dir.display()
    ));
    Ok(())
}

/// Append `dtb-$(CONFIG_…) += <dtb>` to a DT directory's `Makefile`, idempotently.
///
/// The `CONFIG_` symbol is read from the Makefile's own first `dtb-$(CONFIG_…) +=`
/// rule rather than hardcoded per SoC vendor: whatever gates the neighbouring boards'
/// DTBs gates this board's too, which is the only correct answer and keeps the engine
/// vendor-agnostic. A tree with no such rule cannot build the DTB, so that is an error
/// rather than a silently-ignored append.
fn register_dtb(dt_dir: &Path, dtb: &str) -> Result<(), EngineError> {
    let makefile = dt_dir.join("Makefile");
    let content = std::fs::read_to_string(&makefile).map_err(|s| EngineError::io(&makefile, s))?;

    // Idempotent: a reused or already-registered tree is left untouched. Scanning
    // every line (not just `dtb-` ones) also catches a rule split over `\`
    // continuations.
    if content
        .lines()
        .any(|line| line.split_whitespace().any(|tok| tok == dtb))
    {
        return Ok(());
    }
    let symbol = dtb_config_symbol(&content)
        .ok_or_else(|| EngineError::DeviceDtsNoMakefileRule {
            makefile: makefile.display().to_string(),
            dtb: dtb.to_string(),
        })?
        .to_string();
    let mut out = content;
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&format!("dtb-$({symbol}) += {dtb}\n"));
    std::fs::write(&makefile, out).map_err(|s| EngineError::io(&makefile, s))?;
    Ok(())
}

/// The `CONFIG_` symbol guarding DTB builds in a DT directory's `Makefile`, taken from
/// its first `dtb-$(CONFIG_…) +=` rule (e.g. `CONFIG_ARCH_ROCKCHIP`). Pure, so the
/// parse is unit-testable against real Makefile shapes.
fn dtb_config_symbol(makefile: &str) -> Option<&str> {
    makefile.lines().find_map(|line| {
        let rest = line.trim_start().strip_prefix("dtb-$(")?;
        let (symbol, _) = rest.split_once(')')?;
        symbol.starts_with("CONFIG_").then_some(symbol)
    })
}

/// The paths whose presence makes kbuild call a source tree "not clean" — exactly the
/// three `outputmakefile` tests. All are outputs of an *in-tree* build.
fn in_tree_build_state(build: &ResolvedBuild, tree: &Path) -> [PathBuf; 3] {
    [
        tree.join(".config"),
        tree.join("include").join("config"),
        tree.join("arch")
            .join(&build.kernel_arch)
            .join("include")
            .join("generated"),
    ]
}

/// The program that dates the generated `debian/changelog` from `SOURCE_DATE_EPOCH`.
/// The kernel's `mkdebian` writes the wall clock into it and reads no variable, and
/// every package the kernel builds ships the file.
const CHANGELOG_DATE_HOOK: &str = include_str!("kernel-changelog-date.sh");

/// Where [`Stage::package`] writes [`CHANGELOG_DATE_HOOK`]: the work dir, beside the tree.
const CHANGELOG_DATE_HOOK_NAME: &str = "boot2deb-changelog-date.sh";

/// Write [`CHANGELOG_DATE_HOOK`] into `dir` as an executable, where [`dpkg_flags`]
/// refers to it.
fn write_changelog_hook(dir: &Path) -> Result<(), EngineError> {
    use std::os::unix::fs::PermissionsExt;
    let hook = dir.join(CHANGELOG_DATE_HOOK_NAME);
    std::fs::write(&hook, CHANGELOG_DATE_HOOK).map_err(|s| EngineError::io(&hook, s))?;
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))
        .map_err(|s| EngineError::io(&hook, s))
}

/// The `DPKG_FLAGS` `make bindeb-pkg` hands `dpkg-buildpackage`.
///
/// `-d` skips the build-dependency check (see [`Stage::package`]). The init hook runs
/// [`CHANGELOG_DATE_HOOK`], after the changelog is generated and before any package
/// installs it.
///
/// Every flag is one word. The kernel's makefile expands `DPKG_FLAGS` unquoted into a
/// shell command, so a space would split a flag in two. The hook is therefore an
/// executable run by its own path, relative to the tree `dpkg-buildpackage` runs in, and
/// no host path passes through that word splitting.
fn dpkg_flags() -> String {
    format!("-d --hook-init=../{CHANGELOG_DATE_HOOK_NAME}")
}

/// The image and the headers package `bindeb-pkg` left beside the tree, in the work dir.
fn collect(work_dir: &Path) -> Result<[PathBuf; 2], EngineError> {
    let names = deb_names(work_dir)?;
    let find = |prefix: &str| {
        pick_deb(&names, prefix)
            .map(|name| work_dir.join(name))
            .ok_or_else(|| EngineError::ArtifactMissing {
                what: format!("{prefix}* .deb"),
                location: work_dir.display().to_string(),
            })
    };
    Ok([find("linux-image-")?, find("linux-headers-")?])
}

/// The Debian `LOCALVERSION` suffix, `-<revision>-<arch>` (`-1-arm64`), from the lock's
/// [`KernelPin::revision`](boot2deb_core::lock::KernelPin::revision). The release it
/// completes is part of the kernel's package names, so a new revision installs beside
/// the last.
fn localversion(build: &ResolvedBuild, revision: u32) -> String {
    format!("-{revision}-{}", build.arch)
}

/// The Debian version of every package the kernel in `tree` builds,
/// `<version>-<revision>` (`7.4.0-2`).
///
/// The version is the source's own, from the head of its `Makefile`, so a Linux-libre
/// tree gives `7.4.0-gnu`. A release candidate's `-rc1` is written `~rc1`, which sorts
/// before the release. The revision is the lock's
/// [`KernelPin::revision`](boot2deb_core::lock::KernelPin::revision).
///
/// # Errors
///
/// [`EngineError::Io`] for an unreadable `Makefile`, and
/// [`EngineError::ArtifactMissing`] for one that states no `VERSION`.
pub fn deb_version(tree: &Path, revision: u32) -> Result<String, EngineError> {
    let makefile = tree.join("Makefile");
    let text = std::fs::read_to_string(&makefile).map_err(|s| EngineError::io(&makefile, s))?;
    let version = makefile_version(&text).ok_or_else(|| EngineError::ArtifactMissing {
        what: "the kernel version (`VERSION =`)".into(),
        location: makefile.display().to_string(),
    })?;
    // The separator before `rcN` alone: a `-gnu` or another suffix keeps its hyphen, as
    // the kernel's own packaging script leaves it.
    let version = match version.find("-rc") {
        Some(at) if version[at + 3..].starts_with(|c: char| c.is_ascii_digit()) => {
            format!("{}~{}", &version[..at], &version[at + 1..])
        }
        _ => version,
    };
    Ok(format!("{version}-{revision}"))
}

/// `KERNELVERSION` as a kernel `Makefile` composes it from the four assignments at its
/// head, or `None` where it assigns no `VERSION`.
fn makefile_version(makefile: &str) -> Option<String> {
    let field = |name: &str| {
        makefile.lines().find_map(|line| {
            let (key, value) = line.split_once('=')?;
            (key.trim_end() == name).then(|| value.trim())
        })
    };
    let mut version = field("VERSION").filter(|v| !v.is_empty())?.to_string();
    for part in ["PATCHLEVEL", "SUBLEVEL"] {
        match field(part) {
            Some(value) if !value.is_empty() => {
                version.push('.');
                version.push_str(value);
            }
            _ => break,
        }
    }
    version.push_str(field("EXTRAVERSION").unwrap_or_default());
    Some(version)
}

/// The variable that gives the kernel's packages their [`deb_version`].
///
/// Without it `mkdebian` numbers them from the tree's `.version` file, a count of the
/// builds in that tree which starts at 1. `debian/rules` then takes the revision back out
/// of this version and passes it to the compile as `KBUILD_BUILD_VERSION`, overriding the
/// environment's. So this one variable decides the `#N` of `uname -v` too.
pub(crate) fn package_version_var(
    tree: &Path,
    revision: u32,
) -> Result<(String, String), EngineError> {
    Ok(("KDEB_PKGVERSION".to_string(), deb_version(tree, revision)?))
}

/// The reproducibility + packaging env passed to `make bindeb-pkg`. Pure so the
/// mapping is testable. `CROSS_COMPILE` is added separately (it is a host/target
/// fact, not a kbuild constant). Exposed so the out-of-tree module node builds its
/// `make M=` against the same `ARCH`/`SOURCE_DATE_EPOCH` as the kernel it links into.
///
/// `trees` are the absolute source trees the invocation compiles: the kernel tree, plus
/// an out-of-tree module's own. Each is mapped to `.` in the debug information the
/// compiler writes, through `KCFLAGS` and `KAFLAGS`. The linker's build ID is a hash
/// that covers that debug information. With the work directory's absolute path in it,
/// each work directory gives every module and the kernel image a build ID of its own.
/// Nothing they execute differs.
///
/// `revision` is the lock's [`KernelPin::revision`](boot2deb_core::lock::KernelPin::revision).
/// As `KBUILD_BUILD_VERSION` it is the `#N` of `uname -v`, matching the `N` of the
/// release. A packaging run takes that number from the packages' version instead, which
/// [`deb_version`] ends in the same revision.
pub fn kbuild_env(
    build: &ResolvedBuild,
    source_date_epoch: Option<u64>,
    revision: u32,
    trees: &[&Path],
) -> Vec<(String, String)> {
    let (maintainer_name, maintainer_email) = build::DEB_MAINTAINER
        .trim_end_matches('>')
        .split_once(" <")
        .expect("the maintainer constant is `name <address>`");
    let mut env = vec![
        ("ARCH".to_string(), build.kernel_arch.clone()),
        ("KDEB_CHANGELOG_DIST".to_string(), "stable".to_string()),
        // The kernel packages itself, so it needs the compressor stated the same way
        // [`write_deb`](crate::build::write_deb) states it. Left unset, the
        // kernel's `debian/rules` expands `-Z$(KDEB_COMPRESS)` to nothing and
        // `dh_builddeb` falls through to whatever the host distro patched into its
        // `dpkg` default — `xz` on Debian, `zstd` on Ubuntu-derived. These are the
        // largest `.deb`s in the image, so it is where inheriting would leak furthest.
        // The type alone suffices: `dpkg-deb`'s own default level for `xz` is 6, which
        // is [`DEB_COMPRESS_LEVEL`](crate::build::DEB_COMPRESS_LEVEL).
        (
            "KDEB_COMPRESS".to_string(),
            crate::build::DEB_COMPRESSOR.to_string(),
        ),
        ("KBUILD_BUILD_USER".to_string(), "boot2deb".to_string()),
        ("KBUILD_BUILD_HOST".to_string(), "boot2deb".to_string()),
        // The packages' `Maintainer`, which `mkdebian` otherwise composes from the two
        // above.
        ("DEBFULLNAME".to_string(), maintainer_name.to_string()),
        ("DEBEMAIL".to_string(), maintainer_email.to_string()),
        ("KBUILD_BUILD_VERSION".to_string(), revision.to_string()),
    ];
    if let Some(epoch) = source_date_epoch {
        env.push(("SOURCE_DATE_EPOCH".to_string(), epoch.to_string()));
        // kbuild dates the version string (`uname -v`), the built-in initramfs and the
        // `kheaders` archive from its own variable, and falls back to the wall clock
        // without it. `SOURCE_DATE_EPOCH` alone affects none of the three.
        env.push((
            "KBUILD_BUILD_TIMESTAMP".to_string(),
            boot2deb_core::datetime::format_date_c(epoch),
        ));
    }
    if !trees.is_empty() {
        // One flag set for C and assembler alike: a `.S` file contains debug line
        // information too, and the build ID covers it the same way.
        let maps = trees
            .iter()
            .map(|tree| format!("-fdebug-prefix-map={}=.", tree.display()))
            .collect::<Vec<_>>()
            .join(" ");
        env.push(("KCFLAGS".to_string(), maps.clone()));
        env.push(("KAFLAGS".to_string(), maps));
    }
    env
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        build_of, cross_build_env, git_repo, kernel_files, lock_of, null_step, rk1_build, rk1_lock,
        UnusedSandbox,
    };

    /// A recipe with a board device tree of its own.
    const DEVICE_DTS: &str = "h96-max-m9/media-accel";

    /// Options for a build of files alone, which reaches no command.
    fn options<'a>(
        work_dir: &'a Path,
        fragments: &'a [PathBuf],
        device_dts: &'a [PathBuf],
    ) -> KernelOptions<'a> {
        KernelOptions {
            source: "",
            patches: None,
            fragments,
            device_dts,
            work_dir,
            cross: &UnusedSandbox,
            out_dir: work_dir,
            store: None,
        }
    }

    /// Each input reaches the keys of what it changes, and only those: the pins the
    /// source, the configuration what a module links to, the device trees the packages.
    #[test]
    fn each_input_moves_the_keys_of_what_it_reaches() {
        let tmp = tempfile::tempdir().unwrap();
        let build = build_of(DEVICE_DTS);
        let lock = lock_of(DEVICE_DTS);
        let (fragments, device_dts) = kernel_files(&build);
        let env = cross_build_env();
        let base = keys(&build, &lock, &fragments, &device_dts, None, &env).unwrap();
        // Which of the tree, linked and output keys differ from the base's.
        let moved = |k: KernelKeys| {
            [
                k.tree.signature() != base.tree.signature(),
                k.linked.signature() != base.linked.signature(),
                k.output.signature() != base.output.signature(),
            ]
        };
        let with_lock = |edit: &dyn Fn(&mut Lock)| {
            let mut lock = lock.clone();
            edit(&mut lock);
            moved(keys(&build, &lock, &fragments, &device_dts, None, &env).unwrap())
        };
        assert_eq!(with_lock(&|_| {}), [false; 3]);
        assert_eq!(
            with_lock(&|l| l.kernel.as_mut().unwrap().commit = "0".repeat(40)),
            [true; 3]
        );
        assert_eq!(
            with_lock(&|l| {
                let patches = l.kernel.as_mut().unwrap().patches.as_mut();
                patches.unwrap().sha256 = "0".repeat(64);
            }),
            [true; 3]
        );
        // The patches are the same wherever they are fetched from, and the source is the
        // same by whatever name the commit was found.
        assert_eq!(
            with_lock(&|l| l.patches.as_mut().unwrap().commit = "0".repeat(40)),
            [false; 3]
        );
        assert_eq!(
            with_lock(&|l| l.kernel.as_mut().unwrap().reference = "v7.4.1".into()),
            [false; 3]
        );
        // The revision is in the release, and in no source file.
        assert_eq!(
            with_lock(&|l| l.kernel.as_mut().unwrap().revision += 1),
            [false, true, true]
        );

        // A fragment's content changes the `.config`; a device tree only the packages.
        let edited = |files: &[PathBuf]| {
            let mut files = files.to_vec();
            let copy = tmp.path().join("edited");
            std::fs::write(&copy, "edited\n").unwrap();
            files[0] = copy;
            files
        };
        let k = keys(&build, &lock, &edited(&fragments), &device_dts, None, &env);
        assert_eq!(moved(k.unwrap()), [false, true, true]);
        let k = keys(&build, &lock, &fragments, &edited(&device_dts), None, &env);
        assert_eq!(moved(k.unwrap()), [false, false, true]);

        // Another compiler.
        let env = BuildEnv {
            toolchain_id: "cross-b".into(),
            ..cross_build_env()
        };
        let k = keys(&build, &lock, &fragments, &device_dts, None, &env);
        assert_eq!(moved(k.unwrap()), [false, true, true]);
    }

    /// A build from a patches checkout takes its tree key from the patches on disk, so an
    /// edit to one makes another tree. A checkout without the series has no key at all.
    #[test]
    fn a_co_development_build_is_keyed_by_the_patches_on_disk() {
        let build = rk1_build();
        let (fragments, dts) = kernel_files(&build);
        let checkout = tempfile::tempdir().unwrap();
        let (lock, env) = (rk1_lock(), cross_build_env());
        let tree = |dev| {
            let keys = keys(&build, &lock, &fragments, &dts, dev, &env)?;
            Ok::<_, EngineError>(keys.tree.signature())
        };
        assert!(tree(Some(checkout.path())).is_err());

        let write = |path: &str, text: &str| {
            let path = checkout.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("series/rk3588-accel.toml", "kernel = [\"k/0001.patch\"]\n");
        write("k/0001.patch", "one");
        let first = tree(Some(checkout.path())).unwrap();
        assert_ne!(first, tree(None).unwrap());
        write("k/0001.patch", "two");
        assert_ne!(first, tree(Some(checkout.path())).unwrap());
    }

    /// The digest the lock records covers the names, the order and the contents of the
    /// kernel's files.
    #[test]
    fn the_config_digest_covers_names_order_and_contents() {
        let mut build = build_of(DEVICE_DTS);
        let (mut fragments, device_dts) = kernel_files(&build);
        let digest = |build: &ResolvedBuild, fragments: &[PathBuf], device_dts: &[PathBuf]| {
            config_digest(build, fragments, device_dts)
                .unwrap()
                .unwrap()
        };
        let base = digest(&build, &fragments, &device_dts);
        assert_eq!(base.len(), 64);
        assert_eq!(base, digest(&build, &fragments, &device_dts));

        let tmp = tempfile::tempdir().unwrap();
        let edited = tmp.path().join("edited.dts");
        std::fs::write(&edited, "edited").unwrap();
        let mut other_dts = device_dts.clone();
        other_dts[0] = edited;
        assert_ne!(base, digest(&build, &fragments, &other_dts));

        fragments.swap(0, 1);
        assert_ne!(base, digest(&build, &fragments, &device_dts));
        fragments.swap(0, 1);
        build.device_dts[0].push('x');
        assert_ne!(base, digest(&build, &fragments, &device_dts));

        // A kernel from the archive has no configuration of its own.
        let distro = build_of("asus-c201/forky");
        assert_eq!(config_digest(&distro, &[], &[]).unwrap(), None);
    }

    #[test]
    fn stale_higher_versioned_debs_cannot_survive_the_precompile_sweep() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        // Leftovers from a build at higher pins, exactly where bindeb-pkg drops them.
        for stale in [
            "linux-image-7.1.2-1-arm64_7.1.2-1_arm64.deb",
            "linux-headers-7.1.2-1-arm64_7.1.2-1_arm64.deb",
            "linux-libc-dev_7.1.2-1_arm64.deb",
        ] {
            std::fs::write(work.join(stale), b"stale").unwrap();
        }
        // The sweep build_kernel runs before compile...
        build::purge_stage_debs(&work, KERNEL_DEB_PREFIXES).unwrap();
        // ...then the compile writes the current build's outputs...
        for fresh in [
            "linux-image-7.1.1-1-arm64_7.1.1-1_arm64.deb",
            "linux-headers-7.1.1-1-arm64_7.1.1-1_arm64.deb",
        ] {
            std::fs::write(work.join(fresh), b"fresh").unwrap();
        }
        // ...and collect can only pick those, not a higher-versioned leftover.
        assert_eq!(
            collect(&work).unwrap(),
            [
                work.join("linux-image-7.1.1-1-arm64_7.1.1-1_arm64.deb"),
                work.join("linux-headers-7.1.1-1-arm64_7.1.1-1_arm64.deb"),
            ]
        );
    }

    #[test]
    fn in_tree_build_state_matches_kbuilds_cleanliness_test() {
        let tmp = tempfile::tempdir().unwrap();
        let tree = tmp.path();
        let build = rk1_build();
        // A freshly-cloned tree contains none of the three, so `clean_tree`
        // returns before it asks for a build root — which is what lets this test run
        // without provisioning one.
        assert!(!in_tree_build_state(&build, tree).iter().any(|p| p.exists()));

        // Each of kbuild's three markers, alone, makes the tree dirty. `configure`
        // itself creates the first by copying the generated `.config` in, which is why
        // a reused tree must be reset before the next out-of-tree config build.
        let markers = in_tree_build_state(&build, tree);
        assert_eq!(markers[0], tree.join(".config"));
        assert_eq!(markers[1], tree.join("include/config"));
        assert_eq!(markers[2], tree.join("arch/arm64/include/generated"));
        for marker in &markers {
            if let Some(parent) = marker.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(marker, "x").unwrap();
            assert!(
                in_tree_build_state(&build, tree).iter().any(|p| p.exists()),
                "{} must mark the tree dirty",
                marker.display()
            );
            std::fs::remove_file(marker).unwrap();
        }
    }

    #[test]
    fn dtb_config_symbol_reads_the_dirs_own_guard() {
        let rockchip = "# SPDX\ndtb-$(CONFIG_ARCH_ROCKCHIP) += rk3576-evb1-v10.dtb\n";
        assert_eq!(dtb_config_symbol(rockchip), Some("CONFIG_ARCH_ROCKCHIP"));
        // Another vendor's dir yields that vendor's symbol — nothing is hardcoded.
        assert_eq!(
            dtb_config_symbol("dtb-$(CONFIG_ARCH_SUNXI) += sun50i.dtb\n"),
            Some("CONFIG_ARCH_SUNXI")
        );
        // Leading whitespace is tolerated; a non-CONFIG variable is not a guard.
        assert_eq!(
            dtb_config_symbol("  dtb-$(CONFIG_X) += a.dtb"),
            Some("CONFIG_X")
        );
        assert_eq!(dtb_config_symbol("dtb-$(FOO) += a.dtb\n"), None);
        assert_eq!(dtb_config_symbol("subdir-y += rockchip\n"), None);
    }

    #[test]
    fn register_dtb_appends_once_and_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let makefile = dir.join("Makefile");
        std::fs::write(
            &makefile,
            "dtb-$(CONFIG_ARCH_ROCKCHIP) += rk3576-evb1-v10.dtb\n",
        )
        .unwrap();

        register_dtb(dir, "rk3576-h96-max-m9.dtb").unwrap();
        let after = std::fs::read_to_string(&makefile).unwrap();
        assert!(after.contains("dtb-$(CONFIG_ARCH_ROCKCHIP) += rk3576-h96-max-m9.dtb"));
        assert!(
            after.contains("rk3576-evb1-v10.dtb"),
            "upstream rules are preserved"
        );

        // A reused tree must not accumulate duplicate rules.
        register_dtb(dir, "rk3576-h96-max-m9.dtb").unwrap();
        let again = std::fs::read_to_string(&makefile).unwrap();
        assert_eq!(after, again);
        assert_eq!(again.matches("rk3576-h96-max-m9.dtb").count(), 1);
    }

    #[test]
    fn register_dtb_needs_a_rule_to_model_and_a_final_newline() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        // A Makefile with no `dtb-$(CONFIG_…)` rule gives nothing to model the entry on.
        std::fs::write(dir.join("Makefile"), "subdir-y += foo\n").unwrap();
        assert!(matches!(
            register_dtb(dir, "board.dtb"),
            Err(EngineError::DeviceDtsNoMakefileRule { .. })
        ));
        // A Makefile whose last line lacks a newline still gets a well-formed rule.
        std::fs::write(dir.join("Makefile"), "dtb-$(CONFIG_A) += a.dtb").unwrap();
        register_dtb(dir, "board.dtb").unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("Makefile")).unwrap(),
            "dtb-$(CONFIG_A) += a.dtb\ndtb-$(CONFIG_A) += board.dtb\n"
        );
    }

    #[test]
    fn install_device_dts_copies_sources_and_refuses_to_shadow_upstream() {
        let tmp = tempfile::tempdir().unwrap();
        let tree = tmp.path().join("linux");
        let build = rk1_build();
        let dt_dir = dt_source_dir(&build, &tree);
        std::fs::create_dir_all(&dt_dir).unwrap();
        std::fs::write(
            dt_dir.join("Makefile"),
            "dtb-$(CONFIG_ARCH_ROCKCHIP) += up.dtb\n",
        )
        .unwrap();
        std::fs::write(dt_dir.join("upstream.dts"), "/* in-tree */\n").unwrap();

        let src_dir = tmp.path().join("cfg");
        std::fs::create_dir_all(&src_dir).unwrap();
        let dtsi = src_dir.join("board-common.dtsi");
        let dts = src_dir.join("board.dts");
        std::fs::write(&dtsi, "/* common */\n").unwrap();
        std::fs::write(&dts, "/* board */\n").unwrap();

        let step = null_step();
        install_device_dts(&build, &[dtsi, dts], &tree, &step).unwrap();

        // Both sources land in the DT dir; only the `.dts` gets a build rule (a `.dtsi`
        // is compiled through whatever includes it).
        assert!(dt_dir.join("board-common.dtsi").exists());
        assert!(dt_dir.join("board.dts").exists());
        let makefile = std::fs::read_to_string(dt_dir.join("Makefile")).unwrap();
        assert!(makefile.contains("dtb-$(CONFIG_ARCH_ROCKCHIP) += board.dtb"));
        assert!(!makefile.contains("board-common.dtb"));

        // Only the suffix is rewritten, wherever else the name contains `.dts`.
        let odd = src_dir.join("board.dts-v2.dts");
        std::fs::write(&odd, "/* v2 */\n").unwrap();
        install_device_dts(&build, &[odd], &tree, &step).unwrap();
        let makefile = std::fs::read_to_string(dt_dir.join("Makefile")).unwrap();
        assert!(makefile.contains("+= board.dts-v2.dtb\n"), "{makefile}");

        // An empty source list is the upstream-DTB case: nothing is touched.
        let untouched = std::fs::read_to_string(dt_dir.join("Makefile")).unwrap();
        install_device_dts(&build, &[], &tree, &step).unwrap();
        assert_eq!(
            untouched,
            std::fs::read_to_string(dt_dir.join("Makefile")).unwrap()
        );

        // A source colliding with an in-tree file is refused: editing upstream DT is a
        // patch's job, and clobbering it would hide the drift.
        let shadow = src_dir.join("upstream.dts");
        std::fs::write(&shadow, "/* mine */\n").unwrap();
        assert!(matches!(
            install_device_dts(&build, &[shadow], &tree, &step),
            Err(EngineError::DeviceDtsShadowsUpstream { .. })
        ));
        assert_eq!(
            std::fs::read_to_string(dt_dir.join("upstream.dts")).unwrap(),
            "/* in-tree */\n",
            "the upstream source is left intact"
        );
    }

    /// The release suffix is the lock's revision and the arch, so a re-pinned kernel at
    /// revision 2 is a different release, and different packages, from revision 1.
    #[test]
    fn localversion_is_the_lock_revision_and_the_arch() {
        assert_eq!(localversion(&rk1_build(), 1), "-1-arm64");
        assert_eq!(localversion(&rk1_build(), 2), "-2-arm64");
    }

    /// The Debian revision the packages are versioned with is the lock's, so the deb
    /// version `<version>-<N>` moves with the release `<version>-<N>-<arch>`.
    #[test]
    fn kbuild_build_version_is_the_lock_revision() {
        let env = kbuild_env(&rk1_build(), None, 3, &[]);
        assert!(env.contains(&("KBUILD_BUILD_VERSION".to_string(), "3".to_string())));
    }

    /// Every compiled tree is mapped out of the debug information, for C and assembler
    /// alike. The build ID hashes that information, so one unmapped absolute path makes
    /// two builds of a lock in different directories disagree on every module.
    #[test]
    fn kbuild_env_maps_each_compiled_tree_out_of_the_debug_info() {
        let env = kbuild_env(
            &rk1_build(),
            None,
            1,
            &[Path::new("/work/linux"), Path::new("/work/kmod/aic8800")],
        );
        let want = "-fdebug-prefix-map=/work/linux=. -fdebug-prefix-map=/work/kmod/aic8800=.";
        for var in ["KCFLAGS", "KAFLAGS"] {
            assert!(
                env.contains(&(var.to_string(), want.to_string())),
                "{var}: {env:?}"
            );
        }
    }

    /// The hook, run the way `dpkg-buildpackage` runs it, rewrites exactly the date of a
    /// `mkdebian`-shaped changelog, and fails on a changelog it cannot find a trailer in.
    #[test]
    fn the_changelog_hook_dates_the_generated_changelog_from_the_epoch() {
        let tmp = tempfile::tempdir().unwrap();
        let tree = tmp.path().join("linux");
        std::fs::create_dir_all(tree.join("debian")).unwrap();
        write_changelog_hook(tmp.path()).unwrap();
        // The shape the kernel's `mkdebian` writes, dated by the wall clock.
        let generated = "linux-upstream (7.2.8-1) stable; urgency=low\n\n  \
                         * Custom built Linux kernel.\n\n \
                         -- boot2deb <boot2deb@boot2deb>  Sat, 26 Sep 2026 17:19:34 +0000\n";
        std::fs::write(tree.join("debian/changelog"), generated).unwrap();
        // `dpkg_flags` gives the hook's path in the tree, as the init hook runs it. The
        // makefile word-splits the flags, so the hook's flag must be one word.
        let flags = dpkg_flags();
        let command = flags.strip_prefix("-d --hook-init=").unwrap();
        assert!(!command.contains(char::is_whitespace), "{flags}");
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(command)
            .current_dir(&tree)
            .env("SOURCE_DATE_EPOCH", "1790347034")
            .status()
            .unwrap();
        assert!(status.success());
        let dated = std::fs::read_to_string(tree.join("debian/changelog")).unwrap();
        assert_eq!(
            dated,
            generated.replace("Sat, 26 Sep 2026 17:19:34", "Fri, 25 Sep 2026 14:37:14")
        );

        // A trailer the hook cannot find fails the build rather than passing unchanged.
        std::fs::write(tree.join("debian/changelog"), "no trailer\n").unwrap();
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(command)
            .current_dir(&tree)
            .env("SOURCE_DATE_EPOCH", "1790347034")
            .status()
            .unwrap();
        assert!(!status.success());
    }

    /// Write a tree whose `Makefile` starts with `head`, and return its package version
    /// at `revision`.
    fn version_of(head: &str, revision: u32) -> Result<String, EngineError> {
        let tmp = tempfile::tempdir().unwrap();
        let makefile = format!(
            "# SPDX-License-Identifier: GPL-2.0\n{head}NAME = Baby Opossum Posse\n\n\
             KERNELVERSION = $(VERSION)$(if $(PATCHLEVEL),.$(PATCHLEVEL))\n"
        );
        std::fs::write(tmp.path().join("Makefile"), makefile).unwrap();
        deb_version(tmp.path(), revision)
    }

    const V74: &str = "VERSION = 7\nPATCHLEVEL = 4\nSUBLEVEL = 0\nEXTRAVERSION =\n";

    /// The packages' version contains the source's version and the lock's revision, and
    /// `apt` upgrades from one revision to the next.
    #[test]
    fn deb_version_is_the_source_version_and_the_lock_revision() {
        use boot2deb_core::debdep::compare_versions;
        assert_eq!(version_of(V74, 1).unwrap(), "7.4.0-1");
        assert_eq!(version_of(V74, 2).unwrap(), "7.4.0-2");
        assert_eq!(
            compare_versions("7.4.0-2", "7.4.0-10"),
            std::cmp::Ordering::Less
        );

        let with = |extra: &str| V74.replace("EXTRAVERSION =", &format!("EXTRAVERSION = {extra}"));
        // A release candidate sorts before its release.
        let rc = version_of(&with("-rc3"), 1).unwrap();
        assert_eq!(rc, "7.4.0~rc3-1");
        assert_eq!(compare_versions(&rc, "7.4.0-1"), std::cmp::Ordering::Less);
        // Linux-libre's suffix is part of the version.
        assert_eq!(version_of(&with("-gnu"), 4).unwrap(), "7.4.0-gnu-4");

        // A Makefile that states no version is an error, not a version without one.
        assert!(matches!(
            version_of("PATCHLEVEL = 4\n", 1),
            Err(EngineError::ArtifactMissing { .. })
        ));
    }

    /// `debian/rules` takes the text after the last `-` of the package version and hands
    /// it to the compile as `KBUILD_BUILD_VERSION`, the `#N` of `uname -v`. For every
    /// form of the version that text is the lock's revision.
    #[test]
    fn the_revision_debian_rules_extracts_is_the_locks() {
        for extra in ["", "-rc3", "-gnu"] {
            let head = V74.replace("EXTRAVERSION =", &format!("EXTRAVERSION = {extra}"));
            let version = version_of(&head, 12).unwrap();
            assert_eq!(version.rsplit_once('-').unwrap().1, "12", "{version}");
        }
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("Makefile"), V74).unwrap();
        assert_eq!(
            package_version_var(tmp.path(), 12).unwrap(),
            ("KDEB_PKGVERSION".to_string(), "7.4.0-12".to_string())
        );
    }

    /// The kernel's packages have the maintainer every other package of a build has.
    #[test]
    fn the_kernel_debs_have_the_shared_maintainer() {
        let env = kbuild_env(&rk1_build(), None, 1, &[]);
        let get = |key: &str| env.iter().find(|(k, _)| k == key).unwrap().1.as_str();
        assert_eq!(
            format!("{} <{}>", get("DEBFULLNAME"), get("DEBEMAIL")),
            build::DEB_MAINTAINER
        );
    }

    /// An absent tree has no date to read. A tree whose locked commit cannot be read is
    /// an error, since the caller would otherwise build with the wall clock.
    #[test]
    fn an_unreadable_commit_date_is_an_error_and_an_absent_tree_is_not() {
        let work = tempfile::tempdir().unwrap();
        let mut lock = rk1_lock();
        assert_eq!(source_date_epoch(work.path(), &lock).unwrap(), None);

        let tree = tree_dir(work.path());
        std::fs::create_dir_all(&tree).unwrap();
        let commit = crate::test_support::git_repo(&tree, 1_700_000_000);
        assert!(source_date_epoch(work.path(), &lock).is_err());

        lock.kernel.as_mut().unwrap().commit = commit;
        assert_eq!(
            source_date_epoch(work.path(), &lock).unwrap(),
            Some(1_700_000_000)
        );
    }

    /// The state on disk is this kernel's only for the source and the configuration it was
    /// recorded for, and a module needs more of the tree than a device tree does.
    #[test]
    fn a_tree_is_what_was_recorded_for_its_own_kernel_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        let build = rk1_build();
        let (mut fragments, dts) = kernel_files(&build);
        let edited = tmp.path().join("fragment");
        std::fs::copy(&fragments[0], &edited).unwrap();
        fragments[0] = edited.clone();
        let opts = options(&work, &fragments, &dts);
        let env = cross_build_env();
        let lock = rk1_lock();
        let mut next = lock.clone();
        next.kernel.as_mut().unwrap().revision += 1;
        let stage = |lock| Stage::new(&build, lock, &opts, &env, NODE).unwrap();
        let one = stage(&lock);

        // Cloned and stamped, with a symbol table from some compile, but no state recorded.
        std::fs::create_dir_all(&one.tree).unwrap();
        crate::signature::write_manifest(&one.tree, &one.keys.tree).unwrap();
        std::fs::write(one.symvers(), "").unwrap();
        let release = one.tree.join("include/config/kernel.release");
        std::fs::create_dir_all(release.parent().unwrap()).unwrap();
        std::fs::write(&release, format!("7.4.0{}\n", one.localversion())).unwrap();
        assert_eq!(one.state(), None);

        for (state, serves) in [
            (TreeState::Configured, false),
            (TreeState::Modules, true),
            (TreeState::Built, true),
        ] {
            one.record_state(state).unwrap();
            assert_eq!(one.state(), Some(state));
            assert_eq!(one.serves_modules(), serves, "{state:?}");
        }

        // A `make` that left another release would have the module packaged for it.
        std::fs::write(&release, "7.4.0+\n").unwrap();
        assert!(!one.serves_modules());
        std::fs::write(&release, format!("7.4.0{}\n", one.localversion())).unwrap();
        assert!(one.serves_modules());

        // The source is the same for a new revision; the release is not.
        let two = stage(&next);
        assert_eq!(one.keys.tree.signature(), two.keys.tree.signature());
        assert_eq!(two.state(), None);
        // An edited fragment changes the `.config` the tree would have.
        std::fs::write(&edited, "CONFIG_A=n\n").unwrap();
        assert_eq!(stage(&lock).state(), None);

        // A symbol table that is gone leaves nothing to link against.
        std::fs::remove_file(one.symvers()).unwrap();
        assert!(!one.serves_modules());
        // Removing the record is harmless twice.
        remove_record(&state_path(&work)).unwrap();
        remove_record(&state_path(&work)).unwrap();
        assert_eq!(one.state(), None);
    }

    /// Every `make` states the release suffix, and before a `--` that ends the options.
    #[test]
    fn every_make_of_a_kernel_has_its_release_suffix() {
        let build = rk1_build();
        let (fragments, dts) = kernel_files(&build);
        let (lock, env) = (rk1_lock(), cross_build_env());
        let opts = options(Path::new("/work"), &fragments, &dts);
        let stage = Stage::new(&build, &lock, &opts, &env, "dtb").unwrap();
        let argv = stage.make_args(&["--".into(), "rockchip/board.dtb".into()]);
        let suffix = format!("LOCALVERSION={}", stage.localversion());
        let at = |arg: &str| argv.iter().position(|a| a == arg);
        assert!(at(&suffix).unwrap() < at("--").unwrap(), "{argv:?}");
        assert_eq!(
            argv.iter().filter(|a| a.contains("LOCALVERSION")).count(),
            1
        );
    }

    /// The board's device trees are an overlay on the patched source. An edit replaces
    /// them, an interrupted edit is repaired, and a build without any leaves the tree as
    /// the patches made it, in every case with the source untouched.
    #[test]
    fn an_edited_device_tree_is_installed_over_the_same_source() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        let build = build_of(DEVICE_DTS);
        let lock = lock_of(DEVICE_DTS);
        let (fragments, mut device_dts) = kernel_files(&build);
        let env = cross_build_env();
        let step = null_step();

        // A patched kernel, with its device trees and one source file.
        let tree = tree_dir(&work);
        let dt_dir = dt_source_dir(&build, &tree);
        std::fs::create_dir_all(&dt_dir).unwrap();
        let own = "dtb-$(CONFIG_ARCH_ROCKCHIP) += rk3576-evb1-v10.dtb\n";
        std::fs::write(dt_dir.join("Makefile"), own).unwrap();
        std::fs::write(tree.join("README"), "a kernel").unwrap();
        git_repo(&tree, 1_700_000_000);

        let board = Path::new(&build.kernel_dtb).with_extension("dts");
        let board = board.file_name().unwrap().to_owned();
        let source = device_dts
            .iter()
            .position(|p| p.file_name() == Some(&board))
            .expect("the board's own source");
        let edited = tmp.path().join(&board);
        std::fs::write(&edited, "/* one */").unwrap();
        device_dts[source] = edited.clone();
        let overlay = |device_dts: &[PathBuf], build: &ResolvedBuild| {
            let opts = options(&work, &fragments, device_dts);
            let stage = Stage::new(build, &lock, &opts, &env, "dtb").unwrap();
            stage.overlay_device_dts(&step).unwrap();
            stage.keys.tree.signature()
        };
        let installed = || std::fs::read_to_string(dt_dir.join(&board)).unwrap();
        let makefile = || std::fs::read_to_string(dt_dir.join("Makefile")).unwrap();

        let before = overlay(&device_dts, &build);
        assert_eq!(installed(), "/* one */");
        let registered = makefile();
        assert_ne!(registered, own);

        std::fs::write(&edited, "/* two */").unwrap();
        // A DTB of the last compile goes with the source it was compiled from.
        std::fs::write(dt_dir.join("stale.dtb"), "").unwrap();
        assert_eq!(overlay(&device_dts, &build), before, "no new clone");
        assert_eq!(installed(), "/* two */");
        assert_eq!(makefile(), registered, "one rule, not two");
        assert!(!dt_dir.join("stale.dtb").exists());

        // An interrupted install is not taken for a finished one.
        std::fs::write(overlay_path(&work), OVERLAY_INCOMPLETE).unwrap();
        std::fs::write(dt_dir.join(&board), "/* tw").unwrap();
        overlay(&device_dts, &build);
        assert_eq!(installed(), "/* two */");

        // A build with no sources of its own gets the tree as the patches left it, and
        // one that never had any is not touched.
        let mut upstream = build.clone();
        upstream.device_dts.clear();
        for _ in 0..2 {
            overlay(&[], &upstream);
            assert_eq!(makefile(), own);
            assert!(!dt_dir.join(&board).exists());
            assert!(!overlay_path(&work).exists());
        }
        assert_eq!(
            std::fs::read_to_string(tree.join("README")).unwrap(),
            "a kernel"
        );
    }

    /// A module built in a prepared tree needs nothing else of the compile, unless the
    /// configuration says so.
    #[test]
    fn a_prepared_tree_serves_modules_unless_the_config_needs_the_compile() {
        let plain = "CONFIG_MODVERSIONS=y\n# CONFIG_MODULE_SIG is not set\n\
                     CONFIG_MODULE_SIG_FORMAT=y\nCONFIG_RANDSTRUCT_NONE=y\n";
        assert!(prepared_tree_serves_modules(plain));
        for symbol in ["DEBUG_INFO_BTF_MODULES", "MODULE_SIG", "RANDSTRUCT"] {
            let config = format!("{plain}CONFIG_{symbol}=y\n");
            assert!(!prepared_tree_serves_modules(&config), "{symbol}");
        }
        assert_eq!(
            image_deb_release(Path::new("/s/linux-image-7.4.0-2-arm64_7.4.0-2_arm64.deb")),
            Some("7.4.0-2-arm64")
        );
        assert_eq!(
            image_deb_release(Path::new("linux-headers-7_1_a.deb")),
            None
        );
    }

    #[test]
    fn kbuild_env_sets_arch_and_optional_epoch() {
        let build = rk1_build();
        let env = kbuild_env(&build, Some(1_700_000_000), 1, &[Path::new("/work/linux")]);
        assert!(env.contains(&("ARCH".to_string(), "arm64".to_string())));
        assert!(env
            .iter()
            .any(|(k, v)| k == "SOURCE_DATE_EPOCH" && v == "1700000000"));
        // kbuild's own variable, in the `date` spelling it parses with `date -d`. Without
        // it `uname -v` contains the wall clock of the compile.
        assert!(env.contains(&(
            "KBUILD_BUILD_TIMESTAMP".to_string(),
            "Tue Nov 14 22:13:20 UTC 2023".to_string()
        )));
        // No epoch → neither var is set.
        let env = kbuild_env(&build, None, 1, &[]);
        assert!(!env.iter().any(|(k, _)| k == "SOURCE_DATE_EPOCH"));
        assert!(!env.iter().any(|(k, _)| k == "KBUILD_BUILD_TIMESTAMP"));
        // And with no tree named, no prefix map either.
        assert!(!env.iter().any(|(k, _)| k == "KCFLAGS" || k == "KAFLAGS"));
        // CROSS_COMPILE is never in the kbuild env (added from BuildEnv).
        assert!(!env.iter().any(|(k, _)| k == "CROSS_COMPILE"));
    }

    /// The kernel `.deb`s state their compressor rather than inheriting the host
    /// distro's `dpkg` default, matching the u-boot and kmod packaging in
    /// [`crate::build::write_deb`].
    ///
    /// The kernel packages itself through its own `debian/rules`, which never sees
    /// that function — so this env var is the whole of the guarantee for the two
    /// largest `.deb`s in the image. Asserted against the shared constant rather than
    /// a literal, so the kernel path cannot drift from the u-boot and kmod paths.
    #[test]
    fn the_kernel_debs_state_their_compressor() {
        let env = kbuild_env(&rk1_build(), None, 1, &[]);
        assert_eq!(
            env.iter()
                .find(|(k, _)| k == "KDEB_COMPRESS")
                .map(|(_, v)| v.as_str()),
            Some(crate::build::DEB_COMPRESSOR)
        );
    }
}
