//! Out-of-tree kernel-module build stage.
//!
//! For each kmod the board lists, this stage:
//!
//! - Fetches the pinned driver repo.
//! - Applies its own quilt, plus any boot2deb-authored compat patches.
//! - Builds the module against the freshly built kernel tree with `make M=`.
//! - Packages the resulting `.ko`s as a `<name>-modules-<kver>` `.deb`.
//!
//! That `.deb` installs the modules into `/lib/modules/<kver>/updates/` and runs
//! `depmod` on configure.
//!
//! This is the kernel-side analogue of the userspace-from-git nodes
//! ([`build_userspace`](crate::build::userspace::build_userspace)). The source is a
//! pinned git repo this stage fetches, rather than a series boot2deb authors. The
//! compat patch is the tracked fork's own quilt, and updates are a pin bump.
//!
//! Unlike the userspace node it builds host-side with the kernel's cross toolchain,
//! not the target-arch rootless sandbox. A module links against the kernel's
//! `Module.symvers` and must match its vermagic.
//!
//! Engine side effects (git, make, packaging) live here. The pins it reads are
//! resolved in [`crate::pins`].

use crate::build::kernel;
use crate::build::{self, Archiver, BuildEnv, ControlStanza, NodeKind};
use crate::error::EngineError;
use crate::event::{EventSink, Step};
use crate::git;
use crate::git::PinnedTree;
use crate::package_inputs::Inputs;
use crate::sandbox::{BuildRootSpec, CompileRoot, PackagingSandbox};
use crate::signature::{Signature, SignatureBuilder, SignatureManifest};
use crate::srcfetch::place_tree;
use boot2deb_core::lock::{Lock, PackagePin};
use boot2deb_core::model::{KmodFirmware, ResolvedKmod};
use boot2deb_core::{ImageBuild, ResolvedBuild};
use std::path::{Path, PathBuf};

/// Stage-recipe version for a kmod **tree** signature (Tier-1 fetched+patched tree):
/// bump when the fetch/patch logic that shapes a reused driver tree changes.
const TREE_STAGE_VERSION: u32 = 1;

/// Where this stage's driver trees and packaging scratch live under `work_dir`
/// (`<work_dir>/kmod`) — one directory per declared module inside it. Exposed for the
/// same reason [`kernel::tree_dir`] is. A reader of
/// the tree, such as [`crate::shell`], which starts an interactive session in it, does
/// not restate the layout literal.
pub fn stage_dir(work_dir: &Path) -> PathBuf {
    work_dir.join("kmod")
}

/// Stage-recipe version for a kmod **output** signature (Tier-2 `.deb`): this stage's
/// own logic, folded in as an input. An entry stored under a different version is
/// never restored. Bump it when the build or package logic changes the produced `.deb`
/// in a way the folded inputs do not already capture.
const OUTPUT_STAGE_VERSION: u32 = 7;

/// Stage-recipe version for a kmod **firmware** signature (Tier-2
/// `<name>-firmware.deb`), tracked apart from [`OUTPUT_STAGE_VERSION`] so a change to
/// one archive does not invalidate the other's cached entries. Bump it when the
/// firmware collect or package logic changes the produced `.deb`.
const FIRMWARE_STAGE_VERSION: u32 = 6;

/// Filesystem inputs for the kmod stage. The resolved build contains the descriptors
/// (`subdir`/patches/`make_args`/modules), and the lock the git pins. These are the
/// on-disk locations plus the resolved local-patch paths the CLI expanded.
pub struct KmodOptions<'a> {
    /// The kernel stage's options — reused to reach (and, if a `--stage kmod` run or a
    /// kernel cache hit left no tree, rebuild) the built kernel tree via
    /// [`kernel::ensure_module_tree`].
    pub kernel: &'a kernel::KernelOptions<'a>,
    /// Per-name clone-source overrides (`(name, url-or-path)`) from `--kmod-src`. A
    /// name absent here uses that kmod's locked `source`.
    ///
    /// Keyed by name because a board declares several modules, unlike the single-tree
    /// axes whose `--*-src` flags take a bare source. The override redirects only
    /// *where* the tree is cloned from. The commit is still the lock's, so a local
    /// mirror is a faster fetch and never a different build.
    pub sources: &'a [(String, String)],
    /// Per-name resolved local-patch paths (`(name, [abs path, …])`) — each kmod's
    /// `local_patches`, expanded from bare filenames to absolute paths by the CLI, in
    /// apply order. A name absent here applies no local patch.
    pub local_patches: &'a [(String, Vec<PathBuf>)],
    /// Scratch dir. Each fetched and patched driver tree is `<work>/kmod/<name>`, and
    /// the packaging stage lives beside it.
    pub work_dir: &'a Path,
    /// Directory the produced `.deb`s are staged into.
    pub out_dir: &'a Path,
    /// The root the modules and firmware `.deb`s are archived in.
    ///
    /// Provisioned lazily by this stage: a build whose kmod artifacts all restore from
    /// the cache archives nothing and does not pay for a bootstrap. Its identity is
    /// folded into both output signatures — it decides the archive bytes.
    pub packaging: &'a PackagingSandbox,
    /// Root of the Tier-2 artifact store, or `None` to disable output caching. A hit
    /// restores the `.deb` without touching the kernel tree. A miss builds and stores
    /// it.
    pub store: Option<&'a Path>,
}

/// The kmod `.deb`s produced by [`build_kmods`], in declared order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KmodArtifacts {
    /// One `<name>-modules-<kver>` `.deb` per built device kmod.
    pub debs: Vec<PathBuf>,
}

/// Run the kmod stage, emitting its [`Event`](crate::event::Event)s to `sink`.
///
/// Reads the [`Lock`] for the `[[kmods]]` pins and the build's image half for the module
/// descriptors. Each kmod is cached under its [`keys`], so a no-change
/// rebuild restores the `.deb` without rebuilding either tree.
pub fn build_kmods(
    ib: ImageBuild,
    lock: &Lock,
    opts: &KmodOptions,
    env: &BuildEnv,
    sink: &dyn EventSink,
) -> Result<KmodArtifacts, EngineError> {
    let ImageBuild { build, .. } = ib;
    let kmods = build::nodes::kmods(build).map_err(|why| NodeKind::Kmod.not_applicable(why))?;
    let step = Step::start(sink, "kmod");

    let kernel = kernel::keys(
        build,
        lock,
        opts.kernel.fragments,
        opts.kernel.device_dts,
        build::dev_patches(opts.kernel.patches),
        env,
    )?
    .linked
    .signature();

    let mut debs = Vec::new();
    for (idx, k) in kmods.iter().enumerate() {
        let pin = pin_for(lock, k)?;
        let local_patches = local_patches_for(opts.local_patches, &k.name);
        let target = KmodTarget {
            k,
            pin,
            local_patches,
            keys: keys(build, k, pin, local_patches, &kernel, env)?,
        };
        // One kmod yields the per-kernel modules deb and, when it ships firmware, a
        // companion `<name>-firmware` deb.
        let produced = build_one(build, lock, opts, env, &target, &step)?;
        debs.extend(produced);
        step.progress((100 * (idx + 1) / kmods.len()) as u8);
    }
    step.finish();
    Ok(KmodArtifacts { debs })
}

