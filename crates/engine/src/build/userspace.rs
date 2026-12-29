//! Userspace media-accel compile stage: build the Rockchip MPP and RGA
//! (and, on request, Mali) `.deb`s from the locked source pins, inside a
//! target-arch [`BuildSandbox`].
//!
//! Each package is fetched at its exact locked commit (`build::fetch_commit`),
//! then `dpkg-buildpackage` runs in the sandbox with the tsukumijima forks'
//! gcc-14 warning relaxations. The produced `.deb`s (`librockchip-mpp1`,
//! `librga2`, their `-dev`s, …) are staged out. `ffmpeg-rk` later build-depends on
//! the `-dev`s and runtime-depends on `librockchip-mpp1` + `librga2`.
//!
//! Libmali is off by default: the transcode pipeline runs on the VPU + RGA, not the
//! GPU, so a headless box never needs it. When requested, its
//! `debian/targets` is filtered to the board's Mali variant to avoid compiling the
//! full variant matrix.

use crate::build::{self, deb_names, stage_artifact, BuildEnv, Keys, NodeKind, PatchSource};
use crate::error::EngineError;
use crate::event::{EventSink, Step};
use crate::package_inputs::Inputs;
use crate::sandbox::{BuildRootSpec, BuildSandbox, CompileRoot};
use crate::signature::SignatureBuilder;
use boot2deb_core::lock::{Lock, PackagePin};
use boot2deb_core::model::UserspaceTree;
use boot2deb_core::series::Scope;
use std::path::{Path, PathBuf};

/// Stage-recipe version for a userspace tree signature: bump when the
/// fetch/build logic that shapes a reused tree changes.
const FETCH_STAGE_VERSION: u32 = 2;

/// Where this stage's package trees and its produced `.deb`s live under `work_dir`
/// (`<work_dir>/userspace`) — one directory per package inside it. Exposed for the same
/// reason [`kernel::tree_dir`](crate::build::kernel::tree_dir) is. A reader of the tree
/// restates no layout literal, and [`crate::shell`] starts an interactive session in
/// it.
pub fn stage_dir(work_dir: &Path) -> PathBuf {
    work_dir.join("userspace")
}

/// Stage-recipe version for a userspace **output** signature (Tier-2 artifact cache):
/// bump when the build/package logic changes a package's `.deb`s in a way the
/// folded inputs do not already capture.
const OUTPUT_STAGE_VERSION: u32 = 5;

/// Where the lookup probe appends, relative to the stage root — a bound host path, so
/// the record outlives the cage that wrote it and is not itself in the overlay under
/// investigation.
const LOOKUP_PROBE_REPORT: &str = "lookup-probe.log";

/// Debian build-deps every userspace tree's packaging needs. What one tree needs *on
/// top* of these is its own [`build_deps`](boot2deb_core::model::UserspaceTree::build_deps).
const USERSPACE_DEPS: &[&str] = &[
    "cmake",
    "meson",
    "ninja-build",
    "pkg-config",
    "dh-exec",
    "libdrm-dev",
];

/// The build-dependency set this stage layers over the sandbox base.
///
/// One function, read by the [`BuildRootSpec`] that stages the layer *and* by the
/// input list, which every package of the stage is keyed on. A package
/// therefore cannot reach a `./configure` without reaching the key. [`crate::shell`]
/// reads it too, so an interactive session starts in the root this stage compiles in
/// rather than one that resembles it.
///
/// A tree's own `build_deps` are an increment to the layer for the *whole stage*, not a
/// per-package one. That is why they are an input to every tree's signature and not
/// only their own. Those `.pc` files are present in the root every tree's `cmake` and
/// `meson` runs probe. That is true whether or not the tree that asked for them is
/// being built.
///
/// De-duplicated and sorted, so two trees naming one dependency layer it once.
pub fn layer_packages(trees: &[UserspaceTree]) -> Vec<String> {
    let mut deps: Vec<String> = USERSPACE_DEPS.iter().map(|d| (*d).to_string()).collect();
    for t in trees {
        deps.extend(t.build_deps.iter().cloned());
    }
    deps.sort();
    deps.dedup();
    deps
}

/// `DEB_CFLAGS_APPEND` for the MPP/RGA builds. The tsukumijima forks pre-date
/// gcc-14's stricter defaults and trip `-Werror` on K&R empty-paren prototypes;
/// demoting these three back to warnings lets the build proceed without altering
/// the produced binaries' behavior.
pub(crate) const RELAX_CFLAGS: &str =
    "-Wno-error=incompatible-pointer-types -Wno-error=int-conversion -Wno-error=implicit-function-declaration";

/// The trees of `trees` that `lock` pins, each with its pin, in the order the SoC declares
/// them.
///
/// A tree the lock does not pin is not a missing input. The SoC declares no such tree, or
/// this build did not ask for an optional one, and nothing downstream expects its `.deb`.
pub fn pinned<'a>(
    lock: &'a Lock,
    trees: &'a [UserspaceTree],
) -> impl Iterator<Item = (&'a UserspaceTree, &'a PackagePin)> {
    trees.iter().filter_map(|tree| {
        let pin = lock.userspace.iter().find(|p| p.name == tree.name)?;
        Some((tree, pin))
    })
}

/// One buildable userspace package: the tree as the SoC declares it, where to fetch it,
/// the exact commit the lock pins, and the keys it is cached under.
///
/// The declaration is kept whole rather than copied field by field, so a tree that
/// gains an option is passed to the stage without this type changing.
struct Package<'a> {
    /// The SoC's `[[userspace]]` entry: name, `.deb`s, patch scope, variant filter.
    tree: &'a UserspaceTree,
    /// Clone source (git URL or local checkout path; a local checkout is far faster).
    source: &'a str,
    /// The lock's pin for it.
    pin: &'a PackagePin,
    /// Its [`keys`].
    keys: Keys,
}

impl Package<'_> {
    /// The tree's name — its directory under `<work>/userspace/`, its cache node, and
    /// its label in logs.
    fn name(&self) -> &str {
        &self.tree.name
    }

    /// The `.deb` file-name prefixes this package produces. A produced file is
    /// `<name>_<version>_<arch>.deb`, so the trailing underscore is what keeps
    /// `librga2_` from also matching `librga2-foo_`.
    ///
    /// A package is complete only when **every** prefix is staged. A multi-binary
    /// package with one output missing must not reach a later stage.
    fn deb_prefixes(&self) -> Vec<String> {
        self.tree.debs.iter().map(|d| format!("{d}_")).collect()
    }
}

