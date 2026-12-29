//! Lock resolution: turn a [`ResolvedBuild`] plus the recipe's ref
//! constraints into an exact [`Lock`] — the sole path that consults upstream.
//!
//! The assembly (`assemble_lock`) is pure and unit-tested. The resolution
//! ([`resolve_lock`]) is the side-effecting shell. It peels refs to commits with
//! `git ls-remote`, pins and hashes the firmware blobs at a commit of their upstream
//! ([`blobrepo::resolve`]), and reads the patches-repo HEAD. `boot2deb build` never runs
//! this — it reads the committed lock.

use crate::blobrepo;
use crate::blobs;
use crate::build::{PatchCheckout, PatchSource};
use crate::error::EngineError;
use crate::git;
use crate::package_inputs;
use crate::patches::series_digest;
use crate::sources::RemoteRefs;
use boot2deb_core::hex::short;
use boot2deb_core::lock::{
    AppPin, AppliedSeries, BlobsPin, DotnetPins, FfmpegPins, GitPin, GpuFirmwarePin, KernelPin,
    Lock, NugetPin, PackagePin, RootfsPin, UbootPin,
};
use boot2deb_core::model::{
    App, AppBuild, DotnetSdk, FfmpegSources, KernelSource, ResolvedCompiledKernel,
    ResolvedRkbinBoot,
};
use boot2deb_core::pins::{sdk_digest, BlobPin, BlobRole, PinKind, SourcePin};
use boot2deb_core::repin::Refs;
use boot2deb_core::ResolvedBuild;
use std::path::{Path, PathBuf};

/// Inputs for `boot2deb update` beyond the resolved build itself.
pub struct UpdateOptions<'a> {
    /// The ref to pin for each source of the build, chosen from the caller's flags, the
    /// previous lock and the config ([`boot2deb_core::repin`]).
    pub refs: &'a Refs,
    /// The lock this one replaces, when there is one. The new lock
    /// [follows](Lock::follow) its revisions and its epoch. Its firmware commits are kept
    /// while they are from the same repository and ref and contain every file the build
    /// needs ([`blobrepo::resolve`]). An update that moves another axis then leaves them
    /// where they were.
    pub previous: Option<&'a Lock>,
    /// The refs of the upstreams the build is pinned from. The caller makes it, so that
    /// what it reports about the new pins comes from the listings that resolved them.
    pub remotes: &'a RemoteRefs,
    /// Checkout of the `patches` repo whose HEAD is pinned, and whose series are digested.
    /// A build that applies no patches leaves this unread and locks no `[patches]` table,
    /// so it needs no checkout.
    pub patches_path: &'a Path,
    /// The digest of the compiled kernel's configuration inputs
    /// ([`kernel::config_digest`](crate::build::kernel::config_digest)), which the lock records as
    /// [`KernelPin::config_sha256`]. The caller computes it, because the inputs are
    /// files found along the config search path. `None` for a build that compiles no
    /// kernel, and required for one that does.
    pub kernel_config_sha256: Option<&'a str>,
    /// Each out-of-tree module's local patch files, in apply order, keyed by its name.
    /// Their contents are inputs of its packages ([`crate::package_inputs`]). The caller
    /// finds them, because they are files along the config search path.
    pub kmod_local_patches: &'a [(String, Vec<PathBuf>)],
    /// The rootfs `SOURCE_DATE_EPOCH` this lock records, in Unix seconds: the time of
    /// this update. The previous lock's value is kept instead when no pin moved.
    pub source_date_epoch: u64,
    /// Produces each `dotnet-deb` app's NuGet pin from its pinned trees. Consulted once
    /// per such app, after its trees are pinned.
    pub nuget: &'a dyn NugetResolver,
}

/// The pinned trees and toolchain of one `dotnet-deb` app, as `update` has just
/// resolved them: everything a restore needs to reproduce the build's package set.
pub struct AppTreePins<'a> {
    /// The app's own tree.
    pub app: &'a GitPin,
    /// The tree whose `debian/` builds the deb.
    pub packaging: &'a GitPin,
    /// The patches of both trees, or `None` for an app that applies none.
    pub patches: Option<PatchSource<'a>>,
    /// The SDK the restore runs.
    pub sdk: &'a DotnetSdk,
}

/// Produces a `dotnet-deb` app's [`NugetPin`] — the one step of `update` that runs a
/// restore with the network.
///
/// A trait because the step needs what only the caller has. That is the sandbox roots
/// to run the restore in, and the directory beside the lock to write the sidecar into.
/// [`resolve_lock`] stays the one place that decides *which* pins exist, and asks this
/// for the one it cannot compute itself.
pub trait NugetResolver {
    /// Restore `app`'s package set from `pins`, make the sidecar the returned pin refers
    /// to, and return that pin. The sidecar replaces the committed one only when the lock
    /// is written.
    fn resolve(&self, app: &App, pins: &AppTreePins) -> Result<NugetPin, EngineError>;
}

/// The repository and the ref `build`'s series come from, or `None` for a build that
/// applies none.
///
/// A kernel definition, a boot method and a feature each state them. A lock pins one
/// commit for all of a build's series, so one that states another repository or ref is
/// refused.
fn patches_repository(build: &ResolvedBuild) -> Result<Option<(String, String)>, EngineError> {
    let image = build.image.as_ref();
    let kernel = image
        .and_then(|i| i.kernel.compiled())
        .filter(|k| !k.patch_series.is_empty())
        .map(|k| (PinKind::Kernel, &k.patches_url, &k.patches_ref));
    let uboot = build
        .rkbin_boot()
        .filter(|b| b.uboot_series.is_some())
        .map(|b| (PinKind::Uboot, &b.uboot_patches_url, &b.uboot_patches_ref));
    let apps = image
        .into_iter()
        .flat_map(|i| &i.apps)
        .filter(|a| !a.patch_series.is_empty())
        .map(|a| (PinKind::App(a.name.clone()), &a.patches_url, &a.patches_ref));
    let mut stated = kernel
        .into_iter()
        .chain(uboot)
        .chain(apps)
        .map(|(kind, url, reference)| {
            let url = url
                .clone()
                .expect("resolution rejects a series without a patches_url");
            let reference = reference
                .clone()
                .expect("resolution pairs patches_ref with the series");
            (kind, (url, reference))
        });
    let Some((first, repository)) = stated.next() else {
        return Ok(None);
    };
    match stated.find(|(_, other)| *other != repository) {
        Some((other, (url, reference))) => Err(EngineError::PatchesRepositoryConflict {
            first,
            repository: format!("{} at {}", repository.0, repository.1),
            other,
            other_repository: format!("{url} at {reference}"),
        }),
        None => Ok(Some(repository)),
    }
}

/// The series `build` applies to the source `kind`, in order. Empty for one that applies
/// none.
///
/// FFmpeg and the userspace trees that take patches take the kernel's series. The patches
/// of all three are written against one kernel's drivers.
fn series_of<'a>(build: &'a ResolvedBuild, kind: &PinKind) -> &'a [String] {
    let image = build.image.as_ref();
    let kernel = || image.map_or(&[][..], |i| i.kernel.patch_series());
    match kind {
        PinKind::Kernel | PinKind::FfmpegBase => kernel(),
        PinKind::Userspace(name) => {
            let mut trees = image.into_iter().flat_map(|i| &i.userspace);
            match trees.find(|t| t.name == *name) {
                Some(tree) if tree.patched => kernel(),
                _ => &[],
            }
        }
        PinKind::Uboot => build
            .rkbin_boot()
            .map_or(&[], |b| b.uboot_series.as_slice()),
        PinKind::App(name) => {
            let mut apps = image.into_iter().flat_map(|i| &i.apps);
            apps.find(|a| a.name == *name)
                .map_or(&[], |a| a.patch_series.as_slice())
        }
        _ => &[],
    }
}

/// What a lock records of the patches `build` applies to the source `kind` at `version`,
/// read from the `patches` checkout at `patches_root`. `None` for a source that applies
/// none, which reads no checkout.
///
/// # Errors
///
/// [`series_digest`]'s, for a series that does not load among others. A digest is never
/// taken of part of a series.
pub fn applied_series(
    build: &ResolvedBuild,
    kind: &PinKind,
    version: &str,
    patches_root: &Path,
) -> Result<Option<AppliedSeries>, EngineError> {
    let series = series_of(build, kind);
    if series.is_empty() {
        return Ok(None);
    }
    Ok(Some(AppliedSeries {
        series: series.to_vec(),
        sha256: series_digest(patches_root, series, kind.patch_scopes(), version)?,
    }))
}