/// The lock's pin for `k`.
///
/// # Errors
///
/// [`EngineError::ArtifactMissing`] for a lock without one, which `update` writes.
pub(crate) fn pin_for<'a>(lock: &'a Lock, k: &ResolvedKmod) -> Result<&'a PackagePin, EngineError> {
    lock.kmods
        .iter()
        .find(|p| p.name == k.name)
        .ok_or_else(|| EngineError::ArtifactMissing {
            what: format!("lock pin for kmod '{}' (run `boot2deb update`)", k.name),
            location: "[[kmods]]".into(),
        })
}

/// One out-of-tree module as this build resolves it: its declaration, the commit the
/// lock pins it at, the boot2deb-side compat patches applied on top, and the keys of the
/// three together.
///
/// A struct because they are one thing — "the driver this iteration builds". Splitting
/// them across positional arguments would let a call site pass one kmod's patches with
/// another's pin.
struct KmodTarget<'a> {
    /// The resolved `kmods/<name>.toml`: repo, subdir, modules, make args, firmware.
    k: &'a ResolvedKmod,
    /// The lock's `[[kmods]]` entry for it — the exact commit to fetch.
    pin: &'a PackagePin,
    /// The device's own compat patches for this driver, in apply order.
    local_patches: &'a [PathBuf],
    /// What it is cached under.
    keys: KmodKeys,
}

/// Where a produced `.deb` is archived and what stamps it: the packaging root, the
/// stage's scratch, and the `SOURCE_DATE_EPOCH` the archive records.
///
/// A struct because all three describe the *archiving*, not the driver — the same three
/// values serve the modules deb and the firmware deb, and neither of those cares which
/// is which beyond handing them straight to `dpkg-deb`.
#[derive(Clone, Copy)]
struct DebArchive<'a> {
    /// The stage's scratch root; the pkg-stage and the produced `.deb` live under it.
    stage_root: &'a Path,
    /// The host-arch root `dpkg-deb` runs in, so the archive is a function of the lock
    /// rather than of the build host's `dpkg`.
    packaging: &'a PackagingSandbox,
    /// The deterministic timestamp every archived member takes.
    epoch: u64,
}

/// Build and package one device kmod, restoring from the Tier-2 cache on a hit. Returns
/// the per-kernel modules `.deb` and, when the kmod ships firmware, the companion
/// `<name>-firmware` `.deb` after it (declared install order).
fn build_one(
    build: &ResolvedBuild,
    lock: &Lock,
    opts: &KmodOptions,
    env: &BuildEnv,
    target: &KmodTarget,
    step: &Step,
) -> Result<Vec<PathBuf>, EngineError> {
    let KmodTarget {
        k,
        pin,
        local_patches,
        keys,
    } = target;
    // Derived rather than taken: it is a function of `opts.work_dir`, and a second
    // parameter for it would let a caller hand over a root the stage does not own.
    let stage_root = &stage_dir(opts.work_dir);

    // Tier-2 probes first, each keyed without a tree. Restoring is the whole point of not
    // materializing one, so probe both up front.
    let restore = |node: &str, man: &SignatureManifest| {
        let sig = man.signature();
        build::restore_stage_outputs(opts.store, node, &sig, opts.out_dir, &["deb"], step)
    };
    let mod_node = node_name(&k.name);
    let mod_cached = restore(&mod_node, &keys.modules)?;
    let fw_node = firmware_node_name(&k.name);
    let fw_cached = match &keys.firmware {
        Some(man) => restore(&fw_node, man)?,
        None => None,
    };

    let need_modules = mod_cached.is_none();
    let need_firmware = k.firmware.is_some() && fw_cached.is_none();

    // Everything cached: return the restored debs without touching any tree.
    if !need_modules && !need_firmware {
        let mut debs = vec![mod_cached.expect("modules cache hit")[0].clone()];
        if let Some(hit) = fw_cached {
            debs.push(hit[0].clone());
        }
        return Ok(debs);
    }

    // At least one deb must be built, and both the module and the firmware come from the
    // fetched+patched driver tree — so materialize it once here (reused when the commit +
    // patch set are unchanged). The kernel tree is materialized only for a modules build.
    let driver_tree = stage_root.join(&k.name);
    let source = source_for(opts, &k.name).unwrap_or(&pin.source);
    build::reuse_or_refresh_tree(
        &driver_tree,
        &keys.tree,
        &format!("kmod {}", k.name),
        step,
        || {
            let pin = PinnedTree {
                what: &format!("kmod {}", k.name),
                url: source,
                reference: &pin.reference,
                commit: &pin.commit,
            };
            place_tree(&pin, env.source_cache.as_deref(), &driver_tree, step)
        },
        || apply_patches(k, local_patches, &driver_tree, step),
    )?;
    let epoch = crate::git::commit_epoch(&driver_tree, &pin.commit)?;

    let mut debs = Vec::new();

    // The modules deb: build against the kernel tree, or restore the cache hit.
    if need_modules {
        let ktree = kernel::ensure_module_tree(build, lock, opts.kernel, env, step)?;
        let kver = kernel::release(&ktree)?;
        let subdir = driver_tree.join(&k.subdir);
        // The *kernel's* cross root, not a root of this stage's own: an out-of-tree
        // module links against the kernel tree's `Module.symvers`, so it has to be built
        // by the compiler that produced them. A second root at the same suite would
        // usually agree and would silently not, which `insmod` reports as a vermagic
        // mismatch on the board rather than as a build failure here.
        //
        // It is layered with the kernel's own build-dependencies, since an out-of-tree
        // module build *is* a kbuild invocation over the kernel's tree. Sharing the stage
        // name would share the overlay upper with a kernel build in the same run, so it
        // takes its own.
        let cr = build::stage_root(
            opts.kernel.cross,
            &BuildRootSpec {
                packages: kernel::BUILD_DEPS,
                pool: None,
                stage: "kmod",
            },
            &[opts.kernel.work_dir.to_path_buf(), stage_root.to_path_buf()],
            step,
        )?;
        let mk = ModuleMake {
            build,
            env,
            ktree: &ktree,
            revision: crate::build::kernel_pin(lock)?.revision,
            tree: &driver_tree,
            subdir: &subdir,
            k,
            cr: &cr,
            step,
        };
        compile_module(&mk, epoch)?;
        let pkg_stage = stage_root.join(format!("{}-pkg", k.name));
        build::remove_tree(&pkg_stage)?;
        install_modules(&mk, &kver, &pkg_stage, epoch)?;
        let deb = package_deb(
            k,
            &deb_version(pin),
            &kver,
            build.arch.debian_arch(),
            &pkg_stage,
            DebArchive {
                stage_root,
                packaging: opts.packaging,
                epoch,
            },
            step,
        )?;
        let staged = build::stage_artifact(opts.out_dir, &deb)?;
        build::store_stage_outputs(
            opts.store,
            &mod_node,
            &keys.modules.signature(),
            &[("deb", staged.as_path())],
            step,
        )?;
        step.log(format!("staged {}", crate::publish::file_name(&staged)));
        debs.push(staged);
    } else {
        debs.push(mod_cached.expect("modules cache hit")[0].clone());
    }

    // The firmware deb: package from the driver tree, or restore the cache hit.
    if let (Some(fw), Some(man)) = (k.firmware.as_ref(), &keys.firmware) {
        if need_firmware {
            let deb = package_firmware_deb(
                k,
                fw,
                &deb_version(pin),
                &driver_tree,
                DebArchive {
                    stage_root,
                    packaging: opts.packaging,
                    epoch,
                },
                step,
            )?;
            let staged = build::stage_artifact(opts.out_dir, &deb)?;
            build::store_stage_outputs(
                opts.store,
                &fw_node,
                &man.signature(),
                &[("deb", staged.as_path())],
                step,
            )?;
            step.log(format!("staged {}", crate::publish::file_name(&staged)));
            debs.push(staged);
        } else {
            debs.push(fw_cached.expect("firmware cache hit")[0].clone());
        }
    }

    Ok(debs)
}

