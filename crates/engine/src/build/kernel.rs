//! Kernel compile stage, producing the `linux-image` / `linux-headers` `.deb`s:
//!
//! 1. Clone the pinned tree.
//! 2. Apply the locked patch series (`git am`).
//! 3. Install the board's loose device-tree sources.
//! 4. Lay down the fragment-derived `.config`.
//! 5. Run `make bindeb-pkg`.
//!
//! The `.config` is generated exactly as the parity check does ([`crate::kconfig`]).
//! The base defconfig and fragments are merged out-of-tree, then copied into the tree,
//! so the shipped kernel is configured from the same fragments `verify-config` checks.
//!
//! A board whose `.dts` is not yet upstream keeps it in `device_dts`. The clone step
//! copies those sources into the in-tree DT dir and registers the board DTB in that
//! dir's `Makefile`. `bindeb-pkg` then ships it in the `linux-image` deb like any
//! in-tree board. [`build_dtb`] rebuilds just that DTB for the bring-up edit →
//! reflash loop.

use crate::build::{
    self, deb_names, pick_deb, stage_artifact, BuildEnv, CloneMode, ClonePinned, PatchScope,
    PatchSource, SeriesIdentity,
};
use crate::error::EngineError;
use crate::event::{EventSink, Step};
use crate::kconfig;
use crate::sandbox::{BuildRoot, BuildRootSpec, BuildSandbox, CompileRoot};
use crate::signature::{Signature, SignatureManifest};
use boot2deb_core::lock::Lock;
use boot2deb_core::model::ResolvedCompiledKernel;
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
const CLONE_STAGE_VERSION: u32 = 2;

/// `.deb` name prefixes `make bindeb-pkg` drops into the work dir (beside the
/// tree). [`build_kernel`] sweeps these before each compile so [`collect`]'s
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
const OUTPUT_STAGE_VERSION: u32 = 7;

/// Filesystem inputs for the kernel stage. The lock and resolved build contain the
/// pins and axes, and these are the on-disk locations.
pub struct KernelOptions<'a> {
    /// Git URL or local path to clone the kernel from, at the locked ref. A local
    /// clone (e.g. `../linux`) makes the shallow clone near-instant.
    pub source: &'a str,
    /// The patch series to apply, or `None` when the resolved kernel lists no patch
    /// series. The tree is then compiled exactly as cloned, and the `patches` repo is
    /// never read.
    pub patches: Option<PatchSource<'a>>,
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
/// commit. A freshly-cloned tree is verified to sit at the locked commit before
/// patches are applied. A reused `<work>/linux` is left as-is (already patched) and
/// only reconfigured + rebuilt.
pub fn build_kernel(
    build: &ResolvedBuild,
    lock: &Lock,
    opts: &KernelOptions,
    env: &BuildEnv,
    sink: &dyn EventSink,
) -> Result<KernelArtifacts, EngineError> {
    // Narrow the build once: everything below reads the compile inputs — the source,
    // the defconfig, the fragments — which only a compiled kernel has.
    let kernel = build
        .image
        .as_ref()
        .and_then(|i| i.kernel.compiled())
        .ok_or(EngineError::StageNotApplicable {
            stage: "kernel",
            why: "the resolved kernel is a distro package installed from the Debian mirror, \
              so there is no source tree to compile",
        })?;
    let step = Step::start(sink, "kernel");
    let tree = tree_dir(opts.work_dir);

    // Tier-2 output cache: if the full output signature (tree inputs +
    // config + toolchain) is already stored, restore the `.deb`s and skip the
    // clone/patch/configure/compile entirely — the whole payoff of the store.
    let keys = keys(build, kernel, lock, opts, env)?;
    let out_sig = keys.output.signature();
    if let Some([image_deb, headers_deb]) = build::restore_stage_outputs(
        opts.store,
        NODE,
        &out_sig,
        opts.out_dir,
        &["image_deb", "headers_deb"],
        &step,
    )?
    .as_deref()
    {
        step.progress(100);
        step.finish();
        return Ok(KernelArtifacts {
            image_deb: image_deb.clone(),
            headers_deb: headers_deb.clone(),
        });
    }

    // Tier-1 reuse of the cloned+patched tree: a lock bump (kernel commit
    // or patch pin) rebuilds it; configure()/compile() re-run regardless.
    prepare_tree(build, lock, opts, &tree, &keys.tree, &step)?;
    step.progress(30);

    // Everything from here compiles, so the cross root is stood up here rather than at
    // the top of the stage: the Tier-2 hit above returns without ever provisioning one.
    let (root, binds) = compile_root(opts, &step)?;
    let cr = CompileRoot {
        root: &root,
        binds: &binds,
    };

    configure(build, kernel, opts, env, &cr, &tree, &step)?;
    step.progress(40);

    // Sweep kernel `.deb`s a previous build left in the work dir: `remove_dir_all`
    // above clears only the tree, and `collect` picks by highest version among
    // whatever sits beside it — a stale, higher-versioned leftover (a repin down
    // with the artifact cache off or cleared) would silently ship.
    build::purge_stage_debs(opts.work_dir, KERNEL_DEB_PREFIXES)?;

    // Deterministic build timestamp from the locked base commit, not the tree's
    // README mtime (= clone time) or HEAD (a patch commit stamped now).
    let pin = build::kernel_pin(lock)?;
    let epoch = crate::git::commit_epoch(&tree, &pin.commit)?;
    compile(build, env, &cr, &tree, epoch, pin.revision, &step)?;
    mark_built(opts.work_dir, &out_sig)?;

    let artifacts = collect(opts, &step)?;

    // Store the produced `.deb`s under the output signature so a later build (or a
    // rebuild after `clean`) restores instead of recompiling.
    build::store_stage_outputs(
        opts.store,
        NODE,
        &out_sig,
        &[
            ("image_deb", artifacts.image_deb.as_path()),
            ("headers_deb", artifacts.headers_deb.as_path()),
        ],
        &step,
    )?;
    step.progress(100);
    step.finish();
    Ok(artifacts)
}