/// Refuse a build whose kernel configuration moved since the lock was written.
///
/// `digest` is [`kernel::config_digest`](crate::build::kernel::config_digest) over the config tree as it is now, or `None`
/// for a build that compiles no kernel. A lock whose
/// [`config_sha256`](KernelPin::config_sha256) differs describes a kernel with another
/// configuration under the same revision, which apt could not tell from this one. The
/// fix is `update`, which records the new digest and moves the revision on. The
/// lock's presence of a kernel is [`check_lock_consistency`]'s to compare.
pub fn check_kernel_config(lock: &Lock, digest: Option<&str>) -> Result<(), EngineError> {
    match (&lock.kernel, digest) {
        (Some(pin), Some(digest)) if pin.config_sha256 != digest => {
            Err(EngineError::LockConfigDrift {
                axes: vec![format!(
                    "kernel configuration (base defconfig, config fragments, board \
                     device-tree sources, build settings): lock '{}' vs config tree '{}'",
                    short(&pin.config_sha256),
                    short(digest)
                )],
            })
        }
        _ => Ok(()),
    }
}

/// Refuse a build whose u-boot configuration moved since the lock was written.
///
/// `digest` is [`uboot::config_digest`](crate::build::uboot::config_digest) over the build as it resolves now, or `None` for
/// a build that compiles no u-boot. A lock whose
/// [`config_sha256`](UbootPin::config_sha256) differs would archive another package
/// under the same version. Running `update` records the new digest and moves the
/// [revision](UbootPin::revision) on. The lock's presence of a u-boot is
/// [`check_lock_consistency`]'s to compare.
pub fn check_uboot_config(lock: &Lock, digest: Option<&str>) -> Result<(), EngineError> {
    match (&lock.uboot, digest) {
        (Some(pin), Some(digest)) if pin.config_sha256 != digest => {
            Err(EngineError::LockConfigDrift {
                axes: vec![format!(
                    "u-boot configuration (defconfig, offsets, board identity, TF-A \
                     platform, build dependencies): lock '{}' vs config tree '{}'",
                    short(&pin.config_sha256),
                    short(digest)
                )],
            })
        }
        _ => Ok(()),
    }
}

/// Resolve a build to an exact [`Lock`] by consulting upstream and the vendored
/// blobs. This is the only function that uses the network.
///
/// The patches checkout is pinned first, once for everything that applies a series. A
/// missing one ([`EngineError::PatchesCheckoutMissing`]), a dirty one
/// ([`EngineError::PatchesDirty`]) or a series that does not load is refused before any
/// upstream ref is consulted. The pin is `HEAD`, so `update` needs a local clone.
/// Uncommitted changes, typically a just-imported patch, would be silently absent from
/// the lock and resurface at the next build as a pin mismatch.
/// Failing on the local problem first also keeps the refusal instant.
///
/// A build that applies no patch series skips that step entirely. There is no series to
/// pin, so the `patches` checkout is never read and the resulting lock omits `[patches]`.
/// Pinning a commit nothing consumes would both record a phantom dependency and make
/// `update` fail on a machine with no `patches` clone.
pub fn resolve_lock(build: &ResolvedBuild, opts: &UpdateOptions) -> Result<Lock, EngineError> {
    let image = build.image.as_ref();
    let patches = pin_patches(build, opts.patches_path)?;
    // What each tree is patched with, read from that checkout. A series that does not load
    // is refused here, before any upstream ref is resolved.
    let mut applied = Vec::new();
    for kind in opts.refs.kinds() {
        let version = opts.refs.get(kind.patched_with()).unwrap_or_default();
        let version = boot2deb_core::sources::normalize_ref(version);
        if let Some(series) = applied_series(build, kind, &version, opts.patches_path)? {
            applied.push((kind.clone(), series));
        }
    }
    let sources = Sources { opts, applied };
    // Pin the kernel only when it is compiled from source. A distro-package kernel is
    // installed from the mirror, so its version and hash are pinned in the solved
    // package manifest like any other package's — there is no ref to peel and no
    // commit to record, and the lock omits `[kernel]` entirely.
    let kernel = image
        .and_then(|i| i.kernel.compiled())
        .map(|kernel| sources.kernel(kernel))
        .transpose()?;
    // Likewise u-boot and the rkbin blobs: only the boot method that compiles a
    // bootloader has them. A depthcharge board's firmware is its own. The BL31 is
    // pinned as exactly one of the rkbin blob or the TF-A tree, whichever provider
    // resolution selected.
    let (uboot, tfa, blobs) = match build.rkbin_boot() {
        Some(boot) => {
            let previous = opts.previous.and_then(|l| l.blobs.as_ref());
            let tfa = boot.bl31.tfa();
            (
                Some(sources.uboot(build, boot)?),
                tfa.map(|t| sources.git(&PinKind::Tfa, &t.git))
                    .transpose()?,
                pin_blobs(boot, previous)?,
            )
        }
        None => (None, None, None),
    };
    // The GPU firmware, for the boot method whose boot volume contains it.
    let previous = opts.previous.and_then(|l| l.gpu_firmware.as_ref());
    let gpu_firmware = build
        .boot
        .rpi_firmware()
        .map(|boot| pin_gpu_firmware(&boot.gpu_firmware, previous))
        .transpose()?;
    // The media-accel sources are there only when a selected feature needs them. The lock
    // of a base build omits both tables. One pin per tree, in the SoC's declared order, so
    // the `[[userspace]]` array mirrors that SoC's own statement about its hardware.
    let trees = image.into_iter().flat_map(|i| &i.userspace);
    let userspace = trees
        .map(|t| sources.package(PinKind::Userspace(t.name.clone()), &t.name, &t.git))
        .collect::<Result<_, _>>()?;
    let ffmpeg = image
        .and_then(|i| i.ffmpeg.as_ref())
        .map(|ffmpeg| sources.ffmpeg(ffmpeg))
        .transpose()?;
    // Each out-of-tree module the board declares, in declared order.
    let modules = image.into_iter().flat_map(|i| &i.device_kmods);
    let kmods = modules
        .map(|k| sources.package(PinKind::Kmod(k.name.clone()), &k.name, &k.git))
        .collect::<Result<_, _>>()?;
    // Each application a selected feature compiles from source, in resolution order.
    let commit = patches.as_ref().map(|p| p.commit.as_str());
    let apps = image.into_iter().flat_map(|i| &i.apps);
    let apps = apps
        .map(|app| sources.app(app, commit))
        .collect::<Result<_, _>>()?;
    let mut lock = assemble_lock(
        build,
        opts.source_date_epoch,
        kernel,
        uboot,
        patches,
        tfa,
        userspace,
        ffmpeg,
        blobs,
        gpu_firmware,
        kmods,
        apps,
    );
    // The digests cover pins of several axes, so they are taken from the whole lock.
    package_inputs::record(&mut lock, build, opts.kmod_local_patches)?;
    // The rootfs epoch is this update's time only when a pin moved. An update that
    // re-resolves to the same pins keeps the epoch it had, so it neither changes the
    // times a rebuild stamps nor invalidates the rootfs cache.
    // The package revisions follow the lock this replaces: kept while each package is
    // built from the same inputs, moved on when any of its inputs moved under the same
    // upstream version.
    if let Some(previous) = opts.previous {
        lock.follow(previous);
    }
    Ok(lock)
}

/// The `patches` pin of `build`: the repository its config sets, at the `HEAD` of the local
/// checkout. `None` for a build that applies no series, which reads no checkout.
///
/// The checkout's state is established once, whatever applies a series. A missing one gets
/// the tailored setup error, not a raw git failure: `update` is the one command that
/// *requires* a local clone, where `build` fetches the commit.
fn pin_patches(build: &ResolvedBuild, root: &Path) -> Result<Option<GitPin>, EngineError> {
    let Some((source, reference)) = patches_repository(build)? else {
        return Ok(None);
    };
    if !root.join(".git").exists() {
        return Err(EngineError::PatchesCheckoutMissing {
            path: root.display().to_string(),
        });
    }
    if !git::is_clean(root)? {
        return Err(EngineError::PatchesDirty {
            root: root.display().to_string(),
        });
    }
    Ok(Some(GitPin {
        source,
        reference,
        commit: git::rev_parse_head(root)?,
    }))
}

/// The sources of one build as [`resolve_lock`] pins them, one method for each shape of
/// pin. Every revision starts at 1, and the previous lock moves it on.
struct Sources<'a> {
    opts: &'a UpdateOptions<'a>,
    /// What each patched source applies.
    applied: Vec<(PinKind, AppliedSeries)>,
}