/// Filesystem inputs for the userspace stage.
pub struct UserspaceOptions<'a> {
    /// The userspace trees this build compiles, as the SoC declares them and resolution
    /// narrowed them. An optional tree is here only when the build asked for it.
    pub trees: &'a [UserspaceTree],
    /// Per-tree clone-source overrides (`(name, source)`), from `--userspace-src`. A
    /// tree absent here is cloned from its declared `git`. A local checkout is far
    /// faster than a fresh clone.
    pub sources: &'a [(String, String)],
    /// The `userspace` patch scope's checkout + pin — the MPP CMA fix. The tree that
    /// declares [`patched`](UserspaceTree::patched) receives it. The rest build
    /// unpatched upstream. `None` when the resolved kernel lists no patch series.
    pub patches: Option<PatchSource<'a>>,
    /// Scratch dir. Sources are cloned under `<work>/userspace/<name>`, and the
    /// `.deb`s `dpkg-buildpackage` drops land in `<work>/userspace/`.
    pub work_dir: &'a Path,
    /// Directory the produced `.deb`s are staged into.
    pub out_dir: &'a Path,
    /// Root of the Tier-2 artifact store ([`crate::artstore`]), or `None` to
    /// disable output caching. Cached per package. A hit restores that package's
    /// `.deb`s and, when *every* package is cached, the sandbox bootstrap is skipped
    /// too. A miss builds the package and stores its `.deb`s.
    pub store: Option<&'a Path>,
}

/// The userspace `.deb`s produced by [`build_userspace`], in collection order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserspaceArtifacts {
    /// Every staged `.deb` (mpp + rga runtime/`-dev`, optional mali).
    pub debs: Vec<PathBuf>,
}

/// Run the userspace stage, emitting its [`Event`](crate::event::Event)s to `sink`.
///
/// Reads only the [`Lock`] for the source pins. The `sandbox` supplies the userland
/// for the build's suite + arch ([`RootlessSandbox`](crate::sandbox::RootlessSandbox)).
/// This stage is agnostic to the backend. A package is restored from the artifact store
/// when it has this build's output, and compiled otherwise.
pub fn build_userspace(
    lock: &Lock,
    opts: &UserspaceOptions,
    arch: &str,
    env: &BuildEnv,
    sandbox: &dyn BuildSandbox,
    sink: &dyn EventSink,
) -> Result<UserspaceArtifacts, EngineError> {
    let step = Step::start(sink, "userspace");
    let stage_root = stage_dir(opts.work_dir);

    // The CLI schedules this stage only for a media-accel build, whose lock pins
    // the userspace sources; reaching it without pins is an internal bug.
    if lock.userspace.is_empty() {
        return Err(EngineError::MissingMediaAccelPins { stage: "userspace" });
    }
    let dev = build::dev_patches(opts.patches);
    let packages = pinned(lock, opts.trees)
        .map(|(tree, pin)| {
            let source = opts
                .sources
                .iter()
                .find(|(name, _)| name == &tree.name)
                .map_or(tree.git.as_str(), |(_, src)| src.as_str());
            Ok(Package {
                tree,
                source,
                pin,
                keys: keys(lock, tree, pin, opts.trees, dev, arch, env)?,
            })
        })
        .collect::<Result<Vec<_>, EngineError>>()?;

    step.log(format!("sandbox: {}", sandbox.describe()));
    std::fs::create_dir_all(&stage_root).map_err(|s| EngineError::io(&stage_root, s))?;
    // Restore every package the store has before anything is compiled, so a fully-cached
    // stage skips the sandbox bootstrap entirely. What each package actually restores
    // decides, and not what the store seems to contain: whether a compile is owed is
    // known once the bytes have verified.
    let mut to_build = Vec::new();
    for pkg in &packages {
        if !restore_package(opts.store, pkg, &stage_root, &step)? {
            to_build.push(pkg);
        }
    }

    // The build root is acquired only where a compile happens. A fully-cached stage
    // restores every `.deb` from the artifact store and never enters the sandbox, so it
    // neither bootstraps the base nor stages an increment — which is also why the
    // layered shape costs a warm rebuild nothing.
    if to_build.is_empty() {
        step.log("all userspace packages cached — skipping sandbox setup");
    } else {
        step.progress(15);
        let deps = layer_packages(opts.trees);
        let deps: Vec<&str> = deps.iter().map(String::as_str).collect();
        let root = build::stage_root(
            sandbox,
            &BuildRootSpec {
                packages: &deps,
                // The userspace packages build against the suite alone: they are the
                // first stage to compile, so there is nothing of this build's own for
                // them to depend on.
                pool: None,
                stage: "userspace",
            },
            std::slice::from_ref(&stage_root),
            &step,
        )?;
        step.progress(25);
        // Coarse progress across 25..90.
        let span = 65usize;
        for (i, pkg) in to_build.iter().enumerate() {
            build_one(pkg, &stage_root, env, &root, opts.patches, &step)?;
            store_package(opts.store, pkg, &stage_root, &step)?;
            step.progress((25 + span * (i + 1) / to_build.len()) as u8);
        }
    }

    let artifacts = collect(&packages, &stage_root, opts.out_dir, &step)?;
    step.progress(100);
    step.finish();
    Ok(artifacts)
}

/// Restore one package's `.deb`s from the artifact store into `stage_root`, returning
/// whether they are all there. With no store nothing is restored.
fn restore_package(
    store: Option<&Path>,
    pkg: &Package,
    stage_root: &Path,
    step: &Step,
) -> Result<bool, EngineError> {
    // The restore is written beside whatever is already in the shared stage dir, and
    // `collect` copies *every* matching name — sweep the package's own `.deb`s first so
    // a leftover from a build at different pins cannot ride along with the restored set.
    build::purge_stage_debs(stage_root, &prefix_refs(&pkg.deb_prefixes()))?;
    let restored = build::restore_stage_outputs(
        store,
        &node_name(pkg.name()),
        &pkg.keys.output.signature(),
        stage_root,
        &["deb"],
        step,
    )?;
    Ok(restored.is_some() && package_staged(stage_root, pkg)?)
}