/// Apply the driver repo's own quilt and then the local compat patches, all with
/// `git apply -p1` (the patches are unified diffs, not `git am` mbox). A patch that will
/// not apply is a hard error naming it — never a silent skip, which would ship an
/// unpatched driver.
fn apply_patches(
    k: &ResolvedKmod,
    local_patches: &[PathBuf],
    tree: &Path,
    step: &Step,
) -> Result<(), EngineError> {
    for name in &k.repo_patches {
        let patch = tree.join(&k.patch_dir).join(name);
        git_apply(tree, &patch, step)?;
    }
    for patch in local_patches {
        git_apply(tree, patch, step)?;
    }
    Ok(())
}

/// `git -C <tree> apply -p1 <patch>`, erroring with the patch path on failure.
fn git_apply(tree: &Path, patch: &Path, step: &Step) -> Result<(), EngineError> {
    if !patch.exists() {
        return Err(EngineError::ArtifactMissing {
            what: format!("kmod patch {}", patch.display()),
            location: tree.display().to_string(),
        });
    }
    let mut cmd = git::command(Some(tree));
    cmd.args(["apply", "-p1", "--verbose"]).arg(patch);
    build::run(cmd, "git", &format!("git apply {}", patch.display()), step)
}

/// The context every `make M=` invocation for one kmod shares: which kernel tree to build
/// against, which subdir of the fetched driver tree contains the module sources, and the
/// descriptors that shape the command line and its environment. Held together because the
/// compile and the install are one `make` conversation against a single kernel tree —
/// splitting the kernel tree from the subdir it is invoked over would let them disagree.
struct ModuleMake<'a> {
    /// Supplies `ARCH` and the cross toolchain via [`kbuild_env`].
    build: &'a ResolvedBuild,
    /// Supplies `-j` and the `CROSS_COMPILE` prefix.
    env: &'a BuildEnv,
    /// The built kernel tree, passed as `make -C`. Modules link against its
    /// `Module.symvers`, so it must be the tree whose vermagic the `.deb` claims.
    ktree: &'a Path,
    /// The kernel's revision from the lock, passed on to [`kbuild_env`] so the module
    /// build sees the variables the kernel's own build did.
    revision: u32,
    /// The fetched driver tree, mapped out of the module's debug information with the
    /// kernel tree ([`kernel::kbuild_env`]).
    tree: &'a Path,
    /// Absolute path to `<driver_tree>/<subdir>`, passed as `M=`.
    subdir: &'a Path,
    /// The kmod descriptor: `make_args` overrides and the module set to ship.
    k: &'a ResolvedKmod,
    /// The cross root both `make` runs happen in — the same one that built `ktree`, so
    /// the module is compiled by the compiler whose `Module.symvers` it links against.
    /// Anything else is a vermagic mismatch the module only reveals at `insmod` time.
    /// Its binds include the kernel tree, the driver tree, and the staging directory
    /// `modules_install` writes into.
    cr: &'a CompileRoot,
    /// Sink for the two `make` runs' output.
    step: &'a Step<'a>,
}

/// `make -C <ktree> M=<subdir> [make_args] modules` (after a `clean`), with the kernel's
/// `ARCH`/`SOURCE_DATE_EPOCH` and cross toolchain. The `make_args` (bare `KEY=VALUE`,
/// validated at resolve) are command-line overrides — how a board selects a build option
/// like the direct-probe SDIO path or drops a module that will not build.
fn compile_module(mk: &ModuleMake, epoch: u64) -> Result<(), EngineError> {
    // A clean first, so a make_args change (which kbuild does not track per-object) never
    // links stale objects into the module.
    let vars = kbuild_env(mk, epoch);
    let mut clean = build::make_argv(mk.ktree, mk.env.jobs());
    clean.push(format!("M={}", mk.subdir.display()));
    clean.push("clean".to_string());
    build::run_in_root(
        mk.cr,
        mk.ktree,
        &clean,
        &vars,
        &format!("make M= clean ({})", mk.k.name),
        None,
        mk.step,
    )?;

    let mut argv = build::make_argv(mk.ktree, mk.env.jobs());
    argv.push(format!("M={}", mk.subdir.display()));
    argv.extend(mk.k.make_args.iter().cloned());
    argv.push("modules".to_string());
    build::run_in_root(
        mk.cr,
        mk.ktree,
        &argv,
        &vars,
        &format!("make M= modules ({})", mk.k.name),
        None,
        mk.step,
    )
}