impl Sources<'_> {
    /// The pin of `kind`, whose repository is `url`, at the ref chosen for it.
    fn git(&self, kind: &PinKind, url: &str) -> Result<GitPin, EngineError> {
        let reference = self.opts.refs.get(kind);
        let reference = reference.expect("a ref is chosen for every source of the build");
        git_pin(self.opts.remotes, url, reference)
    }

    fn applied(&self, kind: &PinKind) -> Option<AppliedSeries> {
        let found = self.applied.iter().find(|(k, _)| k == kind);
        found.map(|(_, applied)| applied.clone())
    }

    fn kernel(&self, kernel: &ResolvedCompiledKernel) -> Result<KernelPin, EngineError> {
        let pin = self.git(&PinKind::Kernel, &kernel_source_url(&kernel.source)?)?;
        let digest = self.opts.kernel_config_sha256;
        Ok(KernelPin {
            id: kernel.id.clone(),
            source: pin.source,
            reference: pin.reference,
            commit: pin.commit,
            revision: 1,
            config_sha256: digest
                .expect("the caller digests a compiled kernel's configuration")
                .to_string(),
            patches: self.applied(&PinKind::Kernel),
        })
    }

    fn uboot(
        &self,
        build: &ResolvedBuild,
        boot: &ResolvedRkbinBoot,
    ) -> Result<UbootPin, EngineError> {
        let pin = self.git(&PinKind::Uboot, &boot.uboot_source)?;
        Ok(UbootPin {
            source: pin.source,
            reference: pin.reference,
            commit: pin.commit,
            revision: 1,
            config_sha256: crate::build::uboot::config_digest(build)
                .expect("a rockchip-rkbin boot compiles u-boot"),
            patches: self.applied(&PinKind::Uboot),
        })
    }

    /// A userspace tree or an out-of-tree module, whose digest is recorded last.
    fn package(&self, kind: PinKind, name: &str, url: &str) -> Result<PackagePin, EngineError> {
        let pin = self.git(&kind, url)?;
        Ok(PackagePin {
            name: name.to_string(),
            source: pin.source,
            reference: pin.reference,
            commit: pin.commit,
            revision: 1,
            inputs_sha256: String::new(),
            patches: self.applied(&kind),
        })
    }

    fn ffmpeg(&self, ffmpeg: &FfmpegSources) -> Result<FfmpegPins, EngineError> {
        let rockchip = ffmpeg.rockchip.as_ref();
        Ok(FfmpegPins {
            revision: 1,
            inputs_sha256: String::new(),
            patches: self.applied(&PinKind::FfmpegBase),
            base: self.git(&PinKind::FfmpegBase, &ffmpeg.base.git)?,
            rockchip: rockchip
                .map(|s| self.git(&PinKind::FfmpegRockchip, &s.git))
                .transpose()?,
        })
    }

    /// An application. Its trees are pinned first, and the NuGet set a `dotnet-deb` build
    /// restores is resolved from them, patched from the `patches` checkout at
    /// `patches_commit`.
    fn app(&self, app: &App, patches_commit: Option<&str>) -> Result<AppPin, EngineError> {
        let kind = PinKind::App(app.name.clone());
        let pin = self.git(&kind, &app.git)?;
        let applied = self.applied(&kind);
        let dotnet = match &app.build {
            AppBuild::DotnetDeb(d) => {
                let packaging = PinKind::AppPackaging(app.name.clone());
                let packaging = self.git(&packaging, &d.packaging.git)?;
                let patches = patches_commit.zip(applied.as_ref());
                let nuget = self.opts.nuget.resolve(
                    app,
                    &AppTreePins {
                        app: &pin,
                        packaging: &packaging,
                        patches: patches.map(|(commit, applied)| PatchSource {
                            checkout: PatchCheckout {
                                root: self.opts.patches_path,
                                dev: false,
                            },
                            commit,
                            kind: &kind,
                            applied,
                            version: &pin.reference,
                        }),
                        sdk: &d.sdk,
                    },
                )?;
                Some(DotnetPins {
                    packaging,
                    sdk: d.sdk.clone(),
                    nuget,
                })
            }
        };
        Ok(AppPin {
            name: app.name.clone(),
            source: pin.source,
            reference: pin.reference,
            commit: pin.commit,
            revision: 1,
            inputs_sha256: String::new(),
            patches: applied,
            dotnet,
        })
    }
}

/// Resolve one git source's ref to an exact commit and record all three into a
/// [`GitPin`] (source URL, ref, commit). A full-SHA ref pins that exact commit
/// — canonicalized to lowercase so `reference` and `commit` agree and classify
/// as a bare commit; a branch/tag name is kept verbatim and peeled to its
/// commit via `ls-remote`.
fn git_pin(remotes: &RemoteRefs, url: &str, reference: &str) -> Result<GitPin, EngineError> {
    Ok(GitPin {
        source: url.to_string(),
        reference: boot2deb_core::sources::normalize_ref(reference),
        commit: remotes.resolve(url, reference)?,
    })
}

/// Write a lock to `recipes/<name>.lock` in its canonical committed form.
///
/// The lock is the build's source of truth, so it is [published](crate::publish) whole. An
/// interruption mid-write leaves the earlier lock, never a truncated one.
pub fn write_lock(path: &Path, lock: &Lock) -> Result<(), EngineError> {
    crate::publish::write(path, lock.to_toml_string()?.as_bytes())
}

/// Assemble a [`Lock`] from already-resolved values. Pure: no I/O, so the mapping
/// of build fields onto lock pins is unit-testable.
///
/// Every pin is an `Option` for the same reason: a lock records what the build
/// *depends on*, and a build depends on a kernel commit only if it compiles a kernel,
/// on a u-boot commit and rkbin blobs only if it builds a bootloader, on a patch
/// commit only if it applies a series. What a build does not have, its lock does not
/// claim.
// Each pin is its own type, so a transposed pair does not compile — the argument a
// parameter object would win here has already been won by the types. What the list is
// long *for* is that a lock has this many tables.
#[allow(clippy::too_many_arguments)]
fn assemble_lock(
    build: &ResolvedBuild,
    source_date_epoch: u64,
    kernel: Option<KernelPin>,
    uboot: Option<UbootPin>,
    patches: Option<GitPin>,
    tfa: Option<GitPin>,
    userspace: Vec<PackagePin>,
    ffmpeg: Option<FfmpegPins>,
    blobs: Option<BlobsPin>,
    gpu_firmware: Option<GpuFirmwarePin>,
    kmods: Vec<PackagePin>,
    apps: Vec<AppPin>,
) -> Lock {
    Lock {
        kernel,
        patches,
        uboot,
        tfa,
        userspace,
        ffmpeg,
        // One pin per device `device_kmods` entry; empty (and omitted from the committed
        // lock) for a board that has no out-of-tree module.
        kmods,
        // One pin per app a selected feature compiles; empty, and omitted, otherwise.
        apps,
        // The rootfs pin exists only for an image build; a u-boot-only build resolves
        // no suite, so the lock omits `[rootfs]`.
        rootfs: build.image.as_ref().map(|image| RootfsPin {
            distro: build.distro.name.clone(),
            suite: image.suite.clone(),
            // Set by the build that writes the solved manifest beside the lock.
            manifest_sha256: None,
            source_date_epoch,
        }),
        blobs,
        gpu_firmware,
        // The resolved extra-deb pins recorded verbatim — the sha256 is already the
        // exact content pin, so there is nothing to resolve. `update`
        // fetches/verifies/stores them; `build` materializes from the store. Empty
        // when no layer or feature adds one.
        extra_debs: build
            .image
            .as_ref()
            .map(|i| i.extra_debs.clone())
            .unwrap_or_default(),
        // Captured opt-in on a successful build (`--save-snapshot`), not here.
        snapshot: None,
    }
}

/// Assert the committed lock still agrees with a fresh resolution on everything the lock
/// records *from the resolved build*:
///
/// - Which sources it pins, and what the configuration decides of each: the repository,
///   the ref, the patch series, and an SDK's tarballs
/// - The kernel definition id
/// - The firmware files, by role
/// - The distribution and the suite
/// - The pre-built debs
///
/// A mismatch means the config drifted since `update` (a device/recipe/suite/feature
/// change), so the lock's pins no longer describe the point the recipe now resolves
/// to. `build` calls this up front and hard-errors with the drifted axes listed, rather
/// than building a hybrid of newly resolved axes and stale pins. A hybrid would also
/// leave the cache keyed inconsistently (some stages fold lock suite, runtime setup
/// uses resolved suite). The source-repo comparisons are what keep a commit pin
/// meaningful. A boot-method or SoC-layer flip to a different repo would otherwise
/// fetch that repo at the old commit. That commit need not exist there, or worse,
/// identifies an unrelated object.
///
/// Deliberately *not* checked: the commits, the hashes and the refs `update` takes from a
/// flag, the digests of the applied patches, and layout/image-size. The first four come
/// from `update`, so they have no fresh-resolve counterpart. The last is not recorded in
/// the lock, because `build` accepts it as a per-invocation override.
///
/// Nor is the URL of the `patches` pin compared, though a kernel definition, a boot method
/// or a feature sets it. The build fetches a series from the URL the pin
/// records, next to the commit it records. A changed setting therefore cannot send an old
/// commit to a new repository. The new URL takes effect at the next `update`.
pub fn check_lock_consistency(lock: &Lock, build: &ResolvedBuild) -> Result<(), EngineError> {
    let image = build.image.as_ref();
    let mut axes = Vec::new();
    source_drift(&mut axes, &lock.source_pins(), &resolved_pins(build));
    if let (Some(pin), Some(kernel)) = (&lock.kernel, image.and_then(|i| i.kernel.compiled())) {
        diff(&mut axes, "kernel definition", &pin.id, &kernel.id);
    }
    blob_drift(&mut axes, &lock.blob_pins(), build);
    // The rootfs pin exists iff the build produces an image.
    presence(
        &mut axes,
        "rootfs",
        lock.rootfs.is_some(),
        build.produces_image(),
    );
    if let (Some(pin), Some(image)) = (&lock.rootfs, image) {
        diff(&mut axes, "distro", &pin.distro, &build.distro.name);
        diff(&mut axes, "suite", &pin.suite, &image.suite);
    }
    let resolved_debs = image.map(|i| i.extra_debs.as_slice()).unwrap_or(&[]);
    if lock.extra_debs != resolved_debs {
        axes.push(format!(
            "extra_debs: lock records {} vs resolved {}",
            lock.extra_debs.len(),
            resolved_debs.len()
        ));
    }
    if axes.is_empty() {
        Ok(())
    } else {
        Err(EngineError::LockConfigDrift { axes })
    }
}