/// Ensure a fully **built** kernel tree exists at `tree_dir(work_dir)` and return its
/// path — the prerequisite for building an out-of-tree module against it. `make M=`
/// against `CONFIG_MODVERSIONS=y` needs the tree's `Module.symvers` (the in-tree symbol
/// CRCs) and its generated headers, both of which only a completed kernel build produces.
///
/// In a normal `--stage all` build the kernel stage has already compiled this tree, so
/// this is a near-instant reuse. The tree records the kernel output signature it was
/// compiled for, and it is reused only when that is this build's. The source tree alone
/// cannot tell. The configuration, the revision and the compiler are not part of it, and
/// each of them changes what a module links against.
///
/// Any other tree is compiled here, which means clone+patch (on a stale or absent
/// tree), configure, and a full `make bindeb-pkg`. That happens for `--stage kmod` run
/// in isolation, and after `--stage dtb` reconfigured the tree. It also happens after a
/// kernel Tier-2 cache hit, which restores the `.deb`s and no tree.
///
/// Shares `build_kernel`'s clone/configure/compile helpers so "a tree suitable for
/// external modules" has one definition. A distro-package kernel has no tree and is a
/// [`EngineError::StageNotApplicable`].
pub fn ensure_module_tree(
    build: &ResolvedBuild,
    lock: &Lock,
    opts: &KernelOptions,
    env: &BuildEnv,
    step: &Step,
) -> Result<PathBuf, EngineError> {
    let kernel = build
        .image
        .as_ref()
        .and_then(|i| i.kernel.compiled())
        .ok_or(EngineError::StageNotApplicable {
            stage: "kmod",
            why: "the resolved kernel is a distro package installed from the Debian mirror, \
              so there is no kernel tree to build an external module against",
        })?;
    let tree = tree_dir(opts.work_dir);
    let keys = keys(build, kernel, lock, opts, env)?;
    let out_sig = keys.output.signature();
    if is_built(opts.work_dir, &keys) {
        step.log(format!(
            "reusing built kernel tree at {} for the module build",
            tree.display()
        ));
        return Ok(tree);
    }

    // Re-materialize the tree if the pins moved (or it is absent), then configure and
    // run the full build so `Module.symvers` and the generated headers exist.
    prepare_tree(build, lock, opts, &tree, &keys.tree, step)?;
    let (root, binds) = compile_root(opts, step)?;
    let cr = CompileRoot {
        root: &root,
        binds: &binds,
    };
    configure(build, kernel, opts, env, &cr, &tree, step)?;
    let pin = build::kernel_pin(lock)?;
    let epoch = crate::git::commit_epoch(&tree, &pin.commit)?;
    compile(build, env, &cr, &tree, epoch, pin.revision, step)?;
    mark_built(opts.work_dir, &out_sig)?;
    Ok(tree)
}

/// The two signatures of one kernel build, computed together from the stage's options.
pub(crate) struct Keys {
    /// The Tier-1 manifest of the cloned and patched tree ([`clone_manifest`]).
    pub(crate) tree: SignatureManifest,
    /// The Tier-2 manifest of the kernel's packages ([`output_manifest`]).
    pub(crate) output: SignatureManifest,
}

/// Compute the [`Keys`] a build with `opts` stores its kernel under.
///
/// The kernel stage, the module tree check and the kmod stage all call this, so what
/// the tree records, what the store is asked for and what a module is keyed on are one
/// value.
pub(crate) fn keys(
    build: &ResolvedBuild,
    kernel: &ResolvedCompiledKernel,
    lock: &Lock,
    opts: &KernelOptions,
    env: &BuildEnv,
) -> Result<Keys, EngineError> {
    // The applied series is identified by `patches.commit`, or in co-dev
    // (`--patches-path`) mode by the fingerprint of the live series.
    let series_fp = build::dev_series_fingerprint(opts.patches, PatchScope::Kernel);
    let patches = build::series_identity(opts.patches, &series_fp);
    let dts_fp = build::device_dts_fingerprint(&build.dt_dir, opts.device_dts);
    Ok(Keys {
        tree: clone_manifest(lock, patches, &dts_fp)?,
        output: output_manifest(build, kernel, lock, opts.fragments, env, patches, &dts_fp)?,
    })
}

/// Leave the cloned and patched source for `man` at `tree`, reusing the one there when
/// it is stamped with that signature.
fn prepare_tree(
    build: &ResolvedBuild,
    lock: &Lock,
    opts: &KernelOptions,
    tree: &Path,
    man: &SignatureManifest,
    step: &Step,
) -> Result<(), EngineError> {
    build::reuse_or_refresh_tree(tree, man, "kernel", step, || {
        mark_unbuilt(opts.work_dir)?;
        clone_and_patch(build, lock, opts, tree, step)
    })?;
    Ok(())
}