/// `make … modules_install` into `pkg_stage`, landing the `.ko`s under
/// `/lib/modules/<kver>/updates/`. `DEPMOD=/bin/true` skips the in-place depmod (the deb
/// runs the real one on the installed kernel); `INSTALL_MOD_STRIP=1` strips debug info.
/// Then prunes everything under `lib/modules/<kver>/` except `updates/` (the stray
/// `modules.order`/`modules.builtin` the install writes would shadow the kernel deb's),
/// and, when the device lists a module set, verifies each is present and drops extras.
fn install_modules(
    mk: &ModuleMake,
    kver: &str,
    pkg_stage: &Path,
    epoch: u64,
) -> Result<(), EngineError> {
    std::fs::create_dir_all(pkg_stage).map_err(|s| EngineError::io(pkg_stage, s))?;
    let mut argv = build::make_argv(mk.ktree, mk.env.jobs());
    argv.extend([
        format!("M={}", mk.subdir.display()),
        format!("INSTALL_MOD_PATH={}", pkg_stage.display()),
        "INSTALL_MOD_DIR=updates".to_string(),
        "INSTALL_MOD_STRIP=1".to_string(),
        "DEPMOD=/bin/true".to_string(),
    ]);
    argv.extend(mk.k.make_args.iter().cloned());
    argv.push("modules_install".to_string());
    build::run_in_root(
        mk.cr,
        mk.ktree,
        &argv,
        &kbuild_env(mk, epoch),
        &format!("make M= modules_install ({})", mk.k.name),
        None,
        mk.step,
    )?;

    let mods_dir = pkg_stage.join(format!("lib/modules/{kver}"));
    let updates = mods_dir.join("updates");
    if !updates.exists() {
        return Err(EngineError::ArtifactMissing {
            what: format!("built modules for kmod '{}' under updates/", mk.k.name),
            location: updates.display().to_string(),
        });
    }
    // Keep only `updates/` under `lib/modules/<kver>/`.
    for entry in std::fs::read_dir(&mods_dir).map_err(|s| EngineError::io(&mods_dir, s))? {
        let entry = entry.map_err(|s| EngineError::io(&mods_dir, s))?;
        if entry.file_name() != std::ffi::OsStr::new("updates") {
            let p = entry.path();
            if is_real_dir(&entry)? {
                std::fs::remove_dir_all(&p).map_err(|s| EngineError::io(&p, s))?;
            } else {
                std::fs::remove_file(&p).map_err(|s| EngineError::io(&p, s))?;
            }
        }
    }
    prune_and_verify_modules(&updates, mk.k, mk.step)
}

/// When the device lists a `modules` set, verify each listed `.ko` was built and remove
/// any the build produced that are not listed (so the deb ships exactly the intended set,
/// e.g. Wi-Fi without a Bluetooth helper that is out of scope). An empty set ships all.
///
/// `modules_install` preserves each module's build-relative subdirectory, so a module
/// is installed at `updates/<subdir>/<name>.ko` (e.g. `updates/aic8800_bsp/aic8800_bsp.ko`),
/// not flat under `updates/`. The `.ko` set is therefore collected recursively, matched
/// by basename; pruning an unlisted module also removes any subdirectory it emptied.
fn prune_and_verify_modules(
    updates: &Path,
    k: &ResolvedKmod,
    step: &Step,
) -> Result<(), EngineError> {
    if k.modules.is_empty() {
        return Ok(());
    }
    let want: Vec<String> = k
        .modules
        .iter()
        .map(|m| m.strip_suffix(".ko").unwrap_or(m).to_string())
        .collect();
    let mut kos = Vec::new();
    collect_ko(updates, &mut kos)?;
    // Present modules, by basename stem.
    let mut present: Vec<String> = Vec::new();
    for ko in &kos {
        let stem = ko
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        if want.iter().any(|w| w == &stem) {
            present.push(stem);
        } else {
            std::fs::remove_file(ko).map_err(|s| EngineError::io(ko, s))?;
            step.log(format!("dropped unlisted module {}", ko.display()));
        }
    }
    for w in &want {
        if !present.contains(w) {
            return Err(EngineError::ArtifactMissing {
                what: format!(
                    "module '{w}.ko' named in device_kmods '{}' but not built",
                    k.name
                ),
                location: updates.display().to_string(),
            });
        }
    }
    prune_empty_dirs(updates)?;
    Ok(())
}

/// Whether `entry` is a directory itself. A symlink to one is not: what a build linked to
/// can be outside the staged tree, and these walks remove files.
fn is_real_dir(entry: &std::fs::DirEntry) -> Result<bool, EngineError> {
    let kind = entry
        .file_type()
        .map_err(|s| EngineError::io(&entry.path(), s))?;
    Ok(kind.is_dir())
}

/// Collect every `.ko` under `dir`, recursing into subdirectories (modules install into
/// their build-relative subdir, not flat).
fn collect_ko(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), EngineError> {
    for entry in std::fs::read_dir(dir).map_err(|s| EngineError::io(dir, s))? {
        let entry = entry.map_err(|s| EngineError::io(dir, s))?;
        let path = entry.path();
        if is_real_dir(&entry)? {
            collect_ko(&path, out)?;
        } else if path.extension().and_then(|e| e.to_str()) == Some("ko") {
            out.push(path);
        }
    }
    Ok(())
}

/// Remove now-empty subdirectories under `root` (but not `root` itself) left after
/// pruning unlisted modules, so the deb ships no empty module directories.
fn prune_empty_dirs(root: &Path) -> Result<(), EngineError> {
    for entry in std::fs::read_dir(root).map_err(|s| EngineError::io(root, s))? {
        let entry = entry.map_err(|s| EngineError::io(root, s))?;
        let path = entry.path();
        if is_real_dir(&entry)? {
            prune_empty_dirs(&path)?;
            if std::fs::read_dir(&path)
                .map_err(|s| EngineError::io(&path, s))?
                .next()
                .is_none()
            {
                std::fs::remove_dir(&path).map_err(|s| EngineError::io(&path, s))?;
            }
        }
    }
    Ok(())
}

/// Package the staged module tree as `<name>-modules-<kver>_<version>_<arch>.deb`: a
/// `Depends: linux-image-<kver>` so apt configures the kernel first, and a `postinst`
/// and `postrm` that run `depmod -a <kver>` so `modprobe` and SDIO modalias autoprobe
/// resolve the `updates/` module. Archived by [`build::write_deb`] in the build's packaging
/// root, which clamps member mtimes to the driver commit's date and states the
/// compressor.
fn package_deb(
    k: &ResolvedKmod,
    version: &str,
    kver: &str,
    arch: &str,
    pkg_stage: &Path,
    archive: DebArchive,
    step: &Step,
) -> Result<PathBuf, EngineError> {
    let DebArchive {
        stage_root,
        packaging,
        epoch,
    } = archive;
    let pkg = package_name(&k.name, kver);

    // Data modes uniform (dirs 0755, `.ko` 0644) so the host umask does not leak in.
    build::normalize_data_tree(pkg_stage)?;
    build::write_deb(
        Archiver::Packaging(packaging),
        stage_root,
        pkg_stage,
        &modules_control(
            &pkg,
            version,
            arch,
            &format!("linux-image-{kver}, kmod"),
            k,
            kver,
        ),
        &[
            ("postinst", postinst_script(kver)),
            ("postrm", postrm_script(kver)),
        ],
        epoch,
        step,
    )
}