/// Record one drifted value as `axis: lock '<locked>' vs resolved '<resolved>'`.
fn diff(axes: &mut Vec<String>, axis: &str, locked: &str, resolved: &str) {
    if locked != resolved {
        axes.push(format!("{axis}: lock '{locked}' vs resolved '{resolved}'"));
    }
}

/// Record a *shape* drift: the lock pins something the resolved build no longer has, or
/// the reverse. A recipe that switched to a distro kernel, or a board to a boot method with
/// no u-boot, changes which pins exist at all. Building with the old ones would compile a
/// kernel the image will not install.
fn presence(axes: &mut Vec<String>, axis: &str, locked: bool, resolved: bool) {
    match (locked, resolved) {
        (true, false) => axes.push(format!("{axis}: in lock but no longer resolved")),
        (false, true) => axes.push(format!("{axis}: resolved but not in lock")),
        _ => {}
    }
}

/// A list as a drift message shows it.
fn listed(items: &[impl AsRef<str>]) -> String {
    if items.is_empty() {
        return "(none)".into();
    }
    let items: Vec<&str> = items.iter().map(AsRef::as_ref).collect();
    items.join(", ")
}

/// What a fresh resolution says of one source a lock pins.
///
/// A field is `None` where the configuration does not decide it. The ref of most sources is
/// one: `update` takes it from a flag or from the previous lock.
struct ResolvedPin {
    /// What the source is to the build, which matches it with the lock's row.
    kind: PinKind,
    /// The clone URL.
    source: Option<String>,
    /// The ref, as the lock writes it.
    reference: Option<String>,
    /// The patch series applied to it, in order. Empty for a source that applies none.
    series: Vec<String>,
    /// An SDK's tarballs, as [`sdk_digest`] writes them.
    digest: Option<String>,
}

impl ResolvedPin {
    /// A source of which the configuration decides that it exists and nothing more.
    fn of(kind: PinKind) -> Self {
        ResolvedPin {
            kind,
            source: None,
            reference: None,
            series: Vec::new(),
            digest: None,
        }
    }

    /// A tree whose repository the configuration states.
    fn tree(kind: PinKind, git: &str) -> Self {
        ResolvedPin {
            source: Some(git.to_string()),
            ..Self::of(kind)
        }
    }

    /// This source with a ref that is configuration too.
    fn at(self, reference: impl Into<String>) -> Self {
        ResolvedPin {
            reference: Some(reference.into()),
            ..self
        }
    }
}

/// Every source `update` pins for `build`, with what the configuration decides of each.
///
/// The counterpart of [`Lock::source_pins`]. A source added to one and not the other is
/// drift in every lock that has it, which the test over the shipped locks finds.
fn resolved_pins(build: &ResolvedBuild) -> Vec<ResolvedPin> {
    use boot2deb_core::sources::normalize_ref;
    let mut pins = Vec::new();
    if let Some(image) = &build.image {
        if let Some(kernel) = image.kernel.compiled() {
            pins.push(ResolvedPin {
                // A tree of unknown name has no URL to compare, and the build fails on it
                // moments later with the precise error.
                source: kernel_source_url(&kernel.source).ok(),
                ..ResolvedPin::of(PinKind::Kernel)
            });
        }
        pins.extend(
            image
                .userspace
                .iter()
                .map(|t| ResolvedPin::tree(PinKind::Userspace(t.name.clone()), &t.git)),
        );
        if let Some(ff) = &image.ffmpeg {
            pins.push(ResolvedPin::tree(PinKind::FfmpegBase, &ff.base.git));
            pins.extend(
                ff.rockchip
                    .iter()
                    .map(|s| ResolvedPin::tree(PinKind::FfmpegRockchip, &s.git)),
            );
        }
        pins.extend(
            image
                .device_kmods
                .iter()
                .map(|k| ResolvedPin::tree(PinKind::Kmod(k.name.clone()), &k.git)),
        );
        // An app's refs come from the feature rather than from `update` flags. A feature
        // moving `ref = "v12.1"` to `"v12.2"` is exactly the edit that must re-pin. So is
        // one to the SDK, which decides the NuGet set `update` resolved.
        for app in &image.apps {
            let name = || app.name.clone();
            pins.push(
                ResolvedPin::tree(PinKind::App(name()), &app.git).at(normalize_ref(&app.git_ref)),
            );
            let AppBuild::DotnetDeb(dotnet) = &app.build;
            let packaging = &dotnet.packaging;
            pins.push(
                ResolvedPin::tree(PinKind::AppPackaging(name()), &packaging.git)
                    .at(normalize_ref(&packaging.git_ref)),
            );
            pins.push(ResolvedPin {
                digest: Some(sdk_digest(&dotnet.sdk)),
                ..ResolvedPin::of(PinKind::AppSdk(name())).at(&dotnet.sdk.version)
            });
            pins.push(ResolvedPin::of(PinKind::AppNuget(name())));
        }
    }
    if let Some(boot) = build.rkbin_boot() {
        pins.push(ResolvedPin::tree(PinKind::Uboot, &boot.uboot_source));
        // A recipe that moved between BL31 providers must re-pin, not pack the other BL31.
        pins.extend(
            boot.bl31
                .tfa()
                .map(|src| ResolvedPin::tree(PinKind::Tfa, &src.git)),
        );
        if !boot.rkbin_files().is_empty() {
            let up = &boot.rkbin.upstream;
            pins.push(ResolvedPin::tree(PinKind::Rkbin, &up.git).at(&up.git_ref));
        }
    }
    if let Some(boot) = build.boot.rpi_firmware() {
        let up = &boot.gpu_firmware.upstream;
        pins.push(ResolvedPin::tree(PinKind::GpuFirmware, &up.git).at(&up.git_ref));
    }
    for pin in &mut pins {
        pin.series = series_of(build, &pin.kind).to_vec();
    }
    if pins.iter().any(|p| !p.series.is_empty()) {
        pins.push(ResolvedPin::of(PinKind::Patches));
    }
    pins
}

/// Record each way the lock's sources disagree with the resolved ones, matched by kind.
fn source_drift(axes: &mut Vec<String>, locked: &[SourcePin], resolved: &[ResolvedPin]) {
    for want in resolved {
        let label = want.kind.label();
        let Some(pin) = locked.iter().find(|p| p.kind == want.kind) else {
            presence(axes, &label, false, true);
            continue;
        };
        if let Some(source) = &want.source {
            let pinned = pin.source.as_deref().unwrap_or_default();
            diff(axes, &format!("{label} source"), pinned, source);
        }
        if let Some(reference) = &want.reference {
            diff(axes, &format!("{label} ref"), &pin.reference, reference);
        }
        diff(
            axes,
            &format!("{label} series"),
            &listed(pin.patches.as_ref().map_or(&[][..], |p| &p.series)),
            &listed(&want.series),
        );
        if want.digest.is_some() && want.digest != pin.digest {
            axes.push(format!("{label} digest: the resolved tarballs are others"));
        }
    }
    for pin in locked {
        let known = resolved.iter().any(|want| want.kind == pin.kind);
        presence(axes, &pin.kind.label(), true, known);
    }
}

/// Record each firmware file the lock pins that the resolved build does not use, and the
/// reverse. The file names come from the SoC and device layers. A layer that sets another
/// one must re-pin rather than verify and ship the old bytes.
fn blob_drift(axes: &mut Vec<String>, locked: &[BlobPin], build: &ResolvedBuild) {
    let boot = build.rkbin_boot();
    let firmware = build.boot.rpi_firmware();
    let one = |file: Option<&str>| file.map(str::to_string).into_iter().collect();
    let resolved: [(BlobRole, &str, Vec<String>); 4] = [
        (
            BlobRole::Atf,
            "rkbin:atf",
            one(boot.and_then(|b| b.bl31.rkbin_file())),
        ),
        (
            BlobRole::Tpl,
            "rkbin:tpl",
            one(boot.and_then(|b| b.rkbin.tpl.as_deref())),
        ),
        (
            BlobRole::Bl32,
            "rkbin:bl32",
            one(boot.and_then(|b| b.rkbin.bl32.as_deref())),
        ),
        (
            BlobRole::GpuFirmware,
            "gpu-firmware files",
            firmware
                .map(|b| b.gpu_firmware.files.clone())
                .unwrap_or_default(),
        ),
    ];
    for (role, axis, files) in resolved {
        let pinned: Vec<&str> = locked
            .iter()
            .filter(|b| b.role == role)
            .map(|b| b.file.as_str())
            .collect();
        diff(axes, axis, &listed(&pinned), &listed(&files));
    }
}