/// The record of which kernel the tree at [`tree_dir`] was last compiled as:
/// `<work>/linux.built`, containing the output signature.
///
/// Beside the tree rather than in it, so `make mrproper` and a `git status` of the tree
/// do not meet it.
fn built_stamp(work_dir: &Path) -> PathBuf {
    work_dir.join("linux.built")
}

/// Remove the [`built_stamp`]. Every step that replaces or reconfigures the tree does
/// this first, so an interrupted build leaves a tree that no module is linked against.
fn mark_unbuilt(work_dir: &Path) -> Result<(), EngineError> {
    let stamp = built_stamp(work_dir);
    match std::fs::remove_file(&stamp) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(EngineError::io(&stamp, e)),
        _ => Ok(()),
    }
}

/// Record that the tree's compile for `output` completed.
fn mark_built(work_dir: &Path, output: &Signature) -> Result<(), EngineError> {
    crate::publish::write(&built_stamp(work_dir), output.as_str().as_bytes())
}

/// Whether the tree under `work_dir` is the completed build of `keys`: its source is
/// the stamped one, its last compile was for this output signature, and the symbol
/// versions `make M=` reads are there.
fn is_built(work_dir: &Path, keys: &Keys) -> bool {
    let tree = tree_dir(work_dir);
    crate::signature::is_fresh(&tree, &keys.tree)
        && tree.join("Module.symvers").exists()
        && std::fs::read_to_string(built_stamp(work_dir))
            .is_ok_and(|recorded| recorded == keys.output.signature().as_str())
}