/// Fetch (if needed), apply the package's patch scope, and build one package in `root`,
/// leaving its `.deb`s in `stage_root`.
///
/// `root` is the stage's build root — the sandbox base plus the userspace build-deps —
/// so `dpkg-buildpackage` sees exactly the packages this stage declared and nothing an
/// earlier build left behind.
///
/// It always compiles. The artifact store is the one place a finished package is reused
/// from, because its key covers the sandbox, the architecture and the packaging recipe.
/// A `.deb` an earlier build left in `stage_root` says nothing about those, so it is
/// removed before the build and a run without the store packages everything again.
fn build_one(
    pkg: &Package,
    stage_root: &Path,
    env: &BuildEnv,
    root: &CompileRoot,
    patches: Option<PatchSource>,
    step: &Step,
) -> Result<(), EngineError> {
    let tree = stage_root.join(pkg.name());
    build::purge_stage_debs(stage_root, &prefix_refs(&pkg.deb_prefixes()))?;
    let reused = build::reuse_or_refresh_tree(
        &tree,
        &pkg.keys.tree,
        pkg.name(),
        step,
        || {
            build::fetch_commit(
                pkg.source,
                &pkg.pin.reference,
                &pkg.pin.commit,
                &format!("userspace {}", pkg.name()),
                &tree,
                step,
            )
        },
        || {
            if !pkg.tree.patched {
                return Ok(());
            }
            build::apply_series_scope(
                &build::ApplyScope {
                    tree: &tree,
                    patches,
                    scope: Scope::Userspace,
                    target: &format!("{} @ {}", pkg.name(), pkg.pin.reference),
                },
                step,
            )
        },
    )?;
    if reused {
        // An earlier build's objects, and its filtered `debian/targets`, which a second
        // filter would narrow again rather than read whole.
        build::restore_pristine_tree(&tree, pkg.name(), step)?;
    }

    if let Some(variant) = &pkg.tree.targets_filter {
        filter_targets(&tree.join("debian/targets"), variant, step)?;
    }

    // Deterministic build timestamp from the locked *base* commit. For
    // MPP the tree now includes the patch series, so — like the kernel/ffmpeg stages —
    // read the base pin explicitly (still reachable after `git am`), not HEAD.
    let epoch = crate::git::commit_epoch(&tree, &pkg.pin.commit)?;
    revise_changelog(&tree, pkg.pin, epoch)?;
    let argv = ["dpkg-buildpackage", "-us", "-uc", "-b"].map(str::to_string);
    // The stage that has never lost a header, instrumented on the same terms as the one
    // that has: this root is layered and emulated exactly as ffmpeg's is, and it stays
    // a control only for as long as something is watching it.
    let report = stage_root.join(LOOKUP_PROBE_REPORT);
    build::run_in_root(
        root,
        &tree,
        &argv,
        &dpkg_env(env.jobs(), epoch),
        &format!("dpkg-buildpackage {}", pkg.name()),
        Some(&report),
        step,
    )?;
    if !package_staged(stage_root, pkg)? {
        return Err(EngineError::ArtifactMissing {
            what: format!(
                "one of {}'s packages ({})",
                pkg.name(),
                pkg.tree.debs.join(", ")
            ),
            location: stage_root.display().to_string(),
        });
    }
    step.log(format!("{}: built", pkg.name()));
    Ok(())
}

/// Put this build's own entry at the top of `tree`'s `debian/changelog`, which is where
/// `dpkg-buildpackage` reads the version of every package of the tree from.
///
/// The tree's packaging states one version for as long as its authors leave the file
/// alone, whatever commit is built and whatever patches are applied. The entry extends
/// that version with the lock's [`revision`](PackagePin::revision), so `apt` reads a
/// rebuild from another lock as an upgrade. The caller has restored a reused tree, so the
/// file is the tree's own.
fn revise_changelog(tree: &Path, pin: &PackagePin, epoch: u64) -> Result<(), EngineError> {
    let path = tree.join("debian/changelog");
    let text = std::fs::read_to_string(&path).map_err(|s| EngineError::io(&path, s))?;
    let revised =
        revised_changelog(&text, pin, epoch).ok_or_else(|| EngineError::ArtifactMissing {
            what: "a changelog entry stating a version".into(),
            location: path.display().to_string(),
        })?;
    std::fs::write(&path, revised).map_err(|s| EngineError::io(&path, s))
}

/// `text`, a `debian/changelog`, under one more entry whose version is the top one's with
/// `+b2d<revision>` after it (`1.5.0-1+b2d2`), dated at `epoch`. `None` when the first
/// line that is not blank states no version.
fn revised_changelog(text: &str, pin: &PackagePin, epoch: u64) -> Option<String> {
    let (source, rest) = text
        .lines()
        .find(|l| !l.trim().is_empty())?
        .split_once(" (")?;
    let (version, _) = rest.split_once(')')?;
    if source.is_empty() || version.is_empty() {
        return None;
    }
    let entry = build::changelog_entry(
        source,
        &format!("{version}+b2d{}", pin.revision),
        &format!("{} {} ({})", pin.name, pin.reference, pin.commit),
        epoch,
    );
    Some(format!("{entry}\n{text}"))
}

/// Copy every produced `.deb` from `stage_root` into `out_dir`, in package order.
fn collect(
    packages: &[Package],
    stage_root: &Path,
    out_dir: &Path,
    step: &Step,
) -> Result<UserspaceArtifacts, EngineError> {
    let names = deb_names(stage_root)?;
    // `out_dir` accumulates staged `.deb`s across builds, and the ffmpeg stage
    // re-scans it for these packages by prefix + highest version
    // (`required_userspace_debs`) — sweep each package's stale versions before
    // staging the fresh set, so a leftover from earlier pins can never outrank
    // it there. All sweeps run before any staging: prefixes may overlap
    // across packages, and a later sweep must not remove an earlier stage copy.
    for pkg in packages {
        build::purge_stage_debs(out_dir, &prefix_refs(&pkg.deb_prefixes()))?;
    }
    let mut debs = Vec::new();
    let mut seen = Vec::new();
    for pkg in packages {
        for name in select_debs(&names, &pkg.deb_prefixes()) {
            if seen.contains(name) {
                continue;
            }
            seen.push(name.clone());
            debs.push(stage_artifact(out_dir, &stage_root.join(name))?);
        }
    }
    if debs.is_empty() {
        return Err(EngineError::ArtifactMissing {
            what: "userspace .debs".into(),
            location: stage_root.display().to_string(),
        });
    }
    step.log(format!("staged {} userspace .deb(s)", debs.len()));
    Ok(UserspaceArtifacts { debs })
}