/// Which of `kinds` get other patches from a `patches` checkout than `lock` records, as
/// one clause, or `None` when all of them get the same.
///
/// Read-only and non-enforcing, for the survey commands. They verify the *working tree* on
/// purpose, because that is what patch co-development needs. They therefore owe the reader
/// a note where their green says nothing about the pinned patches. A checkout at another
/// commit, or with uncommitted changes, that has the same patches needs no note. A series
/// that does not load counts as different, and the survey then fails on it itself.
pub fn patches_drift(
    patches_root: &Path,
    lock: &Lock,
    kinds: &[PinKind],
) -> Result<Option<String>, EngineError> {
    let checkout = PatchCheckout {
        root: patches_root,
        dev: true,
    };
    let mut differ = Vec::new();
    for kind in kinds {
        if let Some(source) = PatchSource::of(lock, kind, Some(checkout))? {
            if !source.matches_lock().unwrap_or(false) {
                differ.push(kind.label());
            }
        }
    }
    if differ.is_empty() {
        return Ok(None);
    }
    Ok(Some(format!(
        "the patches of {} in {}, at {}, are not the ones the lock records",
        differ.join(", "),
        patches_root.display(),
        short(&git::rev_parse_head(patches_root)?)
    )))
}

/// Upstream URL for a kernel source. A known tree name resolves to a git.kernel.org
/// URL, and an explicit `{ git, ref }` uses its URL directly. Also the default
/// clone source for the kernel build stage when `--kernel-src` is not given.
pub fn kernel_source_url(source: &KernelSource) -> Result<String, EngineError> {
    match source {
        KernelSource::Named(name) => named_tree_url(name)
            .ok_or_else(|| EngineError::UnknownSourceTree { name: name.clone() }),
        KernelSource::Git { git, .. } => Ok(git.clone()),
    }
}

/// Map a well-known kernel tree name to its clone URL.
fn named_tree_url(name: &str) -> Option<String> {
    let url = match name {
        "linux-stable" => "https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux-stable.git",
        "torvalds" | "linux" => {
            "https://git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git"
        }
        _ => return None,
    };
    Some(url.to_string())
}

/// Pin the GPU firmware an `rpi-firmware` image's boot volume contains: the commit
/// [`blobrepo::resolve`] picks and each file's `"<filename>@sha256:<hex>"`, in the SoC
/// layer's order. The image stage fetches and verifies exactly these
/// ([`blobrepo::ensure_files`]).
fn pin_gpu_firmware(
    firmware: &boot2deb_core::model::GpuFirmware,
    previous: Option<&GpuFirmwarePin>,
) -> Result<GpuFirmwarePin, EngineError> {
    let up = &firmware.upstream;
    let names: Vec<&str> = firmware.files.iter().map(String::as_str).collect();
    let keep = previous
        .filter(|p| p.source == up.git && p.reference == up.git_ref)
        .map(|p| p.commit.as_str());
    let fetched = blobrepo::resolve(up, keep, &names)?;
    Ok(GpuFirmwarePin {
        source: up.git.clone(),
        reference: up.git_ref.clone(),
        commit: fetched.commit.clone(),
        files: fetched
            .files
            .iter()
            .map(|(f, bytes)| blobs::pin(f, bytes))
            .collect(),
    })
}

/// Pin the rkbin blobs a u-boot build consumes: the commit [`blobrepo::resolve`] picks
/// and each listed file's `"<filename>@sha256:<hex>"`, hashed from the bytes at that
/// commit. The u-boot stage fetches and verifies exactly these
/// ([`blobrepo::ensure_files`]). `None` for a build that consumes no rkbin file.
fn pin_blobs(
    boot: &boot2deb_core::model::ResolvedRkbinBoot,
    previous: Option<&BlobsPin>,
) -> Result<Option<BlobsPin>, EngineError> {
    let up = &boot.rkbin.upstream;
    let names = boot.rkbin_files();
    if names.is_empty() {
        return Ok(None);
    }
    let keep = previous
        .filter(|p| p.source == up.git && p.reference == up.git_ref)
        .map(|p| p.commit.as_str());
    let fetched = blobrepo::resolve(up, keep, &names)?;
    let pin_of = |name: &str| {
        fetched
            .files
            .iter()
            .find(|(f, _)| f == name)
            .map(|(f, bytes)| blobs::pin(f, bytes))
            .expect("blobrepo::resolve returns every file it was asked for")
    };
    Ok(Some(BlobsPin {
        source: up.git.clone(),
        reference: up.git_ref.clone(),
        commit: fetched.commit.clone(),
        atf: boot.bl31.rkbin_file().map(pin_of),
        tpl: boot.rkbin.tpl.as_deref().map(pin_of),
        bl32: boot.rkbin.bl32.as_deref().map(pin_of),
    }))
}

#[cfg(test)]
mod tests {
    /// The configuration digest the fixtures' `update` records for a compiled kernel.
    const CONFIG_SHA256: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";

    /// `build` refuses a lock whose recorded configuration is not the tree's, states the
    /// axis, and says to re-run `update`. A matching tree, and a build with no compiled
    /// kernel, pass.
    #[test]
    fn a_kernel_configuration_that_moved_since_the_lock_is_refused() {
        let lock = matching_lock(&rk1_build());
        check_kernel_config(&lock, Some(CONFIG_SHA256)).unwrap();
        check_kernel_config(&lock, None).unwrap();
        let moved = "e".repeat(64);
        let err = check_kernel_config(&lock, Some(&moved)).unwrap_err();
        let EngineError::LockConfigDrift { axes } = &err else {
            panic!("{err}");
        };
        assert_eq!(axes.len(), 1);
        assert!(axes[0].starts_with("kernel configuration"), "{}", axes[0]);
        assert!(err.to_string().contains("boot2deb update"), "{err}");
    }

    /// `build` refuses a lock whose u-boot digest is not the config tree's, naming the
    /// axis and `update` as the fix, and has nothing to compare for a build that
    /// compiles no u-boot.
    #[test]
    fn a_uboot_configuration_that_moved_since_the_lock_is_refused() {
        let build = rk1_build();
        let lock = matching_lock(&build);
        let digest = crate::build::uboot::config_digest(&build).unwrap();
        check_uboot_config(&lock, Some(&digest)).unwrap();
        check_uboot_config(&lock, None).unwrap();
        let err = check_uboot_config(&lock, Some(&"e".repeat(64))).unwrap_err();
        let EngineError::LockConfigDrift { axes } = &err else {
            panic!("{err}");
        };
        assert_eq!(axes.len(), 1);
        assert!(axes[0].starts_with("u-boot configuration"), "{}", axes[0]);
        assert!(err.to_string().contains("boot2deb update"), "{err}");
    }

    /// A resolver for builds that declare no `dotnet-deb` app: reaching it is a bug in
    /// the test, not a resolution to stub.
    struct NoApps;
    impl NugetResolver for NoApps {
        fn resolve(&self, app: &App, _: &AppTreePins) -> Result<NugetPin, EngineError> {
            panic!(
                "no app is declared, yet NuGet was asked to resolve '{}'",
                app.name
            )
        }
    }
    use super::*;
    use crate::test_support::{rk1_build, rk1_lock};
    use crate::testrepo::TestRepo;
    use boot2deb_core::model::ResolvedBoot;
    use boot2deb_core::testsupport::{applied, image_of, named_pin};

    #[test]
    fn named_tree_maps_to_kernel_org() {
        assert!(named_tree_url("linux-stable")
            .unwrap()
            .contains("linux-stable.git"));
        assert!(named_tree_url("bogus-tree").is_none());
    }