/// Rebuild only the board DTB (`make <dt_dir>/<board>.dtb`) in the already-patched
/// tree, staging it into `out_dir` — the bring-up fast path.
///
/// Prepares the tree exactly as [`build_kernel`] does (clone + `git am` +
/// `device_dts` install on a stale or absent tree, reuse on a fresh one) and
/// regenerates the `.config`, which kbuild needs before it will build any DTB.
/// It then compiles the one DTB instead of the whole kernel. An edit to the board
/// `.dts` therefore gives a flashable DTB in seconds rather than a full kernel
/// build. Neither artifact cache tier applies: the output is a single small file whose
/// only input is a source the developer is actively editing.
pub fn build_dtb(
    build: &ResolvedBuild,
    lock: &Lock,
    opts: &KernelOptions,
    env: &BuildEnv,
    sink: &dyn EventSink,
) -> Result<PathBuf, EngineError> {
    let kernel = build
        .image
        .as_ref()
        .and_then(|i| i.kernel.compiled())
        .ok_or(EngineError::StageNotApplicable {
            stage: "dtb",
            why: "the resolved kernel is a distro package installed from the Debian mirror, \
              so there is no kernel tree to compile a device tree in",
        })?;
    let step = Step::start(sink, "dtb");
    let tree = tree_dir(opts.work_dir);

    let keys = keys(build, kernel, lock, opts, env)?;
    prepare_tree(build, lock, opts, &tree, &keys.tree, &step)?;
    step.progress(40);

    let (root, binds) = compile_root(opts, &step)?;
    let cr = CompileRoot {
        root: &root,
        binds: &binds,
    };
    configure(build, kernel, opts, env, &cr, &tree, &step)?;

    // `kernel_dtb` is already `<dt_dir>/<board>.dtb`, which is exactly how kbuild's
    // `%.dtb` rule refers to a DTB (relative to `arch/<arch>/boot/dts`).
    build::reject_unsafe_make_target("kernel_dtb", &build.kernel_dtb)?;
    let argv = vec![
        "make".to_string(),
        "-C".to_string(),
        tree.display().to_string(),
        format!("-j{}", env.jobs()),
        "--".to_string(),
        build.kernel_dtb.clone(),
    ];
    let pin = build::kernel_pin(lock)?;
    let epoch = crate::git::commit_epoch(&tree, &pin.commit)?;
    let mut vars = kbuild_env(build, Some(epoch), pin.revision, &[&tree]);
    vars.extend(cross_env(env));
    build::run_in_root(&cr, &tree, &argv, &vars, "make <board>.dtb", &step)?;

    let built = dt_source_dir(build, &tree)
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

/// The Tier-2 output signature manifest of the kernel `.deb`s: every input
/// that determines the produced packages, not just the source tree. It folds the
/// Tier-1 tree signature ([`clone_manifest`]) as a dependency, covering the kernel
/// commit and patch series. It then folds the inputs the compile/package step adds:
///
/// - The kconfig fragments' *contents* (order-sensitive, last-wins merge)
/// - The base defconfig
/// - The kernel arch
/// - The `KBUILD_IMAGE` path
/// - The `LOCALVERSION` suffix, which contains the lock's revision
/// - Whether the build is cross
/// - The host toolchain identity
///
/// On a signature hit
/// the artifact store restores the `.deb`s instead of rebuilding, so the key must
/// cover everything that can change them. `SOURCE_DATE_EPOCH` derives from the
/// kernel commit, already folded via the tree dependency.
///
/// It is also what an out-of-tree module's key folds, and what the built tree records.
///
/// Public so `why-rebuild` ([`crate::plan`]) asks the artifact store the same
/// question this stage does, rather than reimplementing the key it is asking under.
pub fn output_manifest(
    build: &ResolvedBuild,
    kernel: &ResolvedCompiledKernel,
    lock: &Lock,
    fragments: &[PathBuf],
    env: &BuildEnv,
    patches: SeriesIdentity,
    device_dts: &[String],
) -> Result<SignatureManifest, EngineError> {
    let tree_sig = clone_manifest(lock, patches, device_dts)?.signature();
    // Destructured in full, so a field added to the kernel definition is a compile error
    // here until its part in the key is decided.
    let ResolvedCompiledKernel {
        base_defconfig,
        // The lock pins the source and the series, and the tree signature folds those.
        id: _,
        flavor: _,
        source: _,
        track: _,
        patch_series: _,
        patches_url: _,
        patches_ref: _,
        libre: _,
        // `fragments` is these names resolved to files, folded by content.
        config_fragments: _,
    } = kernel;
    let mut frag_fps = Vec::with_capacity(fragments.len());
    for frag in fragments {
        let name = frag.file_name().and_then(|n| n.to_str()).unwrap_or("");
        frag_fps.push(format!("{name}={}", crate::build::file_fingerprint(frag)?));
    }
    let mut b = crate::signature::SignatureBuilder::new("kernel:out", OUTPUT_STAGE_VERSION);
    b.fold_dep(&tree_sig)
        .fold_ordered("fragments", &frag_fps)
        .fold_scalar("base_defconfig", base_defconfig)
        .fold_scalar("kernel_arch", &build.kernel_arch)
        .fold_scalar("kbuild_image", &build.kbuild_image)
        .fold_scalar(
            "localversion",
            &localversion(build, build::kernel_pin(lock)?.revision),
        )
        .fold_scalar("cross", env.cross_compile.as_deref().unwrap_or(""))
        .fold_scalar("toolchain", &env.toolchain_id)
        // The base root's identity above covers what the toolchain is; this covers what
        // was layered over it. Both reach the compile, so both reach the key — kbuild
        // probes for what is present (`libelf` decides whether objtool builds BTF), so a
        // package added to or removed from this list is a different kernel.
        .fold_set("build_deps", BUILD_DEPS);
    Ok(b.manifest())
}

/// The Tier-1 signature manifest of the cloned+patched kernel tree: the pinned inputs
/// that determine its content. Those are the kernel commit, the kernel reference, the
/// patch series (`build::fold_patch_series`), and the board's loose device-tree
/// sources. The source URL is excluded (a commit content-addresses the tree, so the
/// same commit from any mirror is the same tree).
///
/// The reference is folded because the patch-applicability gate keys on it. A
/// reference change without a commit change must therefore restamp the tree to force
/// the gate to re-evaluate. The [`SeriesIdentity`] fold covers the pinned commit and,
/// in co-dev mode, the live-series fingerprint. A co-dev build therefore never shares
/// a stamp with a pinned one, and an edited patch restamps.
///
/// `device_dts` is the ordered content fingerprint from
/// [`device_dts_fingerprint`](crate::build::device_dts_fingerprint). It is folded only
/// when non-empty. A board with an upstream DTB therefore signs exactly as it did
/// before the mechanism existed, and keeps its cached tree.
/// Public so `why-rebuild` ([`crate::plan`]) recomputes the same signature it stamps
/// here.
pub fn clone_manifest(
    lock: &Lock,
    patches: SeriesIdentity,
    device_dts: &[String],
) -> Result<SignatureManifest, EngineError> {
    let pin = build::kernel_pin(lock)?;
    let mut b = crate::signature::SignatureBuilder::new("kernel", CLONE_STAGE_VERSION);
    b.fold_scalar("kernel.commit", &pin.commit);
    b.fold_scalar("kernel.reference", &pin.reference);
    build::fold_patch_series(&mut b, lock.patches.as_ref(), &pin.reference, patches);
    if !device_dts.is_empty() {
        b.fold_ordered("device_dts", device_dts);
    }
    Ok(b.manifest())
}

/// Shallow-clone the pinned kernel, verify it sits at the locked commit, enforce
/// the patches pin, apply the locked kernel patch series in place, and install the
/// board's `device_dts` sources. A
/// failure removes the partial tree so a resume never reuses a half-patched kernel
/// (via [`build::clone_pinned`], which homes that guard and the pin check).
///
/// The device-tree install runs **after** `git am` — a patch may touch the DT dir's
/// `Makefile`, and the board's DTB rule must survive that — and **before** any
/// `make`, so the first compile sees the board `.dts`.
fn clone_and_patch(
    build: &ResolvedBuild,
    lock: &Lock,
    opts: &KernelOptions,
    tree: &Path,
    step: &Step,
) -> Result<(), EngineError> {
    let pin = build::kernel_pin(lock)?;
    let target = format!("{} @ {}", pin.id, pin.reference);
    let spec = ClonePinned {
        source: opts.source,
        reference: &pin.reference,
        commit: &pin.commit,
        mode: CloneMode::Shallow,
        tree,
        what: "kernel",
        patches: opts.patches,
        scope: PatchScope::Kernel,
        target: &target,
        gate_reference: Some(&pin.reference),
    };
    let n = build::clone_pinned(&spec, step)?;
    match opts.patches {
        Some(p) => step.log(format!(
            "applied {n} kernel patches ({})",
            p.pin.series.join(", ")
        )),
        None => step.log("no patch series: compiling the kernel tree as cloned"),
    }
    install_device_dts(build, opts.device_dts, tree, step)?;
    Ok(())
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
        let name = src
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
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

/// Stand up the build root this stage compiles in, and the host paths its commands
/// must see.
///
/// The work dir covers the source tree, the generated-config scratch and where
/// `bindeb-pkg` drops its `.deb`s — one bind for all three, since they are one tree.
/// The fragments are bound individually because they live in the config root, outside
/// the work dir, and `merge_config.sh` reads them from inside by absolute path.
fn compile_root(
    opts: &KernelOptions,
    step: &Step,
) -> Result<(BuildRoot, Vec<PathBuf>), EngineError> {
    opts.cross.ensure_ready(step)?;
    let root = opts.cross.build_root(
        &BuildRootSpec {
            packages: BUILD_DEPS,
            // Nothing this build produced: a kernel build-depends only on the archive.
            pool: None,
            stage: "kernel",
        },
        step,
    )?;
    // Absolute, because a bind is established inside the root at its own path and the
    // cage has no CWD to resolve a relative one against. `--root .` is the default, so
    // config-root-relative fragment paths are the normal case rather than the odd one.
    let mut binds = vec![opts.work_dir.to_path_buf()];
    for fragment in opts.fragments {
        binds.push(std::path::absolute(fragment).map_err(|s| EngineError::io(fragment, s))?);
    }
    Ok((root, binds))
}

/// Generate the fragment-merged `.config` (identical to the parity check's)
/// and copy it into the tree as `.config`.
///
/// The tree stops being a completed build here, so its [`built_stamp`] goes first.
fn configure(
    build: &ResolvedBuild,
    kernel: &ResolvedCompiledKernel,
    opts: &KernelOptions,
    env: &BuildEnv,
    cr: &CompileRoot,
    tree: &Path,
    step: &Step,
) -> Result<(), EngineError> {
    mark_unbuilt(opts.work_dir)?;
    mrproper_if_dirty(build, env, cr, tree, step)?;
    let inputs = kconfig::ConfigInputs {
        tree,
        arch: &build.kernel_arch,
        // Resolve the config in the same toolchain context the kernel compiles in,
        // so cross-toolchain-probed symbols (ARM64_BTI/E0PD/…) are resolved here and
        // `make bindeb-pkg` never prompts via an interactive oldconfig.
        cross_compile: env.cross_compile.as_deref(),
        base_defconfig: &kernel.base_defconfig,
        fragments: opts.fragments,
        cr,
    };
    let config_out = opts.work_dir.join("config-gen");
    let generated = kconfig::generate(&inputs, &config_out, step)?;
    for sym in &generated.unmet {
        step.emit(
            crate::event::Stream::Stderr,
            crate::event::LogOrigin::Stage,
            format!("warning: fragment symbol not in final .config: {sym}"),
        );
    }
    let src = config_out.join(".config");
    let dst = tree.join(".config");
    std::fs::copy(&src, &dst).map_err(|source| EngineError::io(&src, source))?;
    step.log(format!(
        "configured kernel .config ({} symbols) from {} fragments",
        generated.config.len(),
        opts.fragments.len()
    ));
    Ok(())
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

/// `make mrproper` the tree if a previous in-tree build left state behind.
///
/// The `.config` is generated by an out-of-tree (`O=`) build so the same code can
/// configure a *shared* verify-tree without dirtying it — but kbuild refuses an `O=`
/// build whose source tree contains in-tree build output, and `configure` itself ends
/// by copying the generated `.config` into the tree for `make bindeb-pkg`. So the
/// second configure of any reused tree — a rebuild after a fragment edit, a repeated
/// `--stage dtb`, a resumed interrupted build — would fail with kbuild's "The source
/// tree is not clean" unless the tree is reset first. The Tier-1 clone/patch work is
/// still reused; only the build output is discarded, which a changed `.config` would
/// have invalidated anyway. Mirrors the u-boot stage's `distclean` of a reused tree.
fn mrproper_if_dirty(
    build: &ResolvedBuild,
    env: &BuildEnv,
    cr: &CompileRoot,
    tree: &Path,
    step: &Step,
) -> Result<(), EngineError> {
    if !in_tree_build_state(build, tree).iter().any(|p| p.exists()) {
        return Ok(());
    }
    step.log("kernel tree contains a previous in-tree build — mrproper before configuring");
    let argv = vec![
        "make".to_string(),
        "-C".to_string(),
        tree.display().to_string(),
        format!("ARCH={}", build.kernel_arch),
        "mrproper".to_string(),
    ];
    build::run_in_root(cr, tree, &argv, &cross_env(env), "make mrproper", step)
}

/// `CROSS_COMPILE` as a one-entry environment, or empty where the cross root is already
/// the target's architecture and the compile is native.
///
/// A `Vec` rather than an `Option` because every caller concatenates it onto the
/// invocation's own variables, and an empty list concatenates without a branch.
fn cross_env(env: &BuildEnv) -> Vec<(String, String)> {
    env.cross_compile
        .iter()
        .map(|prefix| ("CROSS_COMPILE".to_string(), prefix.clone()))
        .collect()
}

/// Run `make bindeb-pkg` with the resolved kbuild env and cross settings.
/// `source_date_epoch` is the locked commit's committer date.
fn compile(
    build: &ResolvedBuild,
    env: &BuildEnv,
    cr: &CompileRoot,
    tree: &Path,
    source_date_epoch: u64,
    revision: u32,
    step: &Step,
) -> Result<(), EngineError> {
    let mut argv = vec![
        "make".to_string(),
        "-C".to_string(),
        tree.display().to_string(),
        format!("-j{}", env.jobs()),
        "bindeb-pkg".to_string(),
        format!("KBUILD_IMAGE={}", build.kbuild_image),
        format!("LOCALVERSION={}", localversion(build, revision)),
    ];
    // `dpkg-checkbuilddeps` checks something this build checks elsewhere, and better.
    // Its oracle is a *dpkg database*, and the database it reads is the
    // cross root's — while what the root contains is decided by [`BUILD_DEPS`], resolved and
    // installed before `make` starts. So the gate can only disagree with the declaration,
    // and the declaration is the stronger statement: a missing build-dependency fails at
    // layer-staging time with the package given, rather than here.
    //
    // The disagreement is not hypothetical. The generated `debian/control`
    // build-depends on `libssl-dev` unqualified — which resolves to the *target*
    // architecture — while the only openssl this build links is the one its host tools
    // (`sign-file`, `extract-cert`) use, and that is `libssl-dev:native`, which the base
    // includes. It also build-depends on `python3:native` and on `gcc-<target-triple>`,
    // neither of which this configuration invokes. Satisfying any of them would mean
    // multi-arch-enabling the root and installing packages nothing reads.
    //
    // Unconditional, not cross-only: the root is a provisioned root on both paths, so a
    // native build reads exactly the same database and hits the same unmet
    // `python3:native`. Gating on `cross_compile` would leave an arm64 host building an
    // arm64 board failing a check about packages its compile never opens.
    write_changelog_hook(tree.parent().expect("the kernel tree sits in its work dir"))?;
    argv.push(format!("DPKG_FLAGS={}", dpkg_flags()));
    let mut vars = kbuild_env(build, Some(source_date_epoch), revision, &[tree]);
    vars.push(package_version_var(tree, revision)?);
    vars.extend(cross_env(env));
    build::run_in_root(cr, tree, &argv, &vars, "make bindeb-pkg", step)
}

/// The program that dates the generated `debian/changelog` from `SOURCE_DATE_EPOCH`.
/// The kernel's `mkdebian` writes the wall clock into it and reads no variable, and
/// every package the kernel builds ships the file.
const CHANGELOG_DATE_HOOK: &str = include_str!("kernel-changelog-date.sh");

/// Where [`compile`] writes [`CHANGELOG_DATE_HOOK`]: the work dir, beside the tree.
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
/// `-d` skips the build-dependency check (see [`compile`]). The init hook runs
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

/// Locate and stage the produced kernel `.deb`s from beside the tree.
fn collect(opts: &KernelOptions, step: &Step) -> Result<KernelArtifacts, EngineError> {
    // `bindeb-pkg` drops the .debs in the tree's parent — our work dir.
    let names = deb_names(opts.work_dir)?;
    let image = pick_deb(&names, "linux-image-").ok_or_else(|| EngineError::ArtifactMissing {
        what: "linux-image .deb".into(),
        location: opts.work_dir.display().to_string(),
    })?;
    let headers =
        pick_deb(&names, "linux-headers-").ok_or_else(|| EngineError::ArtifactMissing {
            what: "linux-headers .deb".into(),
            location: opts.work_dir.display().to_string(),
        })?;
    let image_deb = stage_artifact(opts.out_dir, &opts.work_dir.join(&image))?;
    let headers_deb = stage_artifact(opts.out_dir, &opts.work_dir.join(&headers))?;
    step.log(format!("staged {image} and {headers}"));
    Ok(KernelArtifacts {
        image_deb,
        headers_deb,
    })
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
        // [`archive_deb`](crate::build::archive_deb) states it. Left unset, the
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

    /// A [`UserspacePin`] from a name and a [`GitPin`]-shaped fixture.
    fn named_pin(name: &str, p: GitPin) -> boot2deb_core::lock::UserspacePin {
        boot2deb_core::lock::UserspacePin {
            name: name.into(),
            source: p.source,
            reference: p.reference,
            commit: p.commit,
            revision: 1,
            inputs_sha256: "0".repeat(64),
        }
    }
    use super::*;
    use crate::test_support::{rk1_build, UnusedSandbox};
    use boot2deb_core::lock::{
        BlobsPin, FfmpegPins, GitPin, KernelPin, Lock, PatchesPin, RootfsPin, UbootPin,
    };

    fn lock_with(kernel_commit: &str, patches_commit: &str) -> Lock {
        let git = |c: &str| GitPin {
            source: "s".into(),
            reference: "r".into(),
            commit: c.into(),
        };
        Lock {
            kernel: Some(KernelPin {
                id: "k".into(),
                source: "ks".into(),
                reference: "v".into(),
                commit: kernel_commit.into(),
                revision: 1,
                config_sha256: "d".repeat(64),
            }),
            patches: Some(PatchesPin {
                series: vec!["rk3588-accel".into()],
                source: "ps".into(),
                reference: "main".into(),
                commit: patches_commit.into(),
            }),
            uboot: Some(UbootPin {
                source: "us".into(),
                reference: "v".into(),
                commit: "u".into(),
                revision: 1,
                config_sha256: "9".repeat(64),
            }),
            uboot_patches: None,
            tfa: None,
            userspace: vec![
                named_pin("mpp", git("m")),
                named_pin("librga", git("r")),
                named_pin("libmali", git("l")),
            ],
            ffmpeg: Some(FfmpegPins {
                revision: 1,
                inputs_sha256: "0".repeat(64),
                base: git("b"),
                rockchip: Some(git("rk")),
            }),
            rootfs: Some(RootfsPin {
                distro: "debian".into(),
                suite: "forky".into(),
                manifest: "m".into(),
                manifest_sha256: None,
                source_date_epoch: 1_790_347_034,
            }),
            blobs: Some(BlobsPin {
                source: "https://example.invalid/rkbin.git".into(),
                reference: "master".into(),
                commit: "c".repeat(40),
                atf: Some("a".into()),
                tpl: Some("t".into()),
                bl32: None,
            }),
            kmods: vec![],
            apps: vec![],
            gpu_firmware: None,
            extra_debs: vec![],
            snapshot: None,
        }
    }

    #[test]
    fn clone_manifest_tracks_pin_and_dev_inputs() {
        let sig = |kc, pc, patches| {
            clone_manifest(&lock_with(kc, pc), patches, &[])
                .unwrap()
                .signature
        };
        let base = sig("kc1", "pc1", SeriesIdentity::Pinned);
        // Same pins → same signature (a plain rebuild reuses the tree).
        assert_eq!(base, sig("kc1", "pc1", SeriesIdentity::Pinned));
        // A kernel bump changes it (stale tree rebuilds, not silently reused).
        assert_ne!(base, sig("kc2", "pc1", SeriesIdentity::Pinned));
        // A patches-pin bump changes it.
        assert_ne!(base, sig("kc1", "pc2", SeriesIdentity::Pinned));
        // Co-dev mode never shares a stamp with a pinned build, even with an empty
        // fingerprint (the `patches_dev` marker alone differs).
        let empty: Vec<String> = vec![];
        assert_ne!(base, sig("kc1", "pc1", SeriesIdentity::Dev(&empty)));
        // A co-dev series *content* change restamps the tree: editing a
        // patch file (its digest) changes the fingerprint, hence the signature.
        let fp1 = vec!["media-accel/kernel/040.patch=aaa".to_string()];
        let fp2 = vec!["media-accel/kernel/040.patch=bbb".to_string()];
        assert_ne!(
            sig("kc1", "pc1", SeriesIdentity::Dev(&fp1)),
            sig("kc1", "pc1", SeriesIdentity::Dev(&fp2))
        );
    }

    #[test]
    fn kernel_reference_folds_into_clone_signature() {
        // The patch-applicability gate keys on kernel.reference, so a reference
        // change with no commit change must restamp the tree.
        let mut a = lock_with("kc1", "pc1");
        let mut b = lock_with("kc1", "pc1");
        a.kernel.as_mut().unwrap().reference = "v7.1.1".into();
        b.kernel.as_mut().unwrap().reference = "v7.1.2".into();
        assert_ne!(
            clone_manifest(&a, SeriesIdentity::Pinned, &[])
                .unwrap()
                .signature,
            clone_manifest(&b, SeriesIdentity::Pinned, &[])
                .unwrap()
                .signature
        );
    }

    #[test]
    fn device_dts_content_folds_into_the_clone_signature() {
        let lock = lock_with("kc1", "pc1");
        let sig = |dts: &[String]| {
            clone_manifest(&lock, SeriesIdentity::Pinned, dts)
                .unwrap()
                .signature
        };

        // A board with an upstream DTB folds nothing, so its tree signature is exactly
        // what it was before `device_dts` existed — its cached tree stays valid.
        let upstream = sig(&[]);
        assert_eq!(
            upstream,
            clone_manifest(&lock, SeriesIdentity::Pinned, &[])
                .unwrap()
                .signature
        );

        // Including a board `.dts` at all distinguishes the tree (it then has an extra
        // source and a Makefile rule).
        let v1 = vec!["board.dts=aaa".to_string()];
        assert_ne!(upstream, sig(&v1));

        // Editing the board `.dts` restamps the tree, so the next build re-copies and
        // recompiles rather than reusing a tree built from the old source.
        let v2 = vec!["board.dts=bbb".to_string()];
        assert_ne!(sig(&v1), sig(&v2));

        // Order is significant (a `.dtsi` include order can change the DTB).
        let a = vec!["a.dtsi=1".to_string(), "b.dts=2".to_string()];
        let b = vec!["b.dts=2".to_string(), "a.dtsi=1".to_string()];
        assert_ne!(sig(&a), sig(&b));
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
        // ...and collect can only stage those, not a higher-versioned leftover.
        let out = tmp.path().join("out");
        let opts = KernelOptions {
            source: "",
            patches: None,
            fragments: &[],
            device_dts: &[],
            work_dir: &work,
            // `collect` reads only the staged `.deb`s beside the tree, so it never asks
            // for a root. The stub makes that a compile-time fact rather than a comment:
            // a change that made this path compile would panic here instead of silently
            // provisioning a Debian userland inside a unit test.
            cross: &UnusedSandbox,
            out_dir: &out,
            store: None,
        };
        let sink = |_e: crate::event::Event| {};
        let step = Step::start(&sink, "kernel");
        let staged = collect(&opts, &step).unwrap();
        assert!(staged
            .image_deb
            .ends_with("linux-image-7.1.1-1-arm64_7.1.1-1_arm64.deb"));
        assert!(staged
            .headers_deb
            .ends_with("linux-headers-7.1.1-1-arm64_7.1.1-1_arm64.deb"));
    }

    #[test]
    fn in_tree_build_state_matches_kbuilds_cleanliness_test() {
        let tmp = tempfile::tempdir().unwrap();
        let tree = tmp.path();
        let build = rk1_build();
        // A freshly-cloned tree contains none of the three, so `mrproper_if_dirty`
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

        let sink = |_e: crate::event::Event| {};
        let step = Step::start(&sink, "device-dts");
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

    #[test]
    fn output_manifest_covers_config_toolchain_and_tree_inputs() {
        let tmp = tempfile::tempdir().unwrap();
        let f1 = tmp.path().join("frag-a");
        let f2 = tmp.path().join("frag-b");
        std::fs::write(&f1, "CONFIG_A=y\n").unwrap();
        std::fs::write(&f2, "CONFIG_B=y\n").unwrap();
        let build = rk1_build();
        let lock = lock_with("kc1", "pc1");
        let frags = vec![f1.clone(), f2.clone()];
        let opts = KernelOptions {
            source: "",
            patches: None,
            fragments: &frags,
            device_dts: &[],
            work_dir: tmp.path(),
            cross: &UnusedSandbox,
            out_dir: tmp.path(),
            store: None,
        };
        let env = |tc: &str| BuildEnv {
            cross_compile: None,
            jobs: None,
            toolchain_id: tc.to_string(),
            sandbox_id: String::new(),
            packaging_id: String::new(),
        };
        let sig = |lock: &Lock, env: &BuildEnv| {
            output_manifest(
                &build,
                build.image.as_ref().unwrap().kernel.compiled().unwrap(),
                lock,
                opts.fragments,
                env,
                SeriesIdentity::Pinned,
                &[],
            )
            .unwrap()
            .signature
        };
        let base = sig(&lock, &env("gcc-1"));
        // Identical inputs → identical signature (a plain rebuild restores).
        assert_eq!(base, sig(&lock, &env("gcc-1")));
        // A different toolchain must not restore another compiler's .debs.
        assert_ne!(base, sig(&lock, &env("gcc-2")));
        // A pin bump changes the output signature through the tree dependency.
        assert_ne!(base, sig(&lock_with("kc2", "pc1"), &env("gcc-1")));
        // A fragment's *content* changing (same path) changes the .config → rebuild.
        std::fs::write(&f1, "CONFIG_A=n\n").unwrap();
        assert_ne!(base, sig(&lock, &env("gcc-1")));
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
        let mut lock = lock_with("kc1", "pc1");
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

    /// A module is linked only against a tree whose last completed compile was for the
    /// signature being built. Another revision, another fragment, or a compile that did
    /// not finish leaves a tree that is not that.
    #[test]
    fn a_tree_serves_modules_only_as_the_completed_build_of_its_output() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        let fragment = tmp.path().join("fragment");
        std::fs::write(&fragment, "CONFIG_A=y\n").unwrap();
        let fragments = vec![fragment.clone()];
        let build = rk1_build();
        let kernel = build.image.as_ref().unwrap().kernel.compiled().unwrap();
        let opts = KernelOptions {
            source: "",
            patches: None,
            fragments: &fragments,
            device_dts: &[],
            work_dir: &work,
            cross: &UnusedSandbox,
            out_dir: &work,
            store: None,
        };
        let env = BuildEnv {
            cross_compile: None,
            jobs: None,
            toolchain_id: "gcc-1".into(),
            sandbox_id: String::new(),
            packaging_id: String::new(),
        };
        let keys_for = |revision: u32| {
            let mut lock = lock_with("kc1", "pc1");
            lock.kernel.as_mut().unwrap().revision = revision;
            keys(&build, kernel, &lock, &opts, &env).unwrap()
        };
        let one = keys_for(1);

        // Cloned and stamped, with a symbol table from some compile, but no completed
        // build recorded.
        let tree = tree_dir(&work);
        std::fs::create_dir_all(&tree).unwrap();
        crate::signature::write_manifest(&tree, &one.tree).unwrap();
        std::fs::write(tree.join("Module.symvers"), "").unwrap();
        assert!(!is_built(&work, &one));

        mark_built(&work, &one.output.signature()).unwrap();
        assert!(is_built(&work, &one));
        // The source tree is the same for a new revision; the build is not.
        let two = keys_for(2);
        assert_eq!(one.tree.signature(), two.tree.signature());
        assert!(!is_built(&work, &two));
        // An edited fragment changes the `.config` the tree would be compiled with.
        std::fs::write(&fragment, "CONFIG_A=n\n").unwrap();
        assert!(!is_built(&work, &keys_for(1)));
        std::fs::write(&fragment, "CONFIG_A=y\n").unwrap();
        assert!(is_built(&work, &keys_for(1)));

        // What starts a compile withdraws the record, and doing so twice is harmless.
        mark_unbuilt(&work).unwrap();
        mark_unbuilt(&work).unwrap();
        assert!(!is_built(&work, &one));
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
    /// [`crate::build::archive_deb`].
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