/// The artifact-store node a userspace tree's `.deb`s are cached under, such as
/// `userspace:mpp`, which is also the node of its tree signature.
pub fn node_name(name: &str) -> String {
    format!("userspace:{name}")
}

/// The trees whose build dependencies a lock's digest of `name` covers: every one a build
/// compiles without being asked, and `name` itself where it is
/// [`optional`](UserspaceTree::optional). Which optional trees a run asks for is the
/// command line's, and the lock does not record it.
pub(crate) fn recorded_trees(trees: &[UserspaceTree], name: &str) -> Vec<UserspaceTree> {
    trees
        .iter()
        .filter(|t| !t.optional || t.name == name)
        .cloned()
        .collect()
}

/// What the packages of `tree` are built from. `trees` are the ones whose build
/// dependencies share its root.
pub(crate) fn inputs(
    lock: &Lock,
    tree: &UserspaceTree,
    pin: &PackagePin,
    trees: &[UserspaceTree],
) -> Result<Inputs, EngineError> {
    // Destructured in full, so a field added to either model is a compile error here
    // until its part in the digest and the cache key is decided.
    let UserspaceTree {
        debs,
        targets_filter,
        patched,
        // The stage's layer, below.
        build_deps: _,
        // How ffmpeg uses the package, which is ffmpeg's own input.
        links: _,
        ffmpeg_flag: _,
        ffmpeg_requires: _,
        // Whether a run compiles the tree, which changes nothing in its packages.
        optional: _,
        // The pin's.
        name: _,
        git: _,
        git_ref: _,
    } = tree;
    let PackagePin {
        name,
        reference,
        commit,
        // The commit identifies the tree, wherever it was fetched from.
        source: _,
        // In the packages' version, so in the key, and moved on by the digest.
        revision: _,
        inputs_sha256: _,
    } = pin;
    let mut inputs = Inputs::new(NodeKind::Userspace);
    inputs
        .one("name", name)
        .one("ref", reference)
        .one("commit", commit)
        .one("suite", build::image_suite(lock, "userspace")?)
        .one("relax_cflags", RELAX_CFLAGS)
        .set("deb", debs)
        .ordered("targets_filter", targets_filter)
        .set("build_dep", layer_packages(trees));
    if *patched {
        inputs.patches(lock.patches.as_ref(), build::kernel_series_version(lock));
    }
    Ok(inputs)
}

/// The cache keys of one userspace tree's packages.
///
/// The tree key folds the commit, which content-addresses the fetched source, and the
/// patch series where the tree declares [`patched`](UserspaceTree::patched).
///
/// The output key folds the tree key and the package's inputs. The build host then adds
/// `arch` and [`BuildEnv::sandbox_id`], which identifies the root the packages compile in.
/// That covers the mirror the root came from and the `qemu-user` that runs its compiler.
/// A snapshot-pinned build and a live-mirror build therefore never restore each other's
/// `.deb`s.
///
/// `trees` are the ones this run compiles. The layer of every one of them is in the root,
/// so a tree's build dependencies are an input to each package of the stage. `dev` is the
/// patches checkout of a co-development build.
pub fn keys(
    lock: &Lock,
    tree: &UserspaceTree,
    pin: &PackagePin,
    trees: &[UserspaceTree],
    dev: Option<&Path>,
    arch: &str,
    env: &BuildEnv,
) -> Result<Keys, EngineError> {
    let node = node_name(&tree.name);
    let mut b = SignatureBuilder::new(&node, FETCH_STAGE_VERSION);
    b.fold_scalar("commit", &pin.commit);
    if tree.patched {
        build::fold_patch_series(
            &mut b,
            lock.patches.as_ref(),
            build::kernel_series_version(lock),
            &[Scope::Userspace],
            dev,
        );
    }
    let source = b.manifest();
    let mut b = SignatureBuilder::new(&format!("{node}:out"), OUTPUT_STAGE_VERSION);
    b.fold_dep(&source.signature());
    inputs(lock, tree, pin, trees)?.fold_into(&mut b);
    b.fold_scalar("revision", &pin.revision.to_string())
        .fold_scalar("arch", arch)
        .fold_scalar("sandbox", &env.sandbox_id);
    Ok(Keys {
        tree: source,
        output: b.manifest(),
    })
}

/// Store the package's freshly-built `.deb`s (selected from `stage_root` by its name
/// prefixes) in the artifact store, so a later build restores them instead of
/// rebuilding. All share the role `deb` — [`collect`] re-selects them on restore, so
/// their order/role beyond presence does not matter.
fn store_package(
    store: Option<&Path>,
    pkg: &Package,
    stage_root: &Path,
    step: &Step,
) -> Result<(), EngineError> {
    let names = deb_names(stage_root)?;
    let paths: Vec<PathBuf> = select_debs(&names, &pkg.deb_prefixes())
        .iter()
        .map(|n| stage_root.join(n))
        .collect();
    let files: Vec<(&str, &Path)> = paths.iter().map(|p| ("deb", p.as_path())).collect();
    build::store_stage_outputs(
        store,
        &node_name(pkg.name()),
        &pkg.keys.output.signature(),
        &files,
        step,
    )
}

/// True only if **all** of `pkg`'s `.deb`s sit in `stage_root`: the check that a build or
/// a restore delivered the whole package. Requiring every prefix, not just one, stops an
/// incomplete multi-binary package here and not at a later stage.
fn package_staged(stage_root: &Path, pkg: &Package) -> Result<bool, EngineError> {
    if !stage_root.exists() {
        return Ok(false);
    }
    let names = deb_names(stage_root)?;
    Ok(pkg
        .deb_prefixes()
        .iter()
        .all(|prefix| names.iter().any(|n| n.starts_with(prefix))))
}

