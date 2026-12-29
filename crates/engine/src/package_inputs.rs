//! What each compiled package is built from, stated once per stage.
//!
//! Every stage module has an `inputs` function that returns an `Inputs`. Those are the
//! labeled values of the lock and the config tree that decide the package's bytes. Two
//! things read them:
//!
//! - The lock records their digest beside the pin's `revision`
//!   ([`KernelPin::config_sha256`], [`UbootPin::config_sha256`],
//!   [`PackagePin::inputs_sha256`], [`FfmpegPins::inputs_sha256`],
//!   [`AppPin::inputs_sha256`]). [`record`] writes the package digests for `update`,
//!   whose [`Lock::carry_package_revisions`] then moves a revision on where the digest
//!   moved. [`check`] recomputes them for `build`.
//! - The stage's `keys` folds the same records into the output signature, then the terms
//!   only the build host has. So an input the cache is keyed on cannot be one the lock
//!   does not notice.
//!
//! Two hosts compute one digest from one lock, because `inputs` leaves out what the
//! machine or the command line decides:
//!
//! - The sandbox and toolchain identities, and the job count.
//! - A `--patches-path` checkout.
//! - An optional tree a run asks for with `--userspace`.
//!
//! Pure, apart from reading the config tree's own files: the kernel's fragments and
//! device-tree sources, and the modules' local patches.

use crate::build::{app, ffmpeg, kmod, userspace};
use crate::error::EngineError;
use crate::signature::SignatureBuilder;
use boot2deb_core::hex::short;
#[cfg(doc)]
use boot2deb_core::lock::{AppPin, FfmpegPins, KernelPin, PackagePin, UbootPin};
use boot2deb_core::lock::{AppliedSeries, Lock};
use boot2deb_core::pins::{PinKind, SourcePin};
use boot2deb_core::ResolvedBuild;
use std::path::PathBuf;

/// What one package is built from, as labeled records in a fixed order.
///
/// A record is one value, a list whose order the build depends on, or a set. A set's
/// order never reaches its readers: both see it sorted and without repeats.
#[derive(Debug, Clone, Default)]
pub(crate) struct Inputs {
    records: Vec<Input>,
}

/// One record of an [`Inputs`].
#[derive(Debug, Clone)]
struct Input {
    label: &'static str,
    shape: Shape,
    /// The values as the stage gave them.
    values: Vec<String>,
}

/// How the values of an [`Input`] are read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    One,
    Ordered,
    Set,
}

impl Input {
    /// The values both readers see.
    fn canonical(&self) -> Vec<&str> {
        let mut values: Vec<&str> = self.values.iter().map(String::as_str).collect();
        if self.shape == Shape::Set {
            values.sort_unstable();
            values.dedup();
        }
        values
    }
}

impl Inputs {
    /// No records yet.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Add one value.
    pub(crate) fn one(&mut self, label: &'static str, value: impl Into<String>) -> &mut Self {
        self.push(label, Shape::One, [value])
    }

    /// Add a list whose order the build depends on.
    pub(crate) fn ordered<V: Into<String>>(
        &mut self,
        label: &'static str,
        values: impl IntoIterator<Item = V>,
    ) -> &mut Self {
        self.push(label, Shape::Ordered, values)
    }

    /// Add a list whose order the build does not depend on.
    pub(crate) fn set<V: Into<String>>(
        &mut self,
        label: &'static str,
        values: impl IntoIterator<Item = V>,
    ) -> &mut Self {
        self.push(label, Shape::Set, values)
    }

    /// Add what the package's source is patched with. A tree with no series adds nothing.
    ///
    /// The digest is all of it. The series' names and the `patches` commit are not what the
    /// package is built from.
    pub(crate) fn patches(&mut self, applied: Option<&AppliedSeries>) -> &mut Self {
        if let Some(applied) = applied {
            self.one("patches", &applied.sha256);
        }
        self
    }

