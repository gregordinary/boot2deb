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

use crate::build::{self, BuildEnv};
use crate::error::EngineError;
use crate::event::{EventSink, Step};
use crate::git;
use crate::sandbox::{BuildRoot, BuildRootSpec, CompileRoot, PackagingSandbox};
use crate::signature::{Signature, SignatureBuilder, SignatureManifest};
use boot2deb_core::lock::{KmodPin, Lock};
use boot2deb_core::model::{KmodFirmware, ResolvedKmod};
use boot2deb_core::{ImageBuild, ResolvedBuild};
use std::path::{Path, PathBuf};

/// Stage-recipe version for a kmod **tree** signature (Tier-1 fetched+patched tree):
/// bump when the fetch/patch logic that shapes a reused driver tree changes.
const TREE_STAGE_VERSION: u32 = 1;

/// Where this stage's driver trees and packaging scratch live under `work_dir`
/// (`<work_dir>/kmod`) — one directory per declared module inside it. Exposed for the
/// same reason [`kernel::tree_dir`](crate::build::kernel::tree_dir) is. A reader of
/// the tree, such as [`crate::shell`], which starts an interactive session in it, does
/// not restate the layout literal.
pub fn stage_dir(work_dir: &Path) -> PathBuf {
    work_dir.join("kmod")
}

/// Stage-recipe version for a kmod **output** signature (Tier-2 `.deb`): this stage's
/// own logic, folded in as an input. An entry stored under a different version is
/// never restored. Bump it when the build or package logic changes the produced `.deb`
/// in a way the folded inputs do not already capture.
const OUTPUT_STAGE_VERSION: u32 = 5;

/// Stage-recipe version for a kmod **firmware** signature (Tier-2
/// `<name>-firmware.deb`), tracked apart from [`OUTPUT_STAGE_VERSION`] so a change to
/// one archive does not invalidate the other's cached entries. Bump it when the
/// firmware collect or package logic changes the produced `.deb`.
const FIRMWARE_STAGE_VERSION: u32 = 4;

/// Filesystem inputs for the kmod stage. The resolved build contains the descriptors
/// (`subdir`/patches/`make_args`/modules), and the lock the git pins. These are the
/// on-disk locations plus the resolved local-patch paths the CLI expanded.
pub struct KmodOptions<'a> {
    /// The kernel stage's options — reused to reach (and, if a `--stage kmod` run or a
    /// kernel cache hit left no tree, rebuild) the built kernel tree via
    /// [`kernel::ensure_module_tree`](crate::build::kernel::ensure_module_tree).
    pub kernel: &'a crate::build::kernel::KernelOptions<'a>,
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
/// descriptors. Each kmod is Tier-2-cached on [`output_manifest`], so a no-change
/// rebuild restores the `.deb` without rebuilding either tree.
pub fn build_kmods(
    ib: ImageBuild,
    lock: &Lock,
    opts: &KmodOptions,
    env: &BuildEnv,
    sink: &dyn EventSink,
) -> Result<KmodArtifacts, EngineError> {
    let ImageBuild { build, image } = ib;
    let step = Step::start(sink, "kmod");

    // A cached modules `.deb` must not survive any change to the kernel it links into,
    // so every kmod's key folds the kernel's own.
    let kernel_sig = kernel_output_signature(ib, lock, opts.kernel, env)?;

    let mut debs = Vec::new();
    for (idx, k) in image.device_kmods.iter().enumerate() {
        let pin = lock
            .kmods
            .iter()
            .find(|p| p.name == k.name)
            .ok_or_else(|| EngineError::ArtifactMissing {
                what: format!("lock pin for kmod '{}' (run `boot2deb update`)", k.name),
                location: "[[kmods]]".into(),
            })?;
        let locals = local_patches_for(opts, &k.name);
        // One kmod yields the per-kernel modules deb and, when it ships firmware, a
        // companion `<name>-firmware` deb.
        let produced = build_one(
            build,
            lock,
            opts,
            env,
            KmodTarget {
                k,
                pin,
                local_patches: locals,
            },
            &kernel_sig,
            &step,
        )?;
        debs.extend(produced);
        step.progress((100 * (idx + 1) / image.device_kmods.len().max(1)) as u8);
    }
    step.finish();
    Ok(KmodArtifacts { debs })
}