/// The env for a `dpkg-buildpackage` run: the shared one and the gcc-14 warning
/// relaxation. Pure, so it is testable.
fn dpkg_env(jobs: usize, source_date_epoch: u64) -> Vec<(String, String)> {
    let relax = ("DEB_CFLAGS_APPEND".to_string(), RELAX_CFLAGS.to_string());
    build::dpkg_buildpackage_env(jobs, source_date_epoch, [relax])
}

/// Borrow a prefix list as `&str`s, for the helpers that take a slice of them.
fn prefix_refs(prefixes: &[String]) -> Vec<&str> {
    prefixes.iter().map(String::as_str).collect()
}

/// `.deb` file names in `names` matching any of `prefixes`. Pure selection so
/// collection is testable without a build.
fn select_debs<'a>(names: &'a [String], prefixes: &[String]) -> Vec<&'a String> {
    names
        .iter()
        .filter(|n| prefixes.iter().any(|p| n.starts_with(p)))
        .collect()
}

/// Rewrite a tree's `debian/targets` to only the lines naming
/// [`targets_filter`](UserspaceTree::targets_filter), skipping the rest of a vendor
/// variant matrix — libmali's is ~140 GPU variants, of which one board needs one.
///
/// A no-op if the file is absent; if the filter matches nothing, the file is left
/// untouched (build all) with a warning, rather than producing an empty target set.
fn filter_targets(targets: &Path, variant: &str, step: &Step) -> Result<(), EngineError> {
    if !targets.exists() {
        return Ok(());
    }
    let content = std::fs::read_to_string(targets).map_err(|s| EngineError::io(targets, s))?;
    let filtered = keep_variant_lines(&content, variant);
    if filtered.trim().is_empty() {
        step.emit(
            crate::event::Stream::Stderr,
            crate::event::LogOrigin::Stage,
            format!("warning: targets filter '{variant}' matched nothing; building all"),
        );
        return Ok(());
    }
    std::fs::write(targets, &filtered).map_err(|s| EngineError::io(targets, s))?;
    let kept = filtered.lines().count();
    step.log(format!("filtered to {kept} target(s) matching {variant}"));
    Ok(())
}