    fn push<V: Into<String>>(
        &mut self,
        label: &'static str,
        shape: Shape,
        values: impl IntoIterator<Item = V>,
    ) -> &mut Self {
        self.records.push(Input {
            label,
            shape,
            values: values.into_iter().map(Into::into).collect(),
        });
        self
    }

    /// The sha256 a lock records, as 64 lowercase hex.
    ///
    /// Each value is written under its label with its length, so no two lists of values
    /// digest alike, wherever their text breaks. A list with no values writes nothing.
    pub(crate) fn digest(&self) -> String {
        let mut text = String::new();
        for record in &self.records {
            for value in record.canonical() {
                text.push_str(&format!("{} {} {value}\n", record.label, value.len()));
            }
        }
        crate::blobs::sha256_hex(text.as_bytes())
    }

    /// Fold every record into a cache key.
    pub(crate) fn fold_into(&self, b: &mut SignatureBuilder) {
        for record in &self.records {
            match (record.shape, record.canonical().as_slice()) {
                (Shape::One, [value]) => b.fold_scalar(record.label, value),
                (_, values) => b.fold_ordered(record.label, values),
            };
        }
    }
}

/// Write the digest of every userspace, FFmpeg, module and app pin of `lock` into it,
/// from the lock's own pins and `build`'s settings.
///
/// `kmod_local_patches` is each module's local patch files in apply order, keyed by its
/// name. A pin that `build` declares no source for keeps the digest it has.
/// [`check_lock_consistency`](crate::pins::check_lock_consistency) refuses that lock.
///
/// # Errors
///
/// [`EngineError::Io`] for a local patch file that cannot be read.
pub fn record(
    lock: &mut Lock,
    build: &ResolvedBuild,
    kmod_local_patches: &[(String, Vec<PathBuf>)],
) -> Result<(), EngineError> {
    let Some(image) = build.image.as_ref() else {
        return Ok(());
    };
    // The trees come first: ffmpeg's digest covers those of the trees it links.
    for i in 0..lock.userspace.len() {
        let trees = userspace::recorded_trees(&image.userspace, &lock.userspace[i].name);
        if let Some(tree) = trees.iter().find(|t| t.name == lock.userspace[i].name) {
            let inputs = userspace::inputs(lock, tree, &lock.userspace[i], &trees)?;
            lock.userspace[i].inputs_sha256 = inputs.digest();
        }
    }
    if let Some(inputs) = ffmpeg::recorded_inputs(lock, image)? {
        if let Some(pin) = lock.ffmpeg.as_mut() {
            pin.inputs_sha256 = inputs.digest();
        }
    }
    for pin in &mut lock.kmods {
        let Some(kmod) = image.device_kmods.iter().find(|k| k.name == pin.name) else {
            continue;
        };
        let local = kmod_local_patches
            .iter()
            .find(|(name, _)| name == &pin.name)
            .map_or(&[][..], |(_, files)| files);
        pin.inputs_sha256 = kmod::inputs(pin, kmod, local)?.digest();
    }
    for i in 0..lock.apps.len() {
        if let Some(app) = image.apps.iter().find(|a| a.name == lock.apps[i].name) {
            lock.apps[i].inputs_sha256 = app::inputs(lock, app, &lock.apps[i])?.digest();
        }
    }
    Ok(())
}

/// Refuse a build of a package whose inputs moved since the lock was written.
///
/// The digests are recomputed as [`record`] writes them. One that differs would archive
/// another package under the version the lock gives it, which apt could not tell from the
/// last. `update` records the new digest and moves the revision on. Whether the lock and
/// the build have the same packages is
/// [`check_lock_consistency`](crate::pins::check_lock_consistency)'s to compare.
///
/// # Errors
///
/// [`EngineError::LockConfigDrift`] with each package that moved, and [`record`]'s.
pub fn check(
    lock: &Lock,
    build: &ResolvedBuild,
    kmod_local_patches: &[(String, Vec<PathBuf>)],
) -> Result<(), EngineError> {
    let mut now = lock.clone();
    record(&mut now, build, kmod_local_patches)?;
    let axes: Vec<String> = digests(lock)
        .into_iter()
        .zip(digests(&now))
        .filter(|(locked, now)| locked.digest != now.digest)
        .map(|(locked, now)| {
            let shown = |pin: &SourcePin| pin.digest.as_deref().map_or("", short).to_string();
            format!(
                "what {} is built from: lock '{}' vs config tree '{}'",
                locked.kind,
                shown(&locked),
                shown(&now)
            )
        })
        .collect();
    if axes.is_empty() {
        Ok(())
    } else {
        Err(EngineError::LockConfigDrift { axes })
    }
}