/// One out-of-tree module as this build resolves it: its declaration, the commit the
/// lock pins it at, and the boot2deb-side compat patches applied on top.
///
/// A struct because the three are one thing — "the driver this iteration builds" — and
/// every signature in the stage folds all three. Splitting them across positional
/// arguments would let a call site pass one kmod's patches with another's pin, which is
/// a cache key for a tree nobody built.
#[derive(Clone, Copy)]
struct KmodTarget<'a> {
    /// The resolved `kmods/<name>.toml`: repo, subdir, modules, make args, firmware.
    k: &'a ResolvedKmod,
    /// The lock's `[[kmods]]` entry for it — the exact commit to fetch.
    pin: &'a KmodPin,
    /// The device's own compat patches for this driver, in apply order. Their *content*
    /// folds into every signature, so an edited shim restamps rather than restores.
    local_patches: &'a [PathBuf],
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
    target: KmodTarget,
    kernel_sig: &Signature,
    step: &Step,
) -> Result<Vec<PathBuf>, EngineError> {
    let KmodTarget {
        k,
        pin,
        local_patches,
    } = target;
    // Derived rather than taken: it is a function of `opts.work_dir`, and a second
    // parameter for it would let a caller hand over a root the stage does not own.
    let stage_root = &stage_dir(opts.work_dir);
    // A local patch's *content* shapes both the module and the firmware bytes copied
    // from the patched tree, so fold each file's fingerprint into every signature — an
    // edited shim must restamp rather than reuse a stale build.
    let local_fps = local_patch_fingerprints(local_patches)?;

    // Tier-2 probes first, each keyed without a tree: the modules deb via the kernel's
    // output signature (which embeds the kver), the firmware deb via the driver commit.
    // Restoring is the whole point of not materializing a tree, so probe both up front.
    let mod_node = node_name(&k.name);
    let mod_man = output_manifest(
        k,
        pin,
        &local_fps,
        kernel_sig,
        build.arch.debian_arch(),
        &env.toolchain_id,
        &env.packaging_id,
    );
    let mod_cached = build::restore_stage_outputs(
        opts.store,
        &mod_node,
        &mod_man.signature(),
        opts.out_dir,
        &["deb"],
        step,
    )?;

    let fw_node = firmware_node_name(&k.name);
    let fw_man = k
        .firmware
        .as_ref()
        .map(|f| firmware_output_manifest(k, f, pin, &local_fps, &env.packaging_id));
    let fw_cached = match &fw_man {
        Some(m) => build::restore_stage_outputs(
            opts.store,
            &fw_node,
            &m.signature(),
            opts.out_dir,
            &["deb"],
            step,
        )?,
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
    let tree_man = tree_signature_manifest(k, pin, &local_fps);
    build::reuse_or_refresh_tree(
        &driver_tree,
        &tree_man,
        &format!("kmod {}", k.name),
        step,
        || fetch_and_patch(source, pin, k, local_patches, &driver_tree, step),
    )?;
    let epoch = crate::git::commit_epoch(&driver_tree, &pin.commit)?;

    let mut debs = Vec::new();

    // The modules deb: build against the kernel tree, or restore the cache hit.
    if need_modules {
        let ktree = crate::build::kernel::ensure_module_tree(build, lock, opts.kernel, env, step)?;
        let kver = kernel_release(&ktree)?;
        let subdir = driver_tree.join(&k.subdir);
        // The *kernel's* cross root, not a root of this stage's own: an out-of-tree
        // module links against the kernel tree's `Module.symvers`, so it has to be built
        // by the compiler that produced them. A second root at the same suite would
        // usually agree and would silently not, which `insmod` reports as a vermagic
        // mismatch on the board rather than as a build failure here.
        let root = module_root(opts, step)?;
        let binds = [opts.kernel.work_dir.to_path_buf(), stage_root.to_path_buf()];
        let cr = CompileRoot {
            root: &root,
            binds: &binds,
        };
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
        let _ = std::fs::remove_dir_all(&pkg_stage);
        install_modules(&mk, &kver, &pkg_stage, epoch)?;
        let recipe = module_recipe(k, pin, &local_fps).signature();
        let deb = package_deb(
            k,
            &deb_version(pin, epoch, &recipe),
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
            &mod_man.signature(),
            &[("deb", staged.as_path())],
            step,
        )?;
        step.log(format!(
            "staged {}",
            staged
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("kmod deb")
        ));
        debs.push(staged);
    } else {
        debs.push(mod_cached.expect("modules cache hit")[0].clone());
    }

    // The firmware deb: package from the driver tree, or restore the cache hit.
    if let (Some(fw), Some(man)) = (k.firmware.as_ref(), &fw_man) {
        if need_firmware {
            let recipe = firmware_recipe(k, fw, pin, &local_fps).signature();
            let deb = package_firmware_deb(
                k,
                fw,
                &deb_version(pin, epoch, &recipe),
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
            step.log(format!(
                "staged {}",
                staged
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("firmware deb")
            ));
            debs.push(staged);
        } else {
            debs.push(fw_cached.expect("firmware cache hit")[0].clone());
        }
    }

    Ok(debs)
}

/// Fetch the driver at its pinned commit and apply the in-repo quilt then the local
/// compat patches, all with `git apply -p1` (the patches are unified diffs, not `git am`
/// mbox). A patch that will not apply is a hard error naming it — never a silent skip,
/// which would ship an unpatched driver.
fn fetch_and_patch(
    source: &str,
    pin: &KmodPin,
    k: &ResolvedKmod,
    local_patches: &[PathBuf],
    tree: &Path,
    step: &Step,
) -> Result<(), EngineError> {
    build::fetch_commit(
        source,
        &pin.reference,
        &pin.commit,
        &format!("kmod {}", k.name),
        tree,
        step,
    )?;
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
    /// kernel tree ([`kernel::kbuild_env`](crate::build::kernel::kbuild_env)).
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
    cr: &'a CompileRoot<'a>,
    /// Sink for the two `make` runs' output.
    step: &'a Step<'a>,
}

/// Stand up the build root a module compiles in: the kernel stage's cross root, layered
/// with nothing of its own.
///
/// An out-of-tree module build needs exactly what the kernel build needed — it *is* a
/// kbuild invocation over the kernel's own tree — so it declares the kernel's
/// build-dependencies rather than a set of its own. Sharing the stage name would share
/// the overlay upper with a kernel build in the same run, so it takes its own.
fn module_root(opts: &KmodOptions, step: &Step) -> Result<BuildRoot, EngineError> {
    opts.kernel.cross.ensure_ready(step)?;
    opts.kernel.cross.build_root(
        &BuildRootSpec {
            packages: crate::build::kernel::BUILD_DEPS,
            pool: None,
            stage: "kmod",
        },
        step,
    )
}

/// `make -C <ktree> M=<subdir> [make_args] modules` (after a `clean`), with the kernel's
/// `ARCH`/`SOURCE_DATE_EPOCH` and cross toolchain. The `make_args` (bare `KEY=VALUE`,
/// validated at resolve) are command-line overrides — how a board selects a build option
/// like the direct-probe SDIO path or drops a module that will not build.
fn compile_module(mk: &ModuleMake, epoch: u64) -> Result<(), EngineError> {
    // A clean first, so a make_args change (which kbuild does not track per-object) never
    // links stale objects into the module.
    let vars = kbuild_env(mk, epoch);
    let clean = vec![
        "make".to_string(),
        "-C".to_string(),
        mk.ktree.display().to_string(),
        format!("M={}", mk.subdir.display()),
        "clean".to_string(),
    ];
    build::run_in_root(
        mk.cr,
        mk.ktree,
        &clean,
        &vars,
        &format!("make M= clean ({})", mk.k.name),
        mk.step,
    )?;

    let mut argv = vec![
        "make".to_string(),
        "-C".to_string(),
        mk.ktree.display().to_string(),
        format!("-j{}", mk.env.jobs()),
        format!("M={}", mk.subdir.display()),
    ];
    argv.extend(mk.k.make_args.iter().cloned());
    argv.push("modules".to_string());
    build::run_in_root(
        mk.cr,
        mk.ktree,
        &argv,
        &vars,
        &format!("make M= modules ({})", mk.k.name),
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
    let mut argv = vec![
        "make".to_string(),
        "-C".to_string(),
        mk.ktree.display().to_string(),
        format!("M={}", mk.subdir.display()),
        format!("INSTALL_MOD_PATH={}", pkg_stage.display()),
        "INSTALL_MOD_DIR=updates".to_string(),
        "INSTALL_MOD_STRIP=1".to_string(),
        "DEPMOD=/bin/true".to_string(),
    ];
    argv.extend(mk.k.make_args.iter().cloned());
    argv.push("modules_install".to_string());
    build::run_in_root(
        mk.cr,
        mk.ktree,
        &argv,
        &kbuild_env(mk, epoch),
        &format!("make M= modules_install ({})", mk.k.name),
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
            if p.is_dir() {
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

/// Collect every `.ko` under `dir`, recursing into subdirectories (modules install into
/// their build-relative subdir, not flat).
fn collect_ko(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), EngineError> {
    for entry in std::fs::read_dir(dir).map_err(|s| EngineError::io(dir, s))? {
        let path = entry.map_err(|s| EngineError::io(dir, s))?.path();
        if path.is_dir() {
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
        let path = entry.map_err(|s| EngineError::io(root, s))?.path();
        if path.is_dir() {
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
/// resolve the `updates/` module. Archived by [`build::archive_deb`] in the build's packaging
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
    let debian = pkg_stage.join("DEBIAN");
    std::fs::create_dir_all(&debian).map_err(|s| EngineError::io(&debian, s))?;
    std::fs::write(
        debian.join("control"),
        control_text(&pkg, version, arch, kver, &k.name),
    )
    .map_err(|s| EngineError::io(&debian.join("control"), s))?;
    let postinst = debian.join("postinst");
    std::fs::write(&postinst, postinst_script(kver)).map_err(|s| EngineError::io(&postinst, s))?;
    let postrm = debian.join("postrm");
    std::fs::write(&postrm, postrm_script(kver)).map_err(|s| EngineError::io(&postrm, s))?;
    // `normalize_data_tree` refuses trees with maintainer scripts, so the DEBIAN dir is
    // moded explicitly here after it has run on the data tree.
    build::set_mode(&debian, 0o755)?;
    build::set_mode(&debian.join("control"), 0o644)?;
    build::set_mode(&postinst, 0o755)?;
    build::set_mode(&postrm, 0o755)?;

    let deb_name = format!("{pkg}_{version}_{arch}.deb");
    let deb_out = stage_root.join(&deb_name);
    packaging.ensure_ready(step)?;
    // One bind: the staged tree and the archive both sit under this kmod's stage root.
    build::archive_deb(
        packaging,
        pkg_stage,
        &deb_out,
        &[stage_root.to_path_buf()],
        epoch,
        &format!("dpkg-deb --build {pkg}"),
        step,
    )?;
    Ok(deb_out)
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
    let _ = std::fs::remove_dir_all(&pkg_stage);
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
    let debian = pkg_stage.join("DEBIAN");
    std::fs::create_dir_all(&debian).map_err(|s| EngineError::io(&debian, s))?;
    std::fs::write(
        debian.join("control"),
        firmware_control_text(&pkg, version, &k.name, count),
    )
    .map_err(|s| EngineError::io(&debian.join("control"), s))?;
    build::set_mode(&debian, 0o755)?;
    build::set_mode(&debian.join("control"), 0o644)?;

    let deb_name = format!("{pkg}_{version}_all.deb");
    let deb_out = stage_root.join(&deb_name);
    packaging.ensure_ready(step)?;
    build::archive_deb(
        packaging,
        &pkg_stage,
        &deb_out,
        &[stage_root.to_path_buf()],
        epoch,
        &format!("dpkg-deb --build {pkg}"),
        step,
    )?;
    Ok(deb_out)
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
    let mut vars =
        crate::build::kernel::kbuild_env(mk.build, Some(epoch), mk.revision, &[mk.ktree, mk.tree]);
    vars.extend(
        mk.env
            .cross_compile
            .iter()
            .map(|prefix| ("CROSS_COMPILE".to_string(), prefix.clone())),
    );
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

/// The version of a module or firmware package:
/// `<ref>+<commit date>.g<commit12>.<recipe8>`.
///
/// The date orders two commits of one ref, which their hashes cannot. The last part is
/// the start of the `recipe` signature, so a package built from the same commit with
/// other patches or make arguments has another version too. dpkg accepts only a version
/// that starts with a digit, so a branch ref such as `main` is prefixed `0~`.
fn deb_version(pin: &KmodPin, commit_epoch: u64, recipe: &Signature) -> String {
    let base = format!(
        "{}+{}.g{}.{}",
        pin.reference,
        build::version_timestamp(commit_epoch),
        &pin.commit[..pin.commit.len().min(12)],
        &recipe.as_str()[..8]
    );
    let base = if base.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        base
    } else {
        format!("0~{base}")
    };
    boot2deb_core::version::sanitize_deb_version(&base)
}

/// The `DEBIAN/control` stanza. Pure, so the metadata is testable without `dpkg-deb`.
fn control_text(pkg: &str, version: &str, arch: &str, kver: &str, driver: &str) -> String {
    let maintainer = build::DEB_MAINTAINER;
    format!(
        "Package: {pkg}\n\
         Version: {version}\n\
         Architecture: {arch}\n\
         Maintainer: {maintainer}\n\
         Section: kernel\n\
         Priority: optional\n\
         Depends: linux-image-{kver}, kmod\n\
         Description: {driver} out-of-tree kernel module for {kver}\n\
        \x20Out-of-tree driver built against the boot2deb kernel and installed under\n\
        \x20/lib/modules/{kver}/updates/. Rebuilt whenever the kernel is repinned.\n"
    )
}

/// The firmware `DEBIAN/control` stanza: `Architecture: all`, no `Depends`, so it
/// installs independently of any kernel. Pure, so the metadata is testable without
/// `dpkg-deb`.
fn firmware_control_text(pkg: &str, version: &str, driver: &str, file_count: usize) -> String {
    let maintainer = build::DEB_MAINTAINER;
    format!(
        "Package: {pkg}\n\
         Version: {version}\n\
         Architecture: all\n\
         Maintainer: {maintainer}\n\
         Section: kernel\n\
         Priority: optional\n\
         Description: {driver} device firmware ({file_count} files)\n\
        \x20Firmware blobs the {driver} out-of-tree driver loads, taken from the same\n\
        \x20pinned upstream repo as the driver so the two move together. Rebuilt whenever\n\
        \x20the driver is repinned.\n"
    )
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

/// The Tier-1 driver-tree signature: the repo commit (which content-addresses the repo
/// and its own quilt) plus the applied in-repo patch list, patch dir, and local-patch
/// fingerprints. The subdir/make_args do not shape the *tree*, only the build, so they
/// live in the output signature.
pub fn tree_signature_manifest(
    k: &ResolvedKmod,
    pin: &KmodPin,
    local_fps: &[String],
) -> SignatureManifest {
    let mut b = SignatureBuilder::new(&node_name(&k.name), TREE_STAGE_VERSION);
    b.fold_scalar("commit", &pin.commit);
    b.fold_scalar("patch_dir", &k.patch_dir);
    b.fold_ordered("patches", &k.repo_patches);
    b.fold_ordered("local_patches", local_fps);
    b.manifest()
}

/// What the lock and the config tree say about the `<name>-modules-<kver>` package,
/// whichever host builds it and whichever kernel it is for.
///
/// - The driver's ref, commit and applied patches
/// - The subdir, the make args and the module list
///
/// It is the part of [`output_manifest`] that the package's version is written from
/// ([`deb_version`]). The host's toolchain is not in it, so two hosts that build one
/// lock give the package one version.
fn module_recipe(k: &ResolvedKmod, pin: &KmodPin, local_fps: &[String]) -> SignatureManifest {
    // Destructured in full, so a field added to the kmod model is a compile error here
    // until its part in the key is decided.
    let ResolvedKmod {
        name,
        subdir,
        make_args,
        modules,
        // The tree signature, folded below.
        patch_dir: _,
        repo_patches: _,
        // Folded by content, as `local_fps`.
        local_patches: _,
        // A package of its own, with a key of its own.
        firmware: _,
        // The lock pins the source, and the pin is what gets built.
        git: _,
        git_ref: _,
        // Shown to the operator. No package contains it.
        description: _,
    } = k;
    let mut b = SignatureBuilder::new(&format!("{}:recipe", node_name(name)), OUTPUT_STAGE_VERSION);
    b.fold_dep(&tree_signature_manifest(k, pin, local_fps).signature());
    b.fold_scalar("reference", &pin.reference);
    b.fold_scalar("subdir", subdir);
    b.fold_ordered("make_args", make_args);
    b.fold_ordered("modules", modules);
    b.manifest()
}

/// The Tier-2 output signature of the `<name>-modules-<kver>.deb`.
///
/// It folds every input that changes the produced `.ko`s:
///
/// - The kernel's **output** signature
///   ([`kernel::output_manifest`](crate::build::kernel::output_manifest)). A module
///   links against the symbol versions of one built kernel. Its configuration, its
///   revision and its compiler decide those as much as its source does.
/// - The driver commit plus applied patches, the subdir, the make args, and the module
///   list (`module_recipe`).
/// - Arch and toolchain id.
///
/// It also folds the identity of the packaging root, which decides the archive those
/// `.ko`s are wrapped in.
pub fn output_manifest(
    k: &ResolvedKmod,
    pin: &KmodPin,
    local_fps: &[String],
    kernel_output: &Signature,
    arch: &str,
    toolchain_id: &str,
    packaging_id: &str,
) -> SignatureManifest {
    let mut b = SignatureBuilder::new(&node_name(&k.name), OUTPUT_STAGE_VERSION);
    b.fold_dep(kernel_output);
    b.fold_dep(&module_recipe(k, pin, local_fps).signature());
    b.fold_scalar("arch", arch);
    b.fold_scalar("toolchain", toolchain_id);
    // The kernel's own layer, because that is what this root is: a module is built by
    // the compiler that produced the `Module.symvers` it links against, so this stage
    // layers the *kernel's* build-dependencies over the *kernel's* base. Folding the
    // same list keeps the module keyed on the environment it was actually built in.
    b.fold_set("build_deps", crate::build::kernel::BUILD_DEPS);
    b.fold_scalar("packaging", packaging_id);
    b.manifest()
}

/// The `kmod:<name>` build/cache node label.
pub fn node_name(name: &str) -> String {
    format!("kmod:{name}")
}

/// The `kmod-fw:<name>` build/cache node label for the companion firmware deb.
pub fn firmware_node_name(name: &str) -> String {
    format!("kmod-fw:{name}")
}

/// What the lock and the config tree say about the `<name>-firmware` package: the
/// driver's ref and commit, which content-addresses the repo and hence the firmware
/// bytes, the applied patches, since one could touch the firmware dir, and the firmware
/// source and install paths. [`module_recipe`]'s counterpart.
fn firmware_recipe(
    k: &ResolvedKmod,
    fw: &KmodFirmware,
    pin: &KmodPin,
    local_fps: &[String],
) -> SignatureManifest {
    let KmodFirmware { subdir, install } = fw;
    let node = firmware_node_name(&k.name);
    let mut b = SignatureBuilder::new(&format!("{node}:recipe"), FIRMWARE_STAGE_VERSION);
    b.fold_dep(&tree_signature_manifest(k, pin, local_fps).signature());
    b.fold_scalar("reference", &pin.reference);
    b.fold_scalar("fw_subdir", subdir);
    b.fold_scalar("fw_install", install);
    b.manifest()
}

/// The Tier-2 output signature of the `<name>-firmware.deb`: what the package is built
/// from (`firmware_recipe`), and the identity of the packaging root.
///
/// No arch and no toolchain: the package is `Architecture: all` and nothing is
/// compiled. Something still *archives* it, and that is not arch-dependent either, so
/// the packaging root is folded where the compiler is not.
pub fn firmware_output_manifest(
    k: &ResolvedKmod,
    fw: &KmodFirmware,
    pin: &KmodPin,
    local_fps: &[String],
    packaging_id: &str,
) -> SignatureManifest {
    let mut b = SignatureBuilder::new(&firmware_node_name(&k.name), FIRMWARE_STAGE_VERSION);
    b.fold_dep(&firmware_recipe(k, fw, pin, local_fps).signature());
    b.fold_scalar("packaging", packaging_id);
    b.manifest()
}

/// The kernel release the built tree states (`7.1.3-1-arm64`) — the module's vermagic and
/// the deb's package name and `Depends:` all key on it, read from the one tree the module
/// is built against so they cannot drift.
fn kernel_release(ktree: &Path) -> Result<String, EngineError> {
    let path = ktree.join("include/config/kernel.release");
    let text = std::fs::read_to_string(&path).map_err(|s| EngineError::io(&path, s))?;
    Ok(text.trim().to_string())
}

/// The kernel's output signature, folded into every modules key. It is the one the
/// kernel stage stores its packages under and records in the tree it built, so a module
/// restored from the store was linked against this build's kernel.
///
/// Computed from the lock and the config tree, so it needs no kernel tree.
pub(crate) fn kernel_output_signature(
    ib: ImageBuild,
    lock: &Lock,
    opts: &crate::build::kernel::KernelOptions,
    env: &BuildEnv,
) -> Result<Signature, EngineError> {
    let ImageBuild { build, image } = ib;
    let kernel = image
        .kernel
        .compiled()
        .ok_or(EngineError::StageNotApplicable {
            stage: "kmod",
            why: "the resolved kernel is a distro package installed from the Debian mirror, \
              so there is no kernel tree to build an external module against",
        })?;
    Ok(crate::build::kernel::keys(build, kernel, lock, opts, env)?
        .output
        .signature())
}

/// Fingerprint each local patch file's content, so an edited compat shim restamps.
fn local_patch_fingerprints(patches: &[PathBuf]) -> Result<Vec<String>, EngineError> {
    patches.iter().map(|p| build::file_fingerprint(p)).collect()
}

/// The resolved local-patch paths for a named kmod (empty when it declares none).
fn local_patches_for<'a>(opts: &'a KmodOptions, name: &str) -> &'a [PathBuf] {
    opts.local_patches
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
    use crate::signature::SignatureBuilder;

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

    fn pin(reference: &str) -> KmodPin {
        KmodPin {
            name: "aic8800".into(),
            source: "https://github.com/radxa-pkg/aic8800.git".into(),
            reference: reference.into(),
            commit: "a".repeat(40),
        }
    }

    fn kernel_sig(commit: &str) -> Signature {
        let mut b = SignatureBuilder::new("kernel", 1);
        b.fold_scalar("commit", commit);
        b.manifest().signature()
    }

    #[test]
    fn deb_version_always_starts_with_a_digit() {
        let sig = kernel_sig("any");
        let version = |reference: &str| deb_version(&pin(reference), 1_700_000_000, &sig);
        // A branch ref is prefixed `0~`; a numeric tag keeps its digit. Either way dpkg
        // gets a version starting with a digit.
        for reference in ["main", "8.1", "v7.1"] {
            let v = version(reference);
            assert!(
                v.chars().next().is_some_and(|c| c.is_ascii_digit()),
                "deb version {v} for ref {reference} must start with a digit"
            );
        }
        assert_eq!(
            version("main"),
            format!("0~main+20231114221320.gaaaaaaaaaaaa.{}", &sig.as_str()[..8])
        );
        assert!(version("8.1").starts_with("8.1+20231114221320.g"));
    }

    /// `apt` upgrades to a package built from a newer commit of one ref, whatever the two
    /// hashes are. Another patch or make argument at one commit is another version.
    #[test]
    fn a_newer_commit_is_an_upgrade_and_another_recipe_is_another_version() {
        use boot2deb_core::debdep::compare_versions;
        let at = |digit: &str, epoch: u64| {
            let mut p = pin("main");
            p.commit = digit.repeat(40);
            let recipe = module_recipe(&kmod(), &p, &[]).signature();
            deb_version(&p, epoch, &recipe)
        };
        for (old, new) in [("f", "0"), ("0", "f")] {
            assert_eq!(
                compare_versions(&at(old, 1_700_000_000), &at(new, 1_700_000_001)),
                std::cmp::Ordering::Less
            );
        }

        let version = |k: &ResolvedKmod, local: &[String]| {
            deb_version(
                &pin("main"),
                1,
                &module_recipe(k, &pin("main"), local).signature(),
            )
        };
        let base = version(&kmod(), &[]);
        let mut args = kmod();
        args.make_args.push("CONFIG_X=n".into());
        assert_ne!(base, version(&args, &[]));
        assert_ne!(base, version(&kmod(), &["fix.patch=aa".to_string()]));
    }

    #[test]
    fn control_text_declares_the_kernel_dep_and_updates_path() {
        let text = control_text(
            "aic8800-modules-7.1.3-1-arm64",
            "0~main+gabc",
            "arm64",
            "7.1.3-1-arm64",
            "aic8800",
        );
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
        let text = firmware_control_text("aic8800-firmware", "0~main+gabc", "aic8800", 7);
        assert!(text.contains("Package: aic8800-firmware"));
        assert!(text.contains("Architecture: all"));
        assert!(
            !text.contains("Depends:"),
            "firmware deb must not depend on a kernel"
        );
        assert_eq!(firmware_package_name("aic8800"), "aic8800-firmware");
        assert_eq!(firmware_node_name("aic8800"), "kmod-fw:aic8800");
    }

    /// A stand-in for [`BuildEnv::packaging_id`](crate::build::BuildEnv::packaging_id)
    /// in the signature tests: whatever it is, it must reach the key — the root that
    /// archives a `.deb` decides its bytes.
    const PKG: &str = "package-amd64-forky-000000000000";

    #[test]
    fn firmware_signature_folds_the_fw_paths_and_driver_commit() {
        let k = ResolvedKmod {
            firmware: Some(KmodFirmware {
                subdir: "src/SDIO/driver_fw/fw/aic8800D80".into(),
                install: "usr/lib/firmware/aic8800_fw/SDIO/aic8800D80".into(),
            }),
            ..kmod()
        };
        let fw = k.firmware.clone().unwrap();
        let p = pin("main");
        let base = firmware_output_manifest(&k, &fw, &p, &[], PKG).signature();

        // A different source dir or install path restamps the firmware deb.
        let other_subdir = KmodFirmware {
            subdir: "src/USB/driver_fw/fw".into(),
            ..fw.clone()
        };
        assert_ne!(
            base,
            firmware_output_manifest(&k, &other_subdir, &p, &[], PKG).signature()
        );
        let other_install = KmodFirmware {
            install: "usr/lib/firmware/aic8800".into(),
            ..fw.clone()
        };
        assert_ne!(
            base,
            firmware_output_manifest(&k, &other_install, &p, &[], PKG).signature()
        );
        // A driver commit bump restamps it (the firmware bytes at that commit changed).
        let bumped = KmodPin {
            commit: "b".repeat(40),
            ..pin("main")
        };
        assert_ne!(
            base,
            firmware_output_manifest(&k, &fw, &bumped, &[], PKG).signature()
        );
        // An edited local shim restamps it too (a patch could touch the firmware dir).
        assert_ne!(
            base,
            firmware_output_manifest(&k, &fw, &p, &["deadbeef".into()], PKG).signature()
        );
    }

    #[test]
    fn output_signature_folds_the_kernel_and_build_inputs_that_the_tree_does_not() {
        let k = kmod();
        let p = pin("main");
        let base_tree = tree_signature_manifest(&k, &p, &[]).signature();
        let base_out =
            output_manifest(&k, &p, &[], &kernel_sig("k1"), "arm64", "gcc-13", PKG).signature();

        // The kernel signature is an output-only input (module vermagic): a kernel bump
        // must restamp the deb but leaves the fetched+patched *tree* untouched.
        assert_ne!(
            base_out,
            output_manifest(&k, &p, &[], &kernel_sig("k2"), "arm64", "gcc-13", PKG).signature(),
            "kernel sig must move the output signature"
        );

        // The subdir/make_args shape the build, not the tree, so they live in the output
        // signature only.
        let other_subdir = ResolvedKmod {
            subdir: "src/USB/driver".into(),
            ..kmod()
        };
        assert_eq!(
            base_tree,
            tree_signature_manifest(&other_subdir, &p, &[]).signature(),
            "subdir must not move the tree signature"
        );
        assert_ne!(
            base_out,
            output_manifest(
                &other_subdir,
                &p,
                &[],
                &kernel_sig("k1"),
                "arm64",
                "gcc-13",
                PKG
            )
            .signature(),
            "subdir must move the output signature"
        );

        // The applied in-repo patch list shapes the tree, so it moves both signatures.
        let other_patches = ResolvedKmod {
            repo_patches: vec!["fix-other.patch".into()],
            ..kmod()
        };
        assert_ne!(
            base_tree,
            tree_signature_manifest(&other_patches, &p, &[]).signature()
        );
        assert_ne!(
            base_out,
            output_manifest(
                &other_patches,
                &p,
                &[],
                &kernel_sig("k1"),
                "arm64",
                "gcc-13",
                PKG
            )
            .signature(),
        );

        // A local-patch content fingerprint change (an edited compat shim) restamps both.
        let fps = vec!["deadbeef".to_string()];
        assert_ne!(base_tree, tree_signature_manifest(&k, &p, &fps).signature());
        assert_ne!(
            base_out,
            output_manifest(&k, &p, &fps, &kernel_sig("k1"), "arm64", "gcc-13", PKG).signature(),
        );
    }

    #[test]
    fn prune_keeps_named_modules_drops_extras_and_requires_each_named() {
        let sink = |_e: crate::event::Event| {};
        let step = Step::start(&sink, "kmod");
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

    #[test]
    fn prune_ships_everything_when_no_modules_named() {
        let sink = |_e: crate::event::Event| {};
        let step = Step::start(&sink, "kmod");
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