/// Keep the lines of `content` containing `variant` (each newline-terminated).
/// Pure, so the filter is testable.
fn keep_variant_lines(content: &str, variant: &str) -> String {
    content
        .lines()
        .filter(|l| l.contains(variant))
        .map(|l| format!("{l}\n"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::BuildRoot;
    use crate::signature::Signature;
    use crate::test_support::{cross_build_env, null_step, rk1_lock, UnusedSandbox};

    /// A tree fixture: the declaration the SoC would author, minus the options a
    /// signature test does not exercise.
    fn tree(name: &str) -> UserspaceTree {
        UserspaceTree {
            name: name.into(),
            git: "s".into(),
            git_ref: "master".into(),
            debs: vec![format!("lib{name}")],
            links: Vec::new(),
            ffmpeg_flag: None,
            ffmpeg_requires: Vec::new(),
            patched: name == "mpp",
            optional: false,
            build_deps: Vec::new(),
            targets_filter: None,
        }
    }

    /// A pin fixture for a tree.
    fn pin_at(name: &str, commit: &str) -> PackagePin {
        PackagePin {
            name: name.into(),
            source: "s".into(),
            reference: "master".into(),
            commit: commit.into(),
            revision: 1,
            inputs_sha256: "0".repeat(64),
        }
    }

    /// The RK1's lock with one tree pinned, at `commit`.
    fn lock_at(name: &str, commit: &str) -> Lock {
        Lock {
            userspace: vec![pin_at(name, commit)],
            ..rk1_lock()
        }
    }

    /// The keys of the one tree `lock` pins, in a run that compiles `trees`.
    fn keys_of(lock: &Lock, trees: &[UserspaceTree]) -> Keys {
        keys_with(lock, trees, None, "arm64", &cross_build_env())
    }

    fn keys_with(
        lock: &Lock,
        trees: &[UserspaceTree],
        dev: Option<&Path>,
        arch: &str,
        env: &BuildEnv,
    ) -> Keys {
        let (tree, pin) = pinned(lock, trees).next().unwrap();
        keys(lock, tree, pin, trees, dev, arch, env).unwrap()
    }

    fn output(lock: &Lock, trees: &[UserspaceTree]) -> Signature {
        keys_of(lock, trees).output.signature()
    }

    fn source(lock: &Lock, trees: &[UserspaceTree]) -> Signature {
        keys_of(lock, trees).tree.signature()
    }

    /// A package of `tree` for the tests of what happens to its `.deb`s, which read no
    /// key.
    fn package<'a>(tree: &'a UserspaceTree, pin: &'a PackagePin) -> Package<'a> {
        let lock = lock_at(&tree.name, "c");
        Package {
            tree,
            source: "",
            pin,
            keys: keys_of(&lock, std::slice::from_ref(tree)),
        }
    }

    #[test]
    fn select_debs_matches_prefixes() {
        let names = vec![
            "librockchip-mpp1_1.5.0_arm64.deb".to_string(),
            "librockchip-mpp-dev_1.5.0_arm64.deb".to_string(),
            "librga2_2.2.0_arm64.deb".to_string(),
            "unrelated_1_arm64.deb".to_string(),
        ];
        let mpp = select_debs(
            &names,
            &[
                "librockchip-mpp1_".to_string(),
                "librockchip-mpp-dev_".to_string(),
            ],
        );
        assert_eq!(mpp.len(), 2);
        assert!(mpp.iter().all(|n| n.starts_with("librockchip-mpp")));
        let rga = select_debs(&names, &["librga2_".to_string()]);
        assert_eq!(rga.len(), 1);
        assert!(select_debs(&names, &["nonexistent_".to_string()]).is_empty());
    }

    #[test]
    fn dpkg_env_sets_relax_cflags_and_parallel() {
        let env = dpkg_env(8, 1_700_000_000);
        assert!(env
            .iter()
            .any(|(k, v)| k == "DEB_CFLAGS_APPEND" && v.contains("incompatible-pointer-types")));
        assert!(env
            .iter()
            .any(|(k, v)| k == "DEB_BUILD_OPTIONS" && v == "noddebs nocheck parallel=8"));
        // The locked commit's epoch is passed in for a reproducible timestamp.
        assert!(env
            .iter()
            .any(|(k, v)| k == "SOURCE_DATE_EPOCH" && v == "1700000000"));
    }

    const MPP_CHANGELOG: &str = "\
rockchip-mpp (1.5.0-1) stable; urgency=medium

  * Upstream release.

 -- Someone <someone@example.invalid>  Mon, 01 Jan 2024 00:00:00 +0000
";

    /// The version `dpkg-buildpackage` reads: the first line's, between the brackets.
    fn top_version(changelog: &str) -> &str {
        let (_, rest) = changelog.split_once(" (").unwrap();
        rest.split_once(')').unwrap().0
    }

    /// The tree's own changelog states one version for as long as its authors leave it
    /// alone. Each revision of this build is an upgrade over the last, and over the
    /// package of a build from that changelog.
    #[test]
    fn each_revision_of_a_tree_sorts_after_the_last() {
        use boot2deb_core::debdep::compare_versions;
        let at = |revision: u32| {
            let mut pin = pin_at("mpp", "750e76e");
            pin.revision = revision;
            revised_changelog(MPP_CHANGELOG, &pin, 1_767_225_600).unwrap()
        };
        assert_eq!(top_version(&at(2)), "1.5.0-1+b2d2");
        let texts = [MPP_CHANGELOG.to_string(), at(1), at(2), at(9), at(10)];
        for pair in texts.windows(2) {
            let (old, new) = (top_version(&pair[0]), top_version(&pair[1]));
            assert_eq!(
                compare_versions(old, new),
                std::cmp::Ordering::Less,
                "{old} -> {new}"
            );
        }
        // The entry says what was built and when, over the file as it was.
        let text = at(2);
        assert!(text.starts_with("rockchip-mpp (1.5.0-1+b2d2) unstable; urgency=medium\n\n  * "));
        assert!(text.contains("from mpp master (750e76e)"), "{text}");
        assert!(text.contains("  Thu, 01 Jan 2026 00:00:00 +0000\n\nrockchip-mpp (1.5.0-1) "));
        assert!(text.ends_with(MPP_CHANGELOG));
    }

    #[test]
    fn a_tree_whose_changelog_states_no_version_is_refused() {
        let pin = pin_at("mpp", "c");
        for text in ["", "\n\n", "rockchip-mpp\n", "rockchip-mpp () x\n"] {
            assert_eq!(revised_changelog(text, &pin, 1), None, "{text:?}");
        }
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("debian")).unwrap();
        let path = tmp.path().join("debian/changelog");
        std::fs::write(&path, "no version\n").unwrap();
        assert!(matches!(
            revise_changelog(tmp.path(), &pin, 1),
            Err(EngineError::ArtifactMissing { .. })
        ));
        std::fs::write(&path, MPP_CHANGELOG).unwrap();
        revise_changelog(tmp.path(), &pin, 1).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(top_version(&text), "1.5.0-1+b2d1");
    }

    /// The revision is in every package's version, so it is in the key: a package stored
    /// at one revision is never restored for another.
    #[test]
    fn a_new_revision_moves_the_output_key() {
        let trees = [tree("mpp")];
        let one = lock_at("mpp", "c");
        let mut two = one.clone();
        two.userspace[0].revision = 2;
        assert_ne!(output(&one, &trees), output(&two, &trees));
        assert_eq!(source(&one, &trees), source(&two, &trees));
    }

    #[test]
    fn filter_targets_keeps_only_matching_variant() {
        let content = "\
aarch64-linux-gnu/libmali-valhall-g610 gbm
aarch64-linux-gnu/libmali-bifrost-g52 gbm
aarch64-linux-gnu/libmali-valhall-g610 wayland
arm-linux-gnueabihf/libmali-utgard-450 x11
";
        let kept = keep_variant_lines(content, "aarch64-linux-gnu/libmali-valhall-g610");
        assert_eq!(kept.lines().count(), 2);
        assert!(kept.lines().all(|l| l.contains("valhall-g610")));
        // An unmatched variant yields an empty set (caller warns + skips).
        assert!(keep_variant_lines(content, "libmali-nonexistent").is_empty());
    }

    #[test]
    fn the_tree_key_tracks_the_commit_and_the_name() {
        let base = source(&lock_at("librga", "c1"), &[tree("librga")]);
        assert_eq!(base, source(&lock_at("librga", "c1"), &[tree("librga")]));
        // Where the commit is fetched from is not what it contains.
        let mut mirror = lock_at("librga", "c1");
        mirror.userspace[0].source = "another".into();
        assert_eq!(base, source(&mirror, &[tree("librga")]));
        assert_ne!(base, source(&lock_at("librga", "c2"), &[tree("librga")]));
        assert_ne!(base, source(&lock_at("libmali", "c1"), &[tree("libmali")]));
    }

    /// The tree says itself whether it receives the series, so an unpatched one is keyed
    /// on none of it.
    #[test]
    fn the_patch_series_is_an_input_of_the_patched_tree_only() {
        let moved = |name: &str, edit: &dyn Fn(&mut Lock)| {
            let lock = lock_at(name, "c1");
            let mut edited = lock.clone();
            edit(&mut edited);
            source(&lock, &[tree(name)]) != source(&edited, &[tree(name)])
        };
        let commit = |l: &mut Lock| l.patches.as_mut().unwrap().commit = "1".repeat(40);
        let version = |l: &mut Lock| l.kernel.as_mut().unwrap().reference = "v7.5".into();
        for edit in [&commit as &dyn Fn(&mut Lock), &version, &|l| {
            l.patches = None
        }] {
            assert!(moved("mpp", edit));
            assert!(!moved("librga", edit));
        }

        // A co-development checkout is identified by the files in it.
        let patches = tempfile::tempdir().unwrap();
        let series = patches.path().join("series");
        std::fs::create_dir_all(&series).unwrap();
        let lock = lock_at("mpp", "c1");
        for name in &lock.patches.as_ref().unwrap().series {
            std::fs::write(
                series.join(format!("{name}.toml")),
                "userspace = [\"001.patch\"]\n",
            )
            .unwrap();
        }
        let trees = [tree("mpp")];
        let dev = || {
            let dev = Some(patches.path());
            keys_with(&lock, &trees, dev, "arm64", &cross_build_env())
                .tree
                .signature()
        };
        std::fs::write(patches.path().join("001.patch"), "one").unwrap();
        let one = dev();
        assert_ne!(one, source(&lock, &trees));
        std::fs::write(patches.path().join("001.patch"), "two").unwrap();
        assert_ne!(one, dev());
    }

    #[test]
    fn collect_sweeps_stale_out_dir_versions_before_staging() {
        let tmp = tempfile::tempdir().unwrap();
        let stage_root = tmp.path().join("userspace");
        let out_dir = tmp.path().join("artifacts");
        std::fs::create_dir_all(&stage_root).unwrap();
        std::fs::create_dir_all(&out_dir).unwrap();
        // A previous build (at different pins) staged 1.6.0 into out_dir. The
        // ffmpeg stage selects from out_dir by highest version, so the stale
        // deb must not survive a fresh stage that produced 1.5.0.
        std::fs::write(out_dir.join("librockchip-mpp1_1.6.0_arm64.deb"), b"stale").unwrap();
        // Another stage's artifact in the shared out_dir stays untouched.
        std::fs::write(
            out_dir.join("u-boot-turing-rk1_2026.04_arm64.deb"),
            b"other",
        )
        .unwrap();
        std::fs::write(
            stage_root.join("librockchip-mpp1_1.5.0_arm64.deb"),
            b"fresh",
        )
        .unwrap();

        let mut mpp_tree = tree("mpp");
        mpp_tree.debs = vec!["librockchip-mpp1".into()];
        let pin = pin_at("mpp", "c");
        let mpp = package(&mpp_tree, &pin);
        let step = null_step();
        let artifacts = collect(&[mpp], &stage_root, &out_dir, &step).unwrap();

        assert_eq!(
            artifacts.debs,
            vec![out_dir.join("librockchip-mpp1_1.5.0_arm64.deb")]
        );
        assert!(!out_dir.join("librockchip-mpp1_1.6.0_arm64.deb").exists());
        assert!(out_dir.join("u-boot-turing-rk1_2026.04_arm64.deb").exists());
    }

    #[test]
    fn package_staged_requires_every_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let stage_root = tmp.path().join("userspace");
        std::fs::create_dir_all(&stage_root).unwrap();
        let mut mpp_tree = tree("mpp");
        mpp_tree.debs = vec!["librockchip-mpp1".into(), "librockchip-mpp-dev".into()];
        let pin = pin_at("mpp", "c");
        let mpp = package(&mpp_tree, &pin);
        // Only the runtime lib present: the package is incomplete.
        std::fs::write(stage_root.join("librockchip-mpp1_1.5.0_arm64.deb"), b"x").unwrap();
        assert!(!package_staged(&stage_root, &mpp).unwrap());
        // Both binaries present: complete.
        std::fs::write(stage_root.join("librockchip-mpp-dev_1.5.0_arm64.deb"), b"x").unwrap();
        assert!(package_staged(&stage_root, &mpp).unwrap());
    }

    #[test]
    fn collect_stages_debs_in_package_order() {
        let tmp = tempfile::tempdir().unwrap();
        let stage_root = tmp.path().join("userspace");
        let out = tmp.path().join("out");
        std::fs::create_dir_all(&stage_root).unwrap();
        for n in [
            "librockchip-mpp1_1_arm64.deb",
            "librga2_2_arm64.deb",
            "librga-dev_2_arm64.deb",
        ] {
            std::fs::write(stage_root.join(n), b"x").unwrap();
        }
        let mut mpp_tree = tree("mpp");
        mpp_tree.debs = vec!["librockchip-mpp1".into()];
        let mut rga_tree = tree("librga");
        rga_tree.debs = vec!["librga2".into(), "librga-dev".into()];
        let mpp_pin = pin_at("mpp", "c");
        let rga_pin = pin_at("librga", "c");
        let packages = vec![package(&mpp_tree, &mpp_pin), package(&rga_tree, &rga_pin)];
        let step = null_step();
        let arts = collect(&packages, &stage_root, &out, &step).unwrap();
        assert_eq!(arts.debs.len(), 3);
        // mpp deb staged before the rga debs (package order preserved).
        assert!(arts.debs[0]
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("librockchip-mpp1_"));
        assert!(arts.debs.iter().all(|p| p.exists()));
    }

    /// Every term of the output key: what the lock pins, the suite and architecture the
    /// package is for, and the root it compiles in.
    ///
    /// The suite says which userland that root is and does not identify the instance of
    /// it. A snapshot-pinned sandbox and a live-mirror one have the same suite and can
    /// contain different compilers.
    #[test]
    fn the_output_key_covers_the_pins_the_suite_the_arch_and_the_sandbox() {
        let trees = [tree("mpp")];
        let lock = lock_at("mpp", "c1");
        let env = cross_build_env();
        let base = output(&lock, &trees);
        assert_eq!(base, output(&lock, &trees));
        assert_ne!(base, output(&lock_at("mpp", "c2"), &trees));
        let mut sid = lock.clone();
        sid.rootfs.as_mut().unwrap().suite = "sid".into();
        assert_ne!(base, output(&sid, &trees));
        let with = |arch: &str, env: &BuildEnv| {
            keys_with(&lock, &trees, None, arch, env).output.signature()
        };
        assert_eq!(base, with("arm64", &env));
        assert_ne!(base, with("armhf", &env));
        let snapshot = BuildEnv {
            sandbox_id: "target-b".into(),
            ..env
        };
        assert_ne!(base, with("arm64", &snapshot));
        // A patch series changes the output through the tree.
        let mut patched = lock.clone();
        patched.patches.as_mut().unwrap().commit = "1".repeat(40);
        assert_ne!(base, output(&patched, &trees));
    }

    /// What was *layered over* the sandbox splits the key too, for every package of the
    /// stage rather than for the one the layer was widened for.
    ///
    /// Enabling an optional tree adds *its* `build_deps` to the one build root the whole
    /// stage shares, so every other tree's `cmake`/`meson` probes see them whether or not
    /// that tree is what is being built. Without this fold, asking for it would change
    /// what the compile detects while leaving the artifact store answering the same
    /// question — which is how a `.deb` built in one environment gets restored into
    /// another.
    #[test]
    fn the_layer_over_that_sandbox_splits_it_for_every_package_in_the_stage() {
        let mut mali = tree("libmali");
        mali.optional = true;
        mali.build_deps = vec!["libgbm-dev".into(), "libwayland-dev".into()];
        let narrow = [tree("mpp"), tree("librga")];
        let wide = [tree("mpp"), tree("librga"), mali];
        let sig = |name: &str, trees: &[UserspaceTree]| {
            let lock = lock_at(name, "c1");
            let env = cross_build_env();
            // Keyed for a tree whether or not `trees` has it: the layer is what differs.
            let tree = tree(name);
            keys(&lock, &tree, &lock.userspace[0], trees, None, "arm64", &env)
                .unwrap()
                .output
                .signature()
        };
        for name in ["mpp", "librga", "libmali"] {
            assert_ne!(
                sig(name, &narrow),
                sig(name, &wide),
                "{name} compiles in the widened root too"
            );
        }
        // And the fold is of the resolved set, not of a flag: the same declarations
        // yield the same key.
        assert_eq!(sig("mpp", &wide), sig("mpp", &wide));
        // Sorted and de-duplicated, which is what makes the key independent of the
        // SoC's declaration order.
        let mut base: Vec<String> = USERSPACE_DEPS.iter().map(|d| (*d).to_string()).collect();
        base.sort();
        assert_eq!(layer_packages(&narrow), base);
        // De-duplicated and sorted, so two trees naming one dependency layer it once and
        // the declaration order cannot move a key.
        let widened = layer_packages(&wide);
        assert!(widened.contains(&"libgbm-dev".to_string()));
        assert!(widened.windows(2).all(|w| w[0] < w[1]), "sorted and unique");
    }

    /// A sandbox whose provisioning fails with a recognisable error, so a test can tell
    /// that the stage went to compile rather than reuse something.
    struct RefusingSandbox;

    impl BuildSandbox for RefusingSandbox {
        fn describe(&self) -> String {
            "refusing (test)".into()
        }
        fn ensure_ready(&self, _step: &Step) -> Result<(), EngineError> {
            Err(EngineError::ArtifactMissing {
                what: "compile".into(),
                location: "test".into(),
            })
        }
        fn base_manifest(&self) -> Option<PathBuf> {
            None
        }
        fn build_root(&self, _: &BuildRootSpec, _: &Step) -> Result<BuildRoot, EngineError> {
            unreachable!("provisioning fails first")
        }
    }

    /// The whole stage against one `librga` tree: `store` as given, and `sandbox_id` as
    /// the identity of the sandbox it would compile in.
    fn run_stage(
        work: &Path,
        store: Option<&Path>,
        sandbox_id: &str,
        sandbox: &dyn BuildSandbox,
    ) -> Result<UserspaceArtifacts, EngineError> {
        let lock = lock_at("librga", "c1");
        let trees = [tree("librga")];
        let out_dir = work.join("out");
        let opts = UserspaceOptions {
            trees: &trees,
            sources: &[],
            patches: None,
            work_dir: work,
            out_dir: &out_dir,
            store,
        };
        let env = BuildEnv {
            sandbox_id: sandbox_id.into(),
            ..cross_build_env()
        };
        let sink = |_e: crate::event::Event| {};
        build_userspace(&lock, &opts, "arm64", &env, sandbox, &sink)
    }

    fn compiles(result: Result<UserspaceArtifacts, EngineError>) -> bool {
        matches!(result, Err(EngineError::ArtifactMissing { what, .. }) if what == "compile")
    }

    /// The `.deb`s an earlier build left in the stage directory are never a result. They
    /// say nothing about the sandbox that compiled them, and a run without the store asks
    /// for a compile.
    #[test]
    fn a_staged_package_is_reused_only_through_the_store() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        let store_root = tmp.path().join("store");
        let staged = stage_dir(&work);
        std::fs::create_dir_all(&staged).unwrap();
        let deb = staged.join("liblibrga_1_arm64.deb");
        std::fs::write(&deb, b"from sandbox A").unwrap();
        assert!(compiles(run_stage(&work, None, "A", &RefusingSandbox)));

        // Stored under sandbox A's key, it is restored for A and for nothing else.
        let store = crate::artstore::ArtifactStore::open(&store_root).unwrap();
        let env = BuildEnv {
            sandbox_id: "A".into(),
            ..cross_build_env()
        };
        let sig = keys_with(
            &lock_at("librga", "c1"),
            &[tree("librga")],
            None,
            "arm64",
            &env,
        )
        .output
        .signature();
        let source = tmp.path().join("liblibrga_1_arm64.deb");
        std::fs::write(&source, b"from sandbox A").unwrap();
        store
            .put(&node_name("librga"), sig.as_str(), &[("deb", &source)])
            .unwrap();
        let built = run_stage(&work, Some(&store_root), "A", &UnusedSandbox).unwrap();
        assert_eq!(std::fs::read(&built.debs[0]).unwrap(), b"from sandbox A");
        assert!(deb.exists());
        assert!(compiles(run_stage(
            &work,
            Some(&store_root),
            "B",
            &RefusingSandbox
        )));

        // A damaged entry is compiled again rather than delivered or refused.
        let entry = store_root
            .join("userspace-librga")
            .join(sig.as_str())
            .join("liblibrga_1_arm64.deb");
        std::fs::write(&entry, b"from sandbox !").unwrap();
        assert!(compiles(run_stage(
            &work,
            Some(&store_root),
            "A",
            &RefusingSandbox
        )));
    }

    /// The packages an entry contains are part of its key. A tree that declares one more
    /// `.deb` does not restore the entry stored without it.
    #[test]
    fn the_declared_packages_split_the_output_key() {
        let mut longer = tree("librga");
        longer.debs.push("librga-dev".into());
        let lock = lock_at("librga", "c1");
        assert_ne!(output(&lock, &[tree("librga")]), output(&lock, &[longer]));
    }
}