/// The pin of every package digest of `lock`, in the lock's order. The kernel's and
/// u-boot's digests are of a configuration, which [`crate::pins`] checks.
fn digests(lock: &Lock) -> Vec<SourcePin> {
    let mut pins = lock.source_pins();
    pins.retain(|p| p.revision.is_some() && !matches!(p.kind, PinKind::Kernel | PinKind::Uboot));
    pins
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{build_of, lock_of};
    use boot2deb_core::model::{AppBuild, UserspaceTree};
    use boot2deb_core::ResolvedImage;

    /// The recipe with an app that has a patch series beside every other kind of pin
    /// but a module.
    const APP: &str =
        "turing-rk1/forky+media-accel-rockchip+jellyfin+jellyfin-v4l2request+vulkan+avs-decode";
    /// The recipe with a module that has a firmware package and local patches.
    const KMOD: &str = "h96-max-m9/media-accel";

    fn point(recipe: &str) -> (Lock, ResolvedBuild) {
        (lock_of(recipe), build_of(recipe))
    }

    /// The packages whose digest moves when `edit` changes the lock or the build.
    fn moved(recipe: &str, edit: impl FnOnce(&mut Lock, &mut ResolvedImage)) -> Vec<String> {
        let (mut lock, mut build) = point(recipe);
        record(&mut lock, &build, &[]).unwrap();
        let before = lock.clone();
        edit(&mut lock, build.image.as_mut().unwrap());
        record(&mut lock, &build, &[]).unwrap();
        digests(&before)
            .into_iter()
            .zip(digests(&lock))
            .filter(|(a, b)| a.digest != b.digest)
            .map(|(a, _)| a.kind.label())
            .collect()
    }

    fn tree<'a>(image: &'a mut ResolvedImage, name: &str) -> &'a mut UserspaceTree {
        image.userspace.iter_mut().find(|t| t.name == name).unwrap()
    }

    const MPP: &str = "mpp";
    const RGA: &str = "librga";
    const MALI: &str = "libmali";
    const FFMPEG: &str = "ffmpeg-base";
    const AIC: &str = "kmod:aic8800";
    const JELLYFIN: &str = "app:jellyfin";

    #[test]
    fn a_digest_separates_values_that_join_alike() {
        let digest = |records: &[(&'static str, &str)]| {
            let mut inputs = Inputs::new();
            for (label, value) in records {
                inputs.one(label, *value);
            }
            inputs.digest()
        };
        let one = digest(&[("a", "x\nb 1 y")]);
        assert_ne!(one, digest(&[("a", "x"), ("b", "y")]));
        assert_ne!(digest(&[("a", "x")]), digest(&[("b", "x")]));
        assert_eq!(one.len(), 64);
    }

    /// The lock's digest and the cache key read one list, so a set is the same set to
    /// both, and a list whose order matters moves both.
    #[test]
    fn a_set_has_no_order_for_either_reader() {
        let read = |add: &dyn Fn(&mut Inputs)| {
            let mut inputs = Inputs::new();
            add(&mut inputs);
            let mut b = SignatureBuilder::new("n", 1);
            inputs.fold_into(&mut b);
            (inputs.digest(), b.finish())
        };
        assert_eq!(
            read(&|i| {
                i.set("dep", ["b", "a", "b"]);
            }),
            read(&|i| {
                i.set("dep", ["a", "b"]);
            })
        );
        let forward = read(&|i| {
            i.ordered("flag", ["a", "b"]);
        });
        let back = read(&|i| {
            i.ordered("flag", ["b", "a"]);
        });
        assert_ne!(forward.0, back.0);
        assert_ne!(forward.1, back.1);
    }

    #[test]
    fn a_setting_that_moved_with_no_pin_moves_the_packages_it_reaches() {
        assert!(moved(APP, |_, _| {}).is_empty());
        // A tree's own settings. ffmpeg links MPP, so its digest covers MPP's.
        assert_eq!(
            moved(APP, |_, i| tree(i, "mpp").debs.push("mpp-extra".into())),
            [MPP, FFMPEG]
        );
        assert_eq!(
            moved(APP, |_, i| tree(i, "libmali").targets_filter =
                Some("other".into())),
            [MALI]
        );
        // The build dependencies of a tree every run compiles are in the root of each.
        assert_eq!(
            moved(APP, |_, i| tree(i, "librga")
                .build_deps
                .push("x-dev".into())),
            [MPP, RGA, MALI, FFMPEG]
        );
        // Those of an optional tree are only in its own.
        assert_eq!(
            moved(APP, |_, i| tree(i, "libmali")
                .build_deps
                .push("x-dev".into())),
            [MALI]
        );
        // ffmpeg's flags and the prebuilt libraries it links.
        assert_eq!(
            moved(APP, |_, i| i.ffmpeg_nonfree = !i.ffmpeg_nonfree),
            [FFMPEG]
        );
        assert_eq!(moved(APP, |_, i| i.ffmpeg_libs[0].flag.push('x')), [FFMPEG]);
        assert_eq!(
            moved(APP, |l, _| {
                let deb = l
                    .extra_debs
                    .iter_mut()
                    .find(|d| d.wanted_at(boot2deb_core::model::ExtraDebTarget::Ffmpeg))
                    .unwrap();
                deb.sha256 = "1".repeat(64);
            }),
            [FFMPEG]
        );
        // An app's settings.
        assert_eq!(moved(APP, |_, i| i.apps[0].deb.push('x')), [JELLYFIN]);
        assert_eq!(
            moved(APP, |_, i| {
                let AppBuild::DotnetDeb(build) = &mut i.apps[0].build;
                build.project.push('x');
            }),
            [JELLYFIN]
        );
        // A module's, for the module packages and the firmware package alike.
        assert_eq!(
            moved(KMOD, |_, i| i.device_kmods[0].make_args.push("X=n".into())),
            [AIC]
        );
        assert_eq!(
            moved(KMOD, |_, i| i.device_kmods[0].modules.push("x".into())),
            [AIC]
        );
        assert_eq!(
            moved(KMOD, |_, i| {
                i.device_kmods[0].firmware.as_mut().unwrap().install = "x".into()
            }),
            [AIC]
        );
    }

    #[test]
    fn a_pin_that_moved_moves_the_packages_it_reaches() {
        let other = || "1".repeat(40);
        // What each tree is patched with. ffmpeg links MPP, so its digest covers MPP's.
        let patched = |applied: &mut Option<AppliedSeries>| {
            applied.as_mut().unwrap().sha256 = "1".repeat(64);
        };
        assert_eq!(
            moved(APP, |l, _| patched(&mut l.userspace[0].patches)),
            [MPP, FFMPEG]
        );
        assert_eq!(
            moved(APP, |l, _| patched(&mut l.ffmpeg.as_mut().unwrap().patches)),
            [FFMPEG]
        );
        assert_eq!(
            moved(APP, |l, _| patched(&mut l.apps[0].patches)),
            [JELLYFIN]
        );
        assert_eq!(
            moved(APP, |l, _| l.ffmpeg.as_mut().unwrap().base.commit = other()),
            [FFMPEG]
        );
        assert_eq!(
            moved(APP, |l, _| {
                let nuget = &mut l.apps[0].dotnet.as_mut().unwrap().nuget;
                nuget.manifest_sha256 = "1".repeat(64);
            }),
            [JELLYFIN]
        );
        assert_eq!(moved(KMOD, |l, _| l.kmods[0].commit = other()), [AIC]);
        // The suite's compiler and libraries build everything but a module.
        assert_eq!(
            moved(APP, |l, _| l.rootfs.as_mut().unwrap().suite = "sid".into()),
            [MPP, RGA, MALI, FFMPEG, JELLYFIN]
        );
    }

    #[test]
    fn what_reaches_no_package_moves_no_digest() {
        let quiet = |edit: fn(&mut Lock, &mut ResolvedImage)| {
            assert_eq!(moved(APP, edit), Vec::<String>::new());
        };
        // The commit identifies a tree, wherever it is fetched from.
        quiet(|l, _| l.userspace[0].source.push('x'));
        // A `patches` commit that changes no patch a package applies, and the name of a
        // series that comes to the same patches.
        quiet(|l, _| l.patches.as_mut().unwrap().commit = "1".repeat(40));
        quiet(|l, _| {
            let patches = l.apps[0].patches.as_mut().unwrap();
            patches.series = vec!["renamed".into()];
        });
        quiet(|l, _| l.kernel.as_mut().unwrap().patches = None);
        // The graft's provenance is not fetched.
        quiet(|l, _| {
            let rockchip = l.ffmpeg.as_mut().unwrap().rockchip.as_mut().unwrap();
            rockchip.commit = "1".repeat(40);
        });
        // The sidecar's name follows the lock's.
        quiet(|l, _| {
            l.apps[0]
                .dotnet
                .as_mut()
                .unwrap()
                .nuget
                .manifest
                .insert(0, 'x')
        });
        quiet(|l, _| l.kernel.as_mut().unwrap().commit = "1".repeat(40));
        quiet(|l, _| l.ffmpeg.as_mut().unwrap().revision = 7);
        assert!(moved(KMOD, |_, i| i.device_kmods[0].description.push('x')).is_empty());
    }

    /// A lock is refused when a setting moved since it was written, and when a pin in it
    /// was edited by hand. The refusal lists each package and gives the fix.
    #[test]
    fn a_build_whose_package_inputs_moved_since_the_lock_is_refused() {
        let (mut lock, build) = point(APP);
        record(&mut lock, &build, &[]).unwrap();
        check(&lock, &build, &[]).unwrap();

        let mut config = build.clone();
        config.image.as_mut().unwrap().ffmpeg_nonfree ^= true;
        let err = check(&lock, &config, &[]).unwrap_err().to_string();
        assert!(err.contains("ffmpeg-base"), "{err}");
        assert!(!err.contains("jellyfin"), "{err}");
        assert!(err.contains("boot2deb update"), "{err}");

        let mut edited = lock.clone();
        edited.apps[0].commit = "1".repeat(40);
        let err = check(&edited, &build, &[]).unwrap_err().to_string();
        assert!(err.contains("app:jellyfin"), "{err}");
    }

    /// A local patch counts by its contents and its place in the apply order.
    #[test]
    fn an_edited_or_reordered_local_patch_moves_the_modules_digest() {
        let (mut lock, build) = point(KMOD);
        let tmp = tempfile::tempdir().unwrap();
        let (one, two) = (tmp.path().join("1.patch"), tmp.path().join("2.patch"));
        std::fs::write(&one, "one").unwrap();
        std::fs::write(&two, "two").unwrap();
        let files = |paths: &[&PathBuf]| {
            vec![(
                "aic8800".to_string(),
                paths.iter().map(|p| (*p).clone()).collect::<Vec<_>>(),
            )]
        };
        record(&mut lock, &build, &files(&[&one, &two])).unwrap();
        check(&lock, &build, &files(&[&one, &two])).unwrap();
        assert!(check(&lock, &build, &files(&[&two, &one])).is_err());
        assert!(check(&lock, &build, &files(&[&one])).is_err());
        std::fs::write(&two, "edited").unwrap();
        assert!(check(&lock, &build, &files(&[&one, &two])).is_err());
        std::fs::remove_file(&two).unwrap();
        assert!(matches!(
            check(&lock, &build, &files(&[&one, &two])),
            Err(EngineError::Io { .. })
        ));
    }
}