    /// A survey says which sources it read other patches for, and says nothing for a checkout
    /// that has the lock's, at whatever commit. One that warned on every run would train the
    /// reader to ignore it.
    #[test]
    fn patches_drift_names_the_sources_whose_patches_differ() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = TestRepo::init(tmp.path());
        repo.write("series/a.toml", "kernel = [\"k.patch\"]\nuserspace = []\n");
        repo.write("series/b.toml", "uboot = [\"u.patch\"]\n");
        repo.write("k.patch", "kernel");
        repo.write("u.patch", "u-boot");
        repo.commit("one");
        let mut lock = rk1_lock();
        let kinds = [PinKind::Kernel, PinKind::Uboot, PinKind::Tfa];
        let record = |kind: &PinKind, series: &str| {
            let version = lock.series_version(kind).unwrap();
            let series = vec![series.to_string()];
            Some(AppliedSeries {
                sha256: series_digest(tmp.path(), &series, kind.patch_scopes(), version).unwrap(),
                series,
            })
        };
        let (kernel, uboot) = (record(&kinds[0], "a"), record(&kinds[1], "b"));
        lock.kernel.as_mut().unwrap().patches = kernel;
        lock.uboot.as_mut().unwrap().patches = uboot;
        let drift = || patches_drift(tmp.path(), &lock, &kinds).unwrap();
        repo.write("unrelated", "x");
        assert_eq!(drift(), None);
        repo.write("u.patch", "edited");
        let said = drift().unwrap();
        assert!(said.starts_with("the patches of u-boot in "), "{said}");
        std::fs::remove_file(tmp.path().join("series/a.toml")).unwrap();
        assert!(drift().unwrap().contains("of kernel, u-boot in"));
    }

    /// Make `dir` a repository with one commit and return the commit.
    fn commit_one(dir: &Path) -> String {
        let repo = TestRepo::init(dir);
        repo.write("series", "x");
        repo.commit("one")
    }

    /// The error of an `update` of `build` against the checkout at `patches_path`, for one
    /// that must stop before it resolves an upstream ref.
    fn refused(build: &ResolvedBuild, patches_path: &Path) -> EngineError {
        let kernel = [(PinKind::Kernel, "v7.1.1".to_string())];
        let refs = Refs::choose("a recipe", build, &kernel, None).unwrap();
        let opts = UpdateOptions {
            refs: &refs,
            previous: None,
            remotes: &RemoteRefs::default(),
            patches_path,
            source_date_epoch: 1_790_347_034,
            kernel_config_sha256: Some(CONFIG_SHA256),
            kmod_local_patches: &[],
            nuget: &NoApps,
        };
        resolve_lock(build, &opts).unwrap_err()
    }

    /// A digest of part of a series would record a build that no build makes.
    #[test]
    fn resolve_lock_refuses_a_series_that_does_not_load() {
        let tmp = tempfile::tempdir().unwrap();
        commit_one(tmp.path());
        let build = rk1_build();
        let err = refused(&build, tmp.path());
        assert!(err.to_string().contains("rk3588-accel"), "{err}");
    }

    /// The lock pins the repository once, so a build with two has no lock.
    #[test]
    fn resolve_lock_refuses_two_patches_repositories() {
        let mut build = rk1_build();
        let ResolvedBoot::RockchipRkbin(boot) = &mut build.boot else {
            panic!("the RK1 boots its own u-boot");
        };
        boot.uboot_patches_ref = Some("other".into());
        let err = refused(&build, Path::new("/nonexistent"));
        let EngineError::PatchesRepositoryConflict { first, other, .. } = &err else {
            panic!("expected a conflict, got {err:?}");
        };
        assert_eq!((first, other), (&PinKind::Kernel, &PinKind::Uboot));
    }

    #[test]
    fn resolve_lock_refuses_a_dirty_patches_checkout_before_any_network() {
        // An uncommitted file in the patches checkout: `update` would pin a HEAD
        // that silently excludes it, so resolve_lock refuses. The clean check runs
        // before any upstream ref resolution, which keeps this test offline.
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        commit_one(repo);
        std::fs::write(repo.join("imported.patch"), "not committed").unwrap();

        let build = rk1_build();
        let err = refused(&build, repo);
        match &err {
            EngineError::PatchesDirty { root } => {
                assert_eq!(*root, repo.display().to_string());
            }
            e => panic!("expected PatchesDirty, got {e:?}"),
        }
        assert!(
            err.to_string().contains("commit them"),
            "remedy in message: {err}"
        );
    }

    #[test]
    fn a_no_patch_kernel_never_reads_the_patches_checkout() {
        // The path is not a git repository at all, which any build with a series refuses.
        // A fully-upstream board: no patch series on either axis, and no media-accel
        // sources either (the transcode stack is what a patch series exists for).
        let mut build = rk1_build();
        let image = build
            .image
            .as_mut()
            .expect("the fixture recipe builds an image");
        if let boot2deb_core::model::ResolvedKernel::Compiled(k) = &mut image.kernel {
            k.patch_series = Vec::new();
        }
        image.userspace = Vec::new();
        image.ffmpeg = None;
        if let boot2deb_core::model::ResolvedBoot::RockchipRkbin(b) = &mut build.boot {
            b.uboot_series = None;
        }
        let absent = Path::new("/definitely/not/a/git/repo");
        assert_eq!(pin_patches(&build, absent).unwrap(), None);
        // The pure assembly enforces the real contract: no series -> no `[patches]`.
        // Sources and blob files mirror the resolved build so the drift gate below
        // sees a lock that genuinely describes it.
        let boot = build.rkbin_boot().unwrap();
        let kernel = image_of(&build).kernel.compiled().unwrap();
        let lock = assemble_lock(
            &build,
            1_790_347_034,
            Some(KernelPin {
                id: kernel.id.clone(),
                source: kernel_source_url(&kernel.source).unwrap(),
                reference: "v7.1.1".into(),
                commit: "a".repeat(40),
                revision: 1,
                config_sha256: "d".repeat(64),
                patches: None,
            }),
            Some(UbootPin {
                source: boot.uboot_source.clone(),
                reference: "v2026.04".into(),
                commit: "b".repeat(40),
                revision: 1,
                config_sha256: "9".repeat(64),
                patches: None,
            }),
            None,       // patches
            None,       // tfa
            Vec::new(), // userspace
            None,       // ffmpeg
            Some(BlobsPin {
                source: "https://github.com/rockchip-linux/rkbin.git".into(),
                reference: "master".into(),
                commit: "c".repeat(40),
                atf: boot
                    .bl31
                    .rkbin_file()
                    .map(|f| format!("{f}@sha256:{}", "0".repeat(64))),
                tpl: boot
                    .rkbin
                    .tpl
                    .as_ref()
                    .map(|f| format!("{f}@sha256:{}", "1".repeat(64))),
                bl32: None,
            }),
            None,       // gpu_firmware
            Vec::new(), // kmods
            Vec::new(), // apps
        );
        assert!(lock.patches.is_none());
        assert!(!lock.to_toml_string().unwrap().contains("[patches]"));
        // ...and the drift gate agrees the lock still describes the build.
        assert!(check_lock_consistency(&lock, &build).is_ok());
    }

    #[test]
    fn write_lock_is_atomic_and_leaves_no_temp() {
        let lock = crate::test_support::rk1_lock();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("turing-rk1-forky.lock");
        write_lock(&path, &lock).unwrap();
        // The committed lock parses back to the same value...
        let back: Lock = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(lock, back);
        // ...and no `.partial` temp is left behind in the directory.
        let leftovers: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains("partial"))
            .collect();
        assert!(leftovers.is_empty(), "temp file left behind: {leftovers:?}");
    }

    /// The drifted axes of `lock` against `build`, none where they agree.
    fn drift(lock: &Lock, build: &ResolvedBuild) -> Vec<String> {
        match check_lock_consistency(lock, build) {
            Ok(()) => Vec::new(),
            Err(EngineError::LockConfigDrift { axes }) => axes,
            Err(other) => panic!("expected LockConfigDrift, got {other:?}"),
        }
    }

    /// The build point and the committed lock of `reference`.
    fn shipped(reference: &str) -> (ResolvedBuild, Lock) {
        let root = crate::test_support::repo_root();
        let overrides = boot2deb_core::model::Overrides::default();
        let build = boot2deb_core::resolve_recipe(&root, reference, &overrides).unwrap();
        (
            build,
            root.lock(&boot2deb_core::BuildPoint::parse(reference).unwrap())
                .unwrap(),
        )
    }

    /// An app's ref comes from the feature, not an `update` flag, so a feature that
    /// moves it has drifted from its lock. So has one that changes the SDK, which
    /// decided the NuGet set the lock pins.
    #[test]
    fn an_app_whose_feature_moved_has_drifted_from_its_lock() {
        let (build, lock) = shipped(
            "turing-rk1/forky+media-accel-rockchip+jellyfin+jellyfin-v4l2request+vulkan+avs-decode",
        );
        assert!(drift(&lock, &build).is_empty());

        let mut moved = build.clone();
        let app = &mut moved.image.as_mut().unwrap().apps[0];
        app.git_ref = "v99".into();
        let AppBuild::DotnetDeb(d) = &mut app.build;
        d.sdk.version = "99.0.1".into();
        d.sdk.sha512.insert("amd64".into(), "f".repeat(128));
        let axes = drift(&lock, &moved);
        assert_eq!(axes.len(), 3, "{axes:?}");
        assert!(axes[0].starts_with("app:jellyfin ref: lock 'v"), "{axes:?}");
        assert!(axes[1].starts_with("app:jellyfin:sdk ref"), "{axes:?}");
        assert!(axes[2].starts_with("app:jellyfin:sdk digest"), "{axes:?}");

        // An app the lock does not have, or that no feature selects now, is one line for
        // each input its build pins.
        let mut without = lock.clone();
        without.apps.clear();
        let axes = drift(&without, &build);
        assert!(axes.contains(&"app:jellyfin: resolved but not in lock".to_string()));
        moved.image.as_mut().unwrap().apps.clear();
        let gone = drift(&lock, &moved);
        assert!(gone.contains(&"app:jellyfin: in lock but no longer resolved".to_string()));
        assert_eq!((axes.len(), gone.len()), (4, 4));
    }

    /// The refs that are configuration are compared, so a layer that sets another one
    /// re-pins. For rkbin and the GPU firmware the SoC layer states the ref.
    #[test]
    fn a_firmware_ref_that_moved_in_the_config_is_drift() {
        let (build, lock) = shipped("turing-rk1/forky");
        let mut moved = lock.clone();
        moved.blobs.as_mut().unwrap().reference = "other".into();
        let axes = drift(&moved, &build);
        assert_eq!(axes.len(), 1, "{axes:?}");
        assert!(axes[0].starts_with("rkbin ref: lock 'other'"), "{axes:?}");

        let (build, mut lock) = shipped("raspberrypi-zero-w/forky");
        lock.gpu_firmware.as_mut().unwrap().reference = "other".into();
        let axes = drift(&lock, &build);
        assert_eq!(axes.len(), 1, "{axes:?}");
        assert!(axes[0].starts_with("gpu-firmware ref"), "{axes:?}");
    }

    /// A pin's file name is everything before its digest, so a name that contains an `@`
    /// compares whole.
    #[test]
    fn a_blob_file_name_with_an_at_sign_is_compared_whole() {
        let build = rk1_build();
        let mut boot = build.rkbin_boot().unwrap().clone();
        boot.rkbin.tpl = Some("ddr@2400.bin".into());
        let build = ResolvedBuild {
            boot: ResolvedBoot::RockchipRkbin(Box::new(boot)),
            ..build
        };
        let mut lock = matching_lock(&build);
        assert_eq!(drift(&lock, &build), [""; 0]);
        lock.blobs.as_mut().unwrap().tpl = Some("ddr@3200.bin@sha256:bb".into());
        assert_eq!(
            drift(&lock, &build),
            ["rkbin:tpl: lock 'ddr@3200.bin' vs resolved 'ddr@2400.bin'"]
        );
    }

    #[test]
    fn assembles_lock_from_resolved_build() {
        let build = rk1_build();
        let git_pin = |r: &str, c: &str| boot2deb_core::lock::GitPin {
            source: "https://src.example/repo.git".into(),
            reference: r.into(),
            commit: c.into(),
        };
        let lock = assemble_lock(
            &build,
            1_790_347_034,
            Some(KernelPin {
                id: "rk3588-mainline-7.1".into(),
                source: "https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux-stable.git".into(),
                reference: "v7.1.1".into(),
                commit: "c9acdc466e9aa96352f658b9276aa8a45b8e817d".into(),
                revision: 1,
                config_sha256: "d".repeat(64),
                patches: None,
            }),
            Some(UbootPin {
                source: build.rkbin_boot().unwrap().uboot_source.clone(),
                reference: "v2026.04".into(),
                commit: "88dc2788777babfd6322fa655df549a019aa1e69".into(),
                revision: 1,
                config_sha256: "9".repeat(64),
                patches: None,
            }),
            Some(GitPin {
                source: "https://example.invalid/patches.git".into(),
                reference: "main".into(),
                commit: "67750099d1f73e36ca3551de380744a72e4d5ef7".into(),
            }),
            None, // tfa
            vec![
                    named_pin("mpp", git_pin("mainline-cma-fix", "95a6c48816d39b190be4b7333ad6fc249c08590c")),
                    named_pin("librga", git_pin("master", "2cffdf6f332c3ddb93eb087841d78e8b487db2a3")),
                    named_pin("libmali", git_pin("master", "bd33ee262f47fd936b831afccaa0759b3ecc2482")),
                ],
            Some(FfmpegPins {
                revision: 1,
                inputs_sha256: "0".repeat(64),
                patches: Some(applied(&["rk3588-accel"], "a3")),
                base: git_pin("v4l2-request-n8.1", "b57fbbe50c9b2656fad86a1a7eeabfd2b2a50935"),
                rockchip: Some(git_pin("8.1", "f66f2f804627e4464c2d1b10181772b5437bb991")),
            }),
            Some(BlobsPin {
                source: "https://github.com/rockchip-linux/rkbin.git".into(),
                reference: "master".into(),
                commit: "c".repeat(40),
                atf: Some("rk3588_bl31_v1.51.elf@sha256:2222222222222222222222222222222222222222222222222222222222222222".into()),
                tpl: Some("rk3588_ddr_v1.19.bin@sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee".into()),
                bl32: None,
            }),
            None,       // gpu_firmware
            Vec::new(), // kmods
            Vec::new(), // apps
        );
        let kernel_pin = lock.kernel.as_ref().unwrap();
        assert_eq!(kernel_pin.id, "rk3588-mainline-7.1");
        assert_eq!(
            kernel_pin.source,
            "https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux-stable.git"
        );
        assert_eq!(kernel_pin.reference, "v7.1.1");
        // The u-boot source is recorded from the resolved boot method.
        let uboot_pin = lock.uboot.as_ref().unwrap();
        assert_eq!(uboot_pin.source, build.rkbin_boot().unwrap().uboot_source);
        assert_eq!(uboot_pin.reference, "v2026.04");
        let ff = lock.ffmpeg.as_ref().unwrap();
        assert_eq!(
            lock.userspace
                .iter()
                .find(|p| p.name == "mpp")
                .expect("the RK1 pins mpp")
                .commit,
            "95a6c48816d39b190be4b7333ad6fc249c08590c"
        );
        assert_eq!(ff.base.commit, "b57fbbe50c9b2656fad86a1a7eeabfd2b2a50935");
        assert_eq!(ff.rockchip.as_ref().unwrap().reference, "8.1");
        assert_eq!(lock.rootfs.as_ref().unwrap().suite, "forky");
        // The distro the suite resolved to comes with it, from the resolved build.
        assert_eq!(lock.rootfs.as_ref().unwrap().distro, "debian");
        assert!(lock.snapshot.is_none());
        // The shipped RK1 config pulls no pre-built debs; the recorded set is empty
        // (and omitted from the committed lock).
        assert!(lock.extra_debs.is_empty());
        // Serializes to the committed form and parses back.
        let text = lock.to_toml_string().unwrap();
        let back: Lock = toml::from_str(&text).unwrap();
        assert_eq!(lock, back);
    }

    #[test]
    fn lock_consistency_passes_when_matching_and_names_drift() {
        let build = rk1_build();
        let base_lock = || matching_lock(&build);
        // In step with the resolve → passes.
        check_lock_consistency(&base_lock(), &build).unwrap();
        // A suite change (config drifted since update) is caught and named.
        let mut drifted = base_lock();
        drifted.rootfs.as_mut().unwrap().suite = "sid".into();
        assert_eq!(
            drift(&drifted, &build),
            ["suite: lock 'sid' vs resolved 'forky'"]
        );
        // So is a suite that now resolves to another distribution: the solved manifest
        // beside the lock was resolved against the other archive.
        let mut drifted = base_lock();
        drifted.rootfs.as_mut().unwrap().distro = "ubuntu".into();
        assert_eq!(
            drift(&drifted, &build),
            ["distro: lock 'ubuntu' vs resolved 'debian'"]
        );
        // Multiple drifted axes are all reported.
        let mut drifted = base_lock();
        drifted.kernel.as_mut().unwrap().id = "other-kernel".into();
        let kernel = drifted.kernel.as_mut().unwrap();
        kernel.patches.as_mut().unwrap().series = vec!["other-series".into()];
        assert_eq!(drift(&drifted, &build).len(), 2);
        // What the series come to is `update`'s, and has no counterpart in the config.
        let mut repinned = base_lock();
        repinned.kernel.as_mut().unwrap().patches = Some(applied(
            &image_of(&build)
                .kernel
                .patch_series()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            "b1",
        ));
        assert_eq!(drift(&repinned, &build), Vec::<String>::new());
    }

    /// Every committed lock, variants included, describes the build point its recipe
    /// resolves to today. A config edit that would make `build` refuse a shipped lock
    /// fails here instead, naming the lock and its drifted axes.
    #[test]
    fn every_shipped_lock_agrees_with_its_fresh_resolution() {
        let root = crate::test_support::repo_root();
        let recipes = root.path().join("recipes");
        let mut locks = Vec::new();
        let mut dirs = vec![recipes.clone()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|e| e == "lock")
                    // The solved package manifest and an app's NuGet sidecar sit
                    // beside the lock under the same extension; neither is a lock.
                    && !path
                        .file_stem()
                        .is_some_and(|s| s.to_string_lossy().contains('.'))
                {
                    let rel = path.strip_prefix(&recipes).unwrap().with_extension("");
                    locks.push(rel.to_string_lossy().into_owned());
                }
            }
        }
        locks.sort();
        assert!(!locks.is_empty());
        let drifted: Vec<String> = locks
            .iter()
            .filter_map(|reference| {
                let build = boot2deb_core::resolve::resolve_recipe(
                    &root,
                    reference,
                    &boot2deb_core::model::Overrides::default(),
                )
                .unwrap_or_else(|e| panic!("{reference} does not resolve: {e}"));
                let lock = root
                    .lock(&boot2deb_core::BuildPoint::parse(reference).unwrap())
                    .unwrap();
                check_lock_consistency(&lock, &build)
                    .err()
                    .map(|e| format!("{reference}: {e}"))
            })
            .collect();
        assert!(drifted.is_empty(), "{drifted:#?}");
    }

    /// Selecting the other BL31 provider is drift, in both directions: the lock pins
    /// exactly the BL31 its point resolved, and a point that moved between providers
    /// re-pins rather than packing the other one.
    #[test]
    fn moving_between_bl31_providers_is_drift() {
        let rkbin = rk1_build();
        let tfa = boot2deb_core::resolve::resolve_recipe(
            &crate::test_support::repo_root(),
            crate::test_support::RK1_MEDIA_ACCEL,
            &boot2deb_core::model::Overrides {
                bl31: Some(boot2deb_core::model::Bl31Provider::Tfa),
                ..Default::default()
            },
        )
        .unwrap();
        let rkbin_lock = matching_lock(&rkbin);
        check_lock_consistency(&rkbin_lock, &rkbin).unwrap();
        let axes = drift(&rkbin_lock, &tfa);
        assert!(axes.iter().any(|a| a.starts_with("tf-a:")), "{axes:?}");
        assert!(axes.iter().any(|a| a.starts_with("rkbin:atf:")), "{axes:?}");
        // A TF-A lock for the TF-A point passes, and its source is checked against the SoC's.
        let src = tfa.rkbin_boot().unwrap().bl31.tfa().unwrap();
        let mut tfa_lock = matching_lock(&tfa);
        tfa_lock.blobs.as_mut().unwrap().atf = None;
        tfa_lock.tfa = Some(GitPin {
            source: src.git.clone(),
            reference: src.git_ref.clone(),
            commit: "e".repeat(40),
        });
        check_lock_consistency(&tfa_lock, &tfa).unwrap();
        assert!(!drift(&tfa_lock, &rkbin).is_empty());
        tfa_lock.tfa.as_mut().unwrap().source = "https://example.invalid/fork.git".into();
        let axes = drift(&tfa_lock, &tfa);
        assert_eq!(axes.len(), 1, "{axes:?}");
        assert!(axes[0].starts_with("tf-a source"), "{axes:?}");
    }

    #[test]
    fn a_media_accel_tree_appearing_or_vanishing_is_drift_on_both_axes() {
        // The userspace and ffmpeg pins exist together — resolution gates both on the
        // same media-accel feature — so both must be presence-checked, not only
        // compared where the lock and the resolve happen to agree. A lock that lost one
        // would otherwise reach a build that demands it.
        let build = rk1_build();
        for drop_axis in ["userspace", "ffmpeg"] {
            let mut lock = matching_lock(&build);
            match drop_axis {
                "userspace" => lock.userspace = Vec::new(),
                _ => lock.ffmpeg = None,
            }
            let axes = drift(&lock, &build);
            assert!(
                axes.iter().any(|a| a.ends_with("resolved but not in lock")),
                "dropping {drop_axis} must report a presence drift: {axes:?}"
            );
        }
    }

    #[test]
    fn update_names_a_missing_patches_checkout_with_a_remedy() {
        // A kernel with a patch series needs a local checkout (the pin is its
        // HEAD); a missing one is the tailored setup error, not a raw git failure
        // — and it fails before any upstream ref is consulted.
        let build = rk1_build();
        match refused(&build, Path::new("/definitely/not/a/checkout")) {
            EngineError::PatchesCheckoutMissing { path } => {
                assert!(path.contains("definitely"), "{path}");
            }
            other => panic!("expected PatchesCheckoutMissing, got {other:?}"),
        }
    }

    #[test]
    fn lock_consistency_catches_source_and_blob_drift() {
        // The axes that matter here: a config flip that changes where a commit pin points
        // (boot method / SoC layer source) or which blob files the build consumes
        // must fail the drift gate, not fetch the old pin from the new place.
        let build = rk1_build();
        let base_lock = |mutate: &dyn Fn(&mut Lock)| {
            let mut lock = matching_lock(&build);
            mutate(&mut lock);
            lock
        };
        for (label, lock) in [
            (
                "u-boot source",
                base_lock(&|l| {
                    l.uboot.as_mut().unwrap().source = "https://other.example/u-boot.git".into()
                }),
            ),
            (
                "kernel source",
                base_lock(&|l| {
                    l.kernel.as_mut().unwrap().source = "https://other.example/linux.git".into()
                }),
            ),
            (
                "mpp source",
                base_lock(&|l| {
                    l.userspace
                        .iter_mut()
                        .find(|p| p.name == "mpp")
                        .expect("the fixture pins mpp")
                        .source = "https://other.example/mpp.git".into()
                }),
            ),
            (
                "ffmpeg-base source",
                base_lock(&|l| {
                    l.ffmpeg.as_mut().unwrap().base.source =
                        "https://other.example/ffmpeg.git".into()
                }),
            ),
            (
                "rkbin source",
                base_lock(&|l| {
                    l.blobs.as_mut().unwrap().source = "https://other.example/rkbin.git".into()
                }),
            ),
            (
                "rkbin:atf",
                base_lock(&|l| {
                    l.blobs.as_mut().unwrap().atf = Some("rk3588_bl31_v0.99.elf@sha256:aa".into())
                }),
            ),
            (
                "rkbin:bl32",
                base_lock(&|l| l.blobs.as_mut().unwrap().bl32 = Some("optee.bin@sha256:dd".into())),
            ),
        ] {
            let axes = drift(&lock, &build);
            assert_eq!(axes.len(), 1, "{label}: exactly one axis drifts: {axes:?}");
            assert!(axes[0].contains(label), "{label} named in: {}", axes[0]);
        }
    }

    /// A lock whose resolve-derived axes all match `build` — the drift-test
    /// baseline (commits/hashes are placeholders; the gate never reads them).
    fn matching_lock(build: &ResolvedBuild) -> Lock {
        let ff = image_of(build).ffmpeg.as_ref().unwrap();
        let git = |source: &str, c: &str| GitPin {
            source: source.into(),
            reference: "r".into(),
            commit: c.into(),
        };
        let kernel = image_of(build).kernel.compiled().unwrap();
        let boot = build.rkbin_boot().unwrap();
        let patched = |kind: &PinKind| {
            let series: Vec<&str> = series_of(build, kind).iter().map(String::as_str).collect();
            (!series.is_empty()).then(|| applied(&series, "a1"))
        };
        Lock {
            kernel: Some(KernelPin {
                id: kernel.id.clone(),
                source: kernel_source_url(&kernel.source).unwrap(),
                reference: "v7.1.1".into(),
                commit: "kc".into(),
                revision: 1,
                config_sha256: "d".repeat(64),
                patches: patched(&PinKind::Kernel),
            }),
            patches: Some(GitPin {
                source: "https://example.invalid/patches.git".into(),
                reference: "main".into(),
                commit: "p".into(),
            }),
            uboot: Some(UbootPin {
                source: boot.uboot_source.clone(),
                reference: "v".into(),
                commit: "u".into(),
                revision: 1,
                config_sha256: crate::build::uboot::config_digest(build).unwrap(),
                patches: patched(&PinKind::Uboot),
            }),
            // Mirror whichever trees the fixture's SoC declares, so the lock built
            // here matches the config it is later drift-checked against.
            userspace: image_of(build)
                .userspace
                .iter()
                .map(|t| PackagePin {
                    patches: patched(&PinKind::Userspace(t.name.clone())),
                    ..named_pin(&t.name, git(&t.git, "c"))
                })
                .collect(),
            ffmpeg: Some(FfmpegPins {
                revision: 1,
                inputs_sha256: "0".repeat(64),
                patches: patched(&PinKind::FfmpegBase),
                base: git(&ff.base.git, "b"),
                rockchip: ff.rockchip.as_ref().map(|s| git(&s.git, "rk")),
            }),
            rootfs: Some(RootfsPin {
                distro: "debian".into(),
                suite: image_of(build).suite.clone(),
                manifest_sha256: None,
                source_date_epoch: 1_790_347_034,
            }),
            blobs: Some(BlobsPin {
                source: "https://github.com/rockchip-linux/rkbin.git".into(),
                reference: "master".into(),
                commit: "c".repeat(40),
                atf: boot.bl31.rkbin_file().map(|f| format!("{f}@sha256:aa")),
                tpl: boot.rkbin.tpl.as_ref().map(|f| format!("{f}@sha256:bb")),
                bl32: boot.rkbin.bl32.as_ref().map(|f| format!("{f}@sha256:cc")),
            }),
            extra_debs: image_of(build).extra_debs.clone(),
            ..Default::default()
        }
    }
}