/// Package the firmware the kmod ships as `<name>-firmware_<version>_all.deb`: an
/// `Architecture: all` package with **no** kernel dependency, so it is not tied to a
/// kernel release and does not collide with a second kernel's modules deb over the same
/// firmware path (the reason firmware is its own deb, not folded into the per-kver one).
/// All regular files directly under `<driver_tree>/<subdir>` are staged at the declared
/// `install` path; subdirectories are not descended. A symbolic link is followed only to
/// a file in the driver tree ([`firmware_files`]).
fn package_firmware_deb(
    k: &ResolvedKmod,
    fw: &KmodFirmware,
    version: &str,
    driver_tree: &Path,
    archive: DebArchive,
    step: &Step,
) -> Result<PathBuf, EngineError> {
    let DebArchive {
        stage_root,
        packaging,
        epoch,
    } = archive;
    let src = driver_tree.join(&fw.subdir);
    if !src.is_dir() {
        return Err(EngineError::ArtifactMissing {
            what: format!(
                "firmware source dir for kmod '{}' (subdir {})",
                k.name, fw.subdir
            ),
            location: src.display().to_string(),
        });
    }
    let pkg_stage = stage_root.join(format!("{}-fw-pkg", k.name));
    build::remove_tree(&pkg_stage)?;
    let dest = pkg_stage.join(&fw.install);
    std::fs::create_dir_all(&dest).map_err(|s| EngineError::io(&dest, s))?;
    let files = firmware_files(&k.name, driver_tree, &src)?;
    let count = files.len();
    for (name, real) in &files {
        let to = dest.join(name);
        std::fs::copy(real, &to).map_err(|s| EngineError::io(&to, s))?;
    }
    if count == 0 {
        return Err(EngineError::ArtifactMissing {
            what: format!("firmware files for kmod '{}' under {}", k.name, fw.subdir),
            location: src.display().to_string(),
        });
    }

    let pkg = firmware_package_name(&k.name);
    // Uniform data modes (dirs 0755, files 0644) so the host umask does not leak in.
    build::normalize_data_tree(&pkg_stage)?;
    build::write_deb(
        Archiver::Packaging(packaging),
        stage_root,
        &pkg_stage,
        &firmware_control(&pkg, version, &k.name, count),
        &[],
        epoch,
        step,
    )
}

/// The files directly in the firmware directory `src` of the driver tree `tree`, as
/// `(name, the file it leads to)`, sorted by name.
///
/// # Errors
///
/// [`EngineError::FirmwareLinkLeavesTree`] for a link, `src` itself included, that leads
/// out of `tree` or nowhere. A link to a directory in the tree is skipped, like a
/// directory.
fn firmware_files(
    kmod: &str,
    tree: &Path,
    src: &Path,
) -> Result<Vec<(std::ffi::OsString, PathBuf)>, EngineError> {
    let tree = tree.canonicalize().map_err(|s| EngineError::io(tree, s))?;
    let inside = |path: &Path| {
        path.canonicalize()
            .ok()
            .filter(|real| real.starts_with(&tree))
            .ok_or_else(|| EngineError::FirmwareLinkLeavesTree {
                kmod: kmod.to_string(),
                path: path.display().to_string(),
            })
    };
    inside(src)?;
    let mut files = Vec::new();
    for entry in std::fs::read_dir(src).map_err(|s| EngineError::io(src, s))? {
        let entry = entry.map_err(|s| EngineError::io(src, s))?;
        let real = inside(&entry.path())?;
        if real.is_file() {
            files.push((entry.file_name(), real));
        }
    }
    files.sort();
    Ok(files)
}

/// Apply the kernel's kbuild env (`ARCH`, `SOURCE_DATE_EPOCH`, the kernel and
/// driver trees' prefix maps) plus the cross toolchain to a `make` command — shared by
/// the module compile and install steps.
fn kbuild_env(mk: &ModuleMake, epoch: u64) -> Vec<(String, String)> {
    let mut vars = kernel::kbuild_env(mk.build, Some(epoch), mk.revision, &[mk.ktree, mk.tree]);
    vars.extend(mk.env.cross_env());
    vars
}

/// The deb package name: `<name>-modules-<kver>` (embeds the kernel release, like
/// `linux-image-<kver>`, so it is tied to the exact kernel it links into).
fn package_name(name: &str, kver: &str) -> String {
    format!("{name}-modules-{kver}")
}

/// The firmware deb package name: `<name>-firmware` (no kver — firmware is not tied to a
/// kernel release, so one package serves every installed kernel).
fn firmware_package_name(name: &str) -> String {
    format!("{name}-firmware")
}

/// The version of a module or firmware package, from the driver's ref, its commit and the
/// lock's [`revision`](PackagePin::revision)
/// ([`source_deb_version`](boot2deb_core::version::source_deb_version)): `0-2+g<commit12>`
/// for a branch, `1.4-2` for a release tag.
///
/// The revision moves on with every input of either package, so `apt` reads each rebuild
/// from another lock as an upgrade.
fn deb_version(pin: &PackagePin) -> String {
    boot2deb_core::version::source_deb_version(&pin.reference, &pin.commit, pin.revision)
}

/// The modules package's `DEBIAN/control` fields. Pure, so the metadata is testable without
/// `dpkg-deb`.
fn modules_control<'a>(
    pkg: &'a str,
    version: &'a str,
    arch: &'a str,
    depends: &'a str,
    k: &ResolvedKmod,
    kver: &str,
) -> ControlStanza<'a> {
    ControlStanza {
        package: pkg,
        version,
        section: "kernel",
        architecture: arch,
        depends: Some(depends),
        synopsis: format!("{} out-of-tree kernel module for {kver}", k.name),
        description: vec![
            "Out-of-tree driver built against the boot2deb kernel and installed under".into(),
            format!("/lib/modules/{kver}/updates/. Rebuilt whenever the kernel is repinned."),
        ],
    }
}

/// The firmware package's `DEBIAN/control` fields: `Architecture: all`, no `Depends`, so
/// it installs independently of any kernel. Pure, so the metadata is testable without
/// `dpkg-deb`.
fn firmware_control<'a>(
    pkg: &'a str,
    version: &'a str,
    driver: &str,
    file_count: usize,
) -> ControlStanza<'a> {
    ControlStanza {
        package: pkg,
        version,
        section: "kernel",
        architecture: "all",
        depends: None,
        synopsis: format!("{driver} device firmware ({file_count} files)"),
        description: vec![
            format!("Firmware blobs the {driver} out-of-tree driver loads, taken from the same"),
            "pinned upstream repo as the driver so the two move together. Rebuilt whenever".into(),
            "the driver is repinned.".into(),
        ],
    }
}

/// The modules package's `postinst`: index the new modules, so `modprobe` and the
/// kernel's own module autoloading find them.
///
/// A `depmod` that fails is a package that did not install. Its modules would be on the
/// disk and never load.
fn postinst_script(kver: &str) -> String {
    format!("#!/bin/sh\nset -e\ndepmod -a {kver}\n")
}

/// The modules package's `postrm`: drop the removed modules from the index.
///
/// Only while that kernel is still installed. Removed together with its kernel, the
/// module leaves no index to write. A failure here is printed and does not stop the
/// removal: the files are gone, and a half-removed package helps nobody.
fn postrm_script(kver: &str) -> String {
    format!(
        "#!/bin/sh\n\
         set -e\n\
         if [ -d /lib/modules/{kver}/kernel ]; then\n\
         \x20   depmod -a {kver} || echo \"warning: depmod failed for {kver}\" >&2\n\
         fi\n"
    )
}

/// What the module packages and the firmware package of one driver are built from.
///
/// `local_patches` count by content, in apply order. The kernel is not here. A module
/// package has the kernel's release in its name, so another kernel is another package.
///
/// # Errors
///
/// [`EngineError::Io`] for a local patch that cannot be read.
pub(crate) fn inputs(
    pin: &PackagePin,
    k: &ResolvedKmod,
    local_patches: &[PathBuf],
) -> Result<Inputs, EngineError> {
    // Destructured in full, so a field added to either model is a compile error here
    // until its part in the digest and the cache keys is decided.
    let ResolvedKmod {
        name,
        subdir,
        patch_dir,
        repo_patches,
        make_args,
        modules,
        firmware,
        // By content, as `local_patches`.
        local_patches: _,
        // Shown to the operator. No package contains it.
        description: _,
        // The pin's.
        git: _,
        git_ref: _,
    } = k;
    let PackagePin {
        name: _,
        reference,
        commit,
        source: _,
        // None. A module's patches are `repo_patches` and the local ones.
        patches: _,
        // In both packages' version, so in both keys, and moved on by the digest.
        revision: _,
        inputs_sha256: _,
    } = pin;
    let mut inputs = Inputs::new();
    inputs
        .one("name", name)
        .one("ref", reference)
        .one("commit", commit)
        .one("subdir", subdir)
        .one("patch_dir", patch_dir)
        .ordered("repo_patch", repo_patches)
        .ordered("local_patch", local_patch_fingerprints(local_patches)?)
        .ordered("make_arg", make_args)
        .set("module", modules);
    if let Some(KmodFirmware { subdir, install }) = firmware {
        inputs
            .one("firmware.subdir", subdir)
            .one("firmware.install", install);
    }
    Ok(inputs)
}

/// The cache keys of one driver ([`keys`]).
#[derive(Debug, Clone)]
pub struct KmodKeys {
    /// The Tier-1 manifest of the fetched and patched driver tree.
    pub tree: SignatureManifest,
    /// The Tier-2 manifest of the `<name>-modules-<kver>` package, under [`node_name`].
    pub modules: SignatureManifest,
    /// The Tier-2 manifest of the `<name>-firmware` package, under
    /// [`firmware_node_name`], for a driver that ships one.
    pub firmware: Option<SignatureManifest>,
}

/// The cache keys of one driver.
///
/// The tree key folds the commit, which content-addresses the driver repo and its quilt,
/// and the patches applied. What only the build reads is not in it.
///
/// Both output keys fold the tree key, the driver's inputs, the packages' version and the
/// packaging root that archives them. The modules' adds what the modules are linked
/// against and compiled by: `kernel`, the key of the kernel tree
/// ([`KernelKeys::linked`](kernel::KernelKeys::linked)), and the cross root's identity.
/// The firmware is compiled by nothing and is `Architecture: all`, so its key has
/// neither.
pub fn keys(
    build: &ResolvedBuild,
    k: &ResolvedKmod,
    pin: &PackagePin,
    local_patches: &[PathBuf],
    kernel: &Signature,
    env: &BuildEnv,
) -> Result<KmodKeys, EngineError> {
    let mut b = SignatureBuilder::new(&node_name(&k.name), TREE_STAGE_VERSION);
    b.fold_scalar("commit", &pin.commit)
        .fold_scalar("patch_dir", &k.patch_dir)
        .fold_ordered("patches", &k.repo_patches)
        .fold_ordered("local_patches", &local_patch_fingerprints(local_patches)?);
    let tree = b.manifest();
    let inputs = inputs(pin, k, local_patches)?;
    let output = |node: &str, version: u32| {
        let mut b = SignatureBuilder::new(node, version);
        b.fold_dep(&tree.signature());
        inputs.fold_into(&mut b);
        b.fold_scalar("version", &deb_version(pin))
            .fold_scalar("packaging", &env.packaging_id);
        b
    };
    let mut modules = output(&node_name(&k.name), OUTPUT_STAGE_VERSION);
    modules
        .fold_dep(kernel)
        .fold_scalar("arch", build.arch.debian_arch())
        .fold_set("build_deps", kernel::BUILD_DEPS);
    env.fold_cross(&mut modules);
    Ok(KmodKeys {
        modules: modules.manifest(),
        firmware: k
            .firmware
            .is_some()
            .then(|| output(&firmware_node_name(&k.name), FIRMWARE_STAGE_VERSION).manifest()),
        tree,
    })
}

/// The `kmod:<name>` build/cache node label.
pub fn node_name(name: &str) -> String {
    boot2deb_core::pins::PinKind::Kmod(name.to_string()).label()
}

/// The `kmod-fw:<name>` build/cache node label for the companion firmware deb.
pub fn firmware_node_name(name: &str) -> String {
    format!("kmod-fw:{name}")
}

/// Fingerprint each local patch file's content, so an edited compat shim restamps.
fn local_patch_fingerprints(patches: &[PathBuf]) -> Result<Vec<String>, EngineError> {
    patches.iter().map(|p| build::file_fingerprint(p)).collect()
}

/// The resolved local-patch paths for a named kmod (empty when it declares none).
pub(crate) fn local_patches_for<'a>(
    local_patches: &'a [(String, Vec<PathBuf>)],
    name: &str,
) -> &'a [PathBuf] {
    local_patches
        .iter()
        .find(|(n, _)| n == name)
        .map(|(_, v)| v.as_slice())
        .unwrap_or(&[])
}

/// A per-name clone-source override, when one was given.
fn source_for<'a>(opts: &'a KmodOptions, name: &str) -> Option<&'a str> {
    opts.sources
        .iter()
        .find(|(n, _)| n == name)
        .map(|(_, s)| s.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{cross_build_env, null_step, rk1_build};

    fn kmod() -> ResolvedKmod {
        ResolvedKmod {
            name: "aic8800".into(),
            description: "AIC8800 SDIO Wi-Fi".into(),
            git: "https://github.com/radxa-pkg/aic8800.git".into(),
            git_ref: "main".into(),
            subdir: "src/SDIO/driver_fw/driver/aic8800".into(),
            patch_dir: "debian/patches".into(),
            repo_patches: vec!["fix-sdio-firmware-path.patch".into()],
            local_patches: vec![],
            make_args: vec!["CONFIG_FDRV_NO_REG_SDIO=y".into()],
            modules: vec!["aic8800_bsp".into(), "aic8800_fdrv".into()],
            firmware: None,
        }
    }

    fn pin(reference: &str) -> PackagePin {
        PackagePin {
            name: "aic8800".into(),
            source: "https://github.com/radxa-pkg/aic8800.git".into(),
            reference: reference.into(),
            commit: "a".repeat(40),
            revision: 1,
            inputs_sha256: "0".repeat(64),
            patches: None,
        }
    }

    fn kernel_sig(commit: &str) -> Signature {
        let mut b = SignatureBuilder::new("kernel", 1);
        b.fold_scalar("commit", commit);
        b.manifest().signature()
    }

    #[test]
    fn deb_version_is_the_release_and_the_lock_revision() {
        let version = |reference: &str, revision: u32| {
            let mut p = pin(reference);
            p.revision = revision;
            deb_version(&p)
        };
        assert_eq!(version("main", 1), "0-1+gaaaaaaaaaaaa");
        assert_eq!(version("v1.4", 3), "1.4-3");
    }

    /// The keys of `k` at `pin`, in a run with the usual roots.
    fn keys_of(k: &ResolvedKmod, pin: &PackagePin, kernel: &str) -> KmodKeys {
        let env = cross_build_env();
        keys(&rk1_build(), k, pin, &[], &kernel_sig(kernel), &env).unwrap()
    }

    /// Which of a driver's three keys two builds of it disagree on.
    fn moved(a: &KmodKeys, b: &KmodKeys) -> [bool; 3] {
        let firmware = |k: &KmodKeys| k.firmware.as_ref().unwrap().signature();
        [
            a.tree.signature() != b.tree.signature(),
            a.modules.signature() != b.modules.signature(),
            firmware(a) != firmware(b),
        ]
    }

    #[test]
    fn the_control_file_declares_the_kernel_dep_and_updates_path() {
        let text = modules_control(
            "aic8800-modules-7.1.3-1-arm64",
            "0~main+gabc",
            "arm64",
            "linux-image-7.1.3-1-arm64, kmod",
            &kmod(),
            "7.1.3-1-arm64",
        )
        .text();
        assert!(text.contains("Package: aic8800-modules-7.1.3-1-arm64"));
        assert!(text.contains("Depends: linux-image-7.1.3-1-arm64"));
        assert!(text.contains("/lib/modules/7.1.3-1-arm64/updates/"));
    }

    /// Run a maintainer script with a `depmod` that logs its arguments and exits with
    /// `status`. Returns whether the script succeeded, and the log.
    fn run_script(script: &str, status: u8) -> (bool, String) {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("log");
        let stub = format!(
            "depmod() {{ echo \"$@\" >>'{}'; return {status}; }}\n",
            log.display()
        );
        let ok = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("{stub}{script}"))
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success();
        (ok, std::fs::read_to_string(&log).unwrap_or_default())
    }

    /// The package does not configure when its modules cannot be indexed.
    #[test]
    fn postinst_indexes_the_kernels_modules_and_fails_with_depmod() {
        let script = postinst_script("7.1.3-1-arm64");
        assert_eq!(
            run_script(&script, 0),
            (true, "-a 7.1.3-1-arm64\n".to_string())
        );
        assert!(!run_script(&script, 1).0);
    }

    /// Removal indexes again only while the kernel is there, and a failure to does not
    /// stop the removal.
    #[test]
    fn postrm_indexes_only_an_installed_kernel_and_never_blocks_a_removal() {
        let kver = "7.1.3-1-arm64";
        let tmp = tempfile::tempdir().unwrap();
        let script = postrm_script(kver).replace("/lib/modules", &tmp.path().display().to_string());
        assert_eq!(run_script(&script, 1), (true, String::new()));

        std::fs::create_dir_all(tmp.path().join(kver).join("kernel")).unwrap();
        assert_eq!(run_script(&script, 1), (true, format!("-a {kver}\n")));
    }

    /// Firmware comes from the pinned driver tree and nowhere else: a link that leads out
    /// of it would package a file of the build host.
    #[test]
    fn firmware_files_follow_links_only_within_the_driver_tree() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let tree = tmp.path().join("tree");
        let fw = tree.join("fw");
        std::fs::create_dir_all(fw.join("nested")).unwrap();
        std::fs::create_dir_all(tree.join("shared")).unwrap();
        std::fs::write(fw.join("b.bin"), b"b").unwrap();
        std::fs::write(tree.join("shared/a.bin"), b"a").unwrap();
        symlink("../shared/a.bin", fw.join("a.bin")).unwrap();
        let files = firmware_files("aic8800", &tree, &fw).unwrap();
        let names: Vec<_> = files.iter().map(|(n, _)| n.to_str().unwrap()).collect();
        assert_eq!(names, ["a.bin", "b.bin"]);
        assert_eq!(std::fs::read(&files[0].1).unwrap(), b"a");

        let refused = |src: &Path| {
            matches!(
                firmware_files("aic8800", &tree, src),
                Err(EngineError::FirmwareLinkLeavesTree { .. })
            )
        };
        let secret = tmp.path().join("host-file");
        std::fs::write(&secret, b"host").unwrap();
        for target in [
            secret.as_path(),
            Path::new("../../host-file"),
            Path::new("absent"),
        ] {
            let link = fw.join("c.bin");
            symlink(target, &link).unwrap();
            assert!(refused(&fw), "{}", target.display());
            std::fs::remove_file(&link).unwrap();
        }
        // The firmware directory itself, linked out of the tree.
        symlink(tmp.path(), tree.join("out")).unwrap();
        assert!(refused(&tree.join("out")));
    }

    #[test]
    fn firmware_control_is_arch_all_with_no_kernel_dep() {
        let text = firmware_control("aic8800-firmware", "0~main+gabc", "aic8800", 7).text();
        assert!(text.contains("Package: aic8800-firmware"));
        assert!(text.contains("Architecture: all"));
        assert!(
            !text.contains("Depends:"),
            "firmware deb must not depend on a kernel"
        );
        assert_eq!(firmware_package_name("aic8800"), "aic8800-firmware");
        assert_eq!(firmware_node_name("aic8800"), "kmod-fw:aic8800");
    }

    /// Each setting of a driver restamps what it changes and nothing before it: the tree
    /// is what the patches decide, and only the modules are linked against a kernel.
    #[test]
    fn each_input_moves_the_keys_of_what_it_reaches() {
        let k = ResolvedKmod {
            firmware: Some(KmodFirmware {
                subdir: "src/SDIO/driver_fw/fw/aic8800D80".into(),
                install: "usr/lib/firmware/aic8800_fw/SDIO/aic8800D80".into(),
            }),
            ..kmod()
        };
        let p = pin("main");
        let base = keys_of(&k, &p, "k1");
        let edited = |edit: &dyn Fn(&mut ResolvedKmod, &mut PackagePin)| {
            let (mut k, mut p) = (k.clone(), p.clone());
            edit(&mut k, &mut p);
            moved(&base, &keys_of(&k, &p, "k1"))
        };
        assert_eq!(edited(&|_, _| {}), [false; 3]);
        // The kernel is an input of the modules alone.
        assert_eq!(moved(&base, &keys_of(&k, &p, "k2")), [false, true, false]);
        // The driver's source and its patches.
        assert_eq!(edited(&|_, p| p.commit = "b".repeat(40)), [true; 3]);
        assert_eq!(
            edited(&|k, _| k.repo_patches = vec!["fix-other.patch".into()]),
            [true; 3]
        );
        // What only the build reads. Both packages have the one version, which moves with
        // any of these, so both are archived again.
        assert_eq!(edited(&|k, _| k.subdir.push('x')), [false, true, true]);
        assert_eq!(
            edited(&|k, _| k.make_args.push("X=n".into())),
            [false, true, true]
        );
        assert_eq!(
            edited(&|k, _| k.firmware.as_mut().unwrap().install.push('x')),
            [false, true, true]
        );
        assert_eq!(edited(&|_, p| p.revision = 2), [false, true, true]);

        // An edited local patch is another tree.
        let tmp = tempfile::tempdir().unwrap();
        let patch = vec![tmp.path().join("1.patch")];
        let env = cross_build_env();
        let with_patch = |text: &str| {
            std::fs::write(&patch[0], text).unwrap();
            keys(&rk1_build(), &k, &p, &patch, &kernel_sig("k1"), &env).unwrap()
        };
        let one = with_patch("one");
        assert_eq!(moved(&base, &one), [true; 3]);
        assert_eq!(moved(&one, &with_patch("two")), [true; 3]);

        // The roots that compile and archive.
        let with_env = |env: BuildEnv| {
            let keys = keys(&rk1_build(), &k, &p, &[], &kernel_sig("k1"), &env).unwrap();
            moved(&base, &keys)
        };
        assert_eq!(
            with_env(BuildEnv {
                toolchain_id: "cross-b".into(),
                ..cross_build_env()
            }),
            [false, true, false]
        );
        assert_eq!(
            with_env(BuildEnv {
                packaging_id: "packaging-b".into(),
                ..cross_build_env()
            }),
            [false, true, true]
        );
    }

    #[test]
    fn prune_keeps_named_modules_drops_extras_and_requires_each_named() {
        let step = null_step();
        let dir = tempfile::tempdir().unwrap();
        let updates = dir.path().join("updates");
        // `modules_install` preserves each module's build subdir, so lay them out that
        // way (updates/<subdir>/<name>.ko), not flat.
        for m in ["aic8800_bsp", "aic8800_fdrv", "aic8800_btlpm"] {
            let sub = updates.join(m);
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::write(sub.join(format!("{m}.ko")), b"ko").unwrap();
        }
        // Ship only bsp+fdrv: the unlisted btlpm is dropped (and its emptied subdir), both
        // named survive in their subdirs.
        prune_and_verify_modules(&updates, &kmod(), &step).unwrap();
        assert!(updates.join("aic8800_bsp/aic8800_bsp.ko").exists());
        assert!(updates.join("aic8800_fdrv/aic8800_fdrv.ko").exists());
        assert!(
            !updates.join("aic8800_btlpm").exists(),
            "unlisted module + its dir dropped"
        );

        // A named module that was never built is a hard error, not a silent empty deb.
        std::fs::remove_dir_all(updates.join("aic8800_fdrv")).unwrap();
        assert!(prune_and_verify_modules(&updates, &kmod(), &step).is_err());
    }

    /// A link out of the staged tree is not followed: the pass removes files, and those
    /// belong to whoever the link points to.
    #[test]
    fn prune_never_leaves_the_staged_tree() {
        let sink = |_e: crate::event::Event| {};
        let step = Step::start(&sink, "kmod");
        let dir = tempfile::tempdir().unwrap();
        let updates = dir.path().join("updates");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&updates).unwrap();
        std::fs::create_dir_all(outside.join("empty")).unwrap();
        std::fs::write(outside.join("host.ko"), b"ko").unwrap();
        for m in ["aic8800_bsp", "aic8800_fdrv"] {
            std::fs::write(updates.join(format!("{m}.ko")), b"ko").unwrap();
        }
        std::os::unix::fs::symlink(&outside, updates.join("linked")).unwrap();
        prune_and_verify_modules(&updates, &kmod(), &step).unwrap();
        assert!(outside.join("host.ko").exists());
        assert!(outside.join("empty").exists());
    }

    #[test]
    fn prune_ships_everything_when_no_modules_named() {
        let step = null_step();
        let dir = tempfile::tempdir().unwrap();
        let updates = dir.path().join("updates");
        std::fs::create_dir_all(&updates).unwrap();
        std::fs::write(updates.join("whatever.ko"), b"ko").unwrap();
        let all = ResolvedKmod {
            modules: vec![],
            ..kmod()
        };
        prune_and_verify_modules(&updates, &all, &step).unwrap();
        assert!(
            updates.join("whatever.ko").exists(),
            "empty module set ships all"
        );
    }
}
