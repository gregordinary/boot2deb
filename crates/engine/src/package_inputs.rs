//! What each package compiled from a git pin is built from, as one digest per pin.
//!
//! A lock records the digest beside the pin's `revision`
//! ([`UserspacePin::inputs_sha256`], [`FfmpegPins::inputs_sha256`],
//! [`KmodPin::inputs_sha256`], [`AppPin::inputs_sha256`]). [`record`] writes them for
//! `update`, whose [`Lock::carry_package_revisions`] then moves a revision on where the
//! digest moved. [`check`] recomputes them for `build`.
//!
//! A digest covers the pin, the lock's other pins that reach the package, and the
//! package's settings in the config tree. Two hosts compute one digest from one lock,
//! because it leaves out what the machine or the command line decides:
//!
//! - The sandbox and toolchain identities, and the job count.
//! - A `--patches-path` checkout.
//! - An optional tree a run asks for with `--userspace`.
//!
//! Pure, apart from reading the modules' local patch files.

use crate::build::{self, app, ffmpeg, userspace};
use crate::error::EngineError;
use boot2deb_core::hex::short;
use boot2deb_core::lock::{
    AppPin, DotnetPins, FfmpegPins, KmodPin, Lock, NugetPin, PatchesPin, UserspacePin,
};
use boot2deb_core::model::{App, AppBuild, KmodFirmware, ResolvedKmod, UserspaceTree};
use boot2deb_core::{ResolvedBuild, ResolvedImage};
use std::path::PathBuf;

/// Named values, in the order a digest covers them.
type Inputs = Vec<(&'static str, String)>;

/// The sha256 of `inputs`, as 64 lowercase hex.
///
/// Each value is written under its name with its length, so no two lists of values
/// digest alike, wherever their text breaks.
pub(crate) fn digest<V: AsRef<str>>(inputs: &[(&str, V)]) -> String {
    let text: String = inputs
        .iter()
        .map(|(name, value)| {
            let value = value.as_ref();
            format!("{name} {} {value}\n", value.len())
        })
        .collect();
    crate::blobs::sha256_hex(text.as_bytes())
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
        if let Some(inputs) = userspace_inputs(lock, &lock.userspace[i], &image.userspace) {
            lock.userspace[i].inputs_sha256 = digest(&inputs);
        }
    }
    if let Some(inputs) = lock.ffmpeg.as_ref().map(|f| ffmpeg_inputs(lock, f, image)) {
        if let Some(pin) = lock.ffmpeg.as_mut() {
            pin.inputs_sha256 = digest(&inputs);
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
        let local = local
            .iter()
            .map(|p| build::file_fingerprint(p))
            .collect::<Result<Vec<_>, _>>()?;
        pin.inputs_sha256 = digest(&kmod_inputs(pin, kmod, &local));
    }
    let suite = suite(lock).to_string();
    for pin in &mut lock.apps {
        if let Some(app) = image.apps.iter().find(|a| a.name == pin.name) {
            pin.inputs_sha256 = digest(&app_inputs(pin, app, &suite));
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
        .filter(|((_, locked), (_, now))| locked != now)
        .map(|((what, locked), (_, now))| {
            format!(
                "what the {what} is built from: lock '{}' vs config tree '{}'",
                short(locked),
                short(now)
            )
        })
        .collect();
    if axes.is_empty() {
        Ok(())
    } else {
        Err(EngineError::LockConfigDrift { axes })
    }
}

/// Every digest of `lock`, each with what it belongs to, in one fixed order.
fn digests(lock: &Lock) -> Vec<(String, &str)> {
    let mut out: Vec<(String, &str)> = Vec::new();
    for pin in &lock.userspace {
        out.push((format!("userspace tree {}", pin.name), &pin.inputs_sha256));
    }
    if let Some(pin) = &lock.ffmpeg {
        out.push(("ffmpeg package".into(), &pin.inputs_sha256));
    }
    for pin in &lock.kmods {
        out.push((format!("module {}", pin.name), &pin.inputs_sha256));
    }
    for pin in &lock.apps {
        out.push((format!("app {}", pin.name), &pin.inputs_sha256));
    }
    out
}

/// The suite the packages are built for, empty for a lock that pins no rootfs.
fn suite(lock: &Lock) -> &str {
    lock.rootfs.as_ref().map_or("", |r| r.suite.as_str())
}

/// Add each of `values` to `inputs` under one name.
fn push_all<V: Into<String>>(
    inputs: &mut Inputs,
    name: &'static str,
    values: impl IntoIterator<Item = V>,
) {
    inputs.extend(values.into_iter().map(|v| (name, v.into())));
}

/// Add a patch series pin to `inputs`, and `version`, which selects the entries that
/// apply.
fn push_patches(inputs: &mut Inputs, pin: Option<&PatchesPin>, version: &str) {
    if let Some(pin) = pin {
        push_all(inputs, "patches.series", &pin.series);
        inputs.push(("patches.commit", pin.commit.clone()));
        inputs.push(("patches.version", version.to_string()));
    }
}

/// The trees a build compiles without being asked: every one that is not
/// [`optional`](UserspaceTree::optional).
fn default_trees(trees: &[UserspaceTree]) -> Vec<UserspaceTree> {
    trees.iter().filter(|t| !t.optional).cloned().collect()
}

/// What the packages of one userspace tree are built from, or `None` where `trees` does
/// not declare it.
fn userspace_inputs(lock: &Lock, pin: &UserspacePin, trees: &[UserspaceTree]) -> Option<Inputs> {
    let tree = trees.iter().find(|t| t.name == pin.name)?;
    // Destructured in full, so a field added to either model is a compile error here
    // until its part in the digest is decided. The same holds in every function below.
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
    let UserspacePin {
        name,
        reference,
        commit,
        // The commit identifies the tree, wherever it was fetched from.
        source: _,
        revision: _,
        inputs_sha256: _,
    } = pin;
    let mut inputs: Inputs = vec![
        ("name", name.clone()),
        ("ref", reference.clone()),
        ("commit", commit.clone()),
        ("suite", suite(lock).to_string()),
        ("relax_cflags", userspace::RELAX_CFLAGS.to_string()),
    ];
    push_all(&mut inputs, "deb", debs);
    push_all(&mut inputs, "targets_filter", targets_filter);
    // The layer is shared by the stage, so it is the one of a run that compiles this
    // tree and the ones no run leaves out.
    let mut layer = default_trees(trees);
    if tree.optional {
        layer.push(tree.clone());
    }
    push_all(&mut inputs, "build_dep", userspace::layer_packages(&layer));
    if *patched {
        push_patches(
            &mut inputs,
            lock.patches.as_ref(),
            build::kernel_series_version(lock),
        );
    }
    Some(inputs)
}

/// What the `ffmpeg-rk` package is built from.
fn ffmpeg_inputs(lock: &Lock, pin: &FfmpegPins, image: &ResolvedImage) -> Inputs {
    let FfmpegPins {
        base,
        // Provenance of the graft patches. The build does not fetch it.
        rockchip: _,
        revision: _,
        inputs_sha256: _,
    } = pin;
    let suite = suite(lock);
    let trees = default_trees(&image.userspace);
    let (nonfree, libs) = (image.ffmpeg_nonfree, &image.ffmpeg_libs);
    let mut inputs: Inputs = vec![
        ("ref", base.reference.clone()),
        ("commit", base.commit.clone()),
        ("suite", suite.to_string()),
    ];
    push_patches(
        &mut inputs,
        lock.patches.as_ref(),
        build::kernel_series_version(lock),
    );
    push_all(
        &mut inputs,
        "configure_flag",
        ffmpeg::configure_flags(&trees, nonfree, libs, suite),
    );
    push_all(
        &mut inputs,
        "build_dep",
        ffmpeg::layer_packages(&trees, nonfree, libs, suite),
    );
    push_all(&mut inputs, "lib_deb", ffmpeg::lib_debs(lock));
    for tree in ffmpeg::linked_userspace(&trees) {
        if let Some(linked) = lock.userspace.iter().find(|p| p.name == tree.name) {
            inputs.push(("linked", linked.inputs_sha256.clone()));
        }
    }
    inputs
}

/// What the module packages and the firmware package of one driver are built from.
/// `local_patches` is the fingerprint of each local patch file, in apply order.
///
/// The kernel is not among them. A module package has the kernel's release in its name,
/// so another kernel is another package.
fn kmod_inputs(pin: &KmodPin, kmod: &ResolvedKmod, local_patches: &[String]) -> Inputs {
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
    } = kmod;
    let KmodPin {
        name: _,
        reference,
        commit,
        source: _,
        revision: _,
        inputs_sha256: _,
    } = pin;
    let mut inputs: Inputs = vec![
        ("name", name.clone()),
        ("ref", reference.clone()),
        ("commit", commit.clone()),
        ("subdir", subdir.clone()),
        ("patch_dir", patch_dir.clone()),
    ];
    push_all(&mut inputs, "repo_patch", repo_patches);
    push_all(&mut inputs, "local_patch", local_patches);
    push_all(&mut inputs, "make_arg", make_args);
    push_all(&mut inputs, "module", modules);
    if let Some(KmodFirmware { subdir, install }) = firmware {
        inputs.push(("firmware.subdir", subdir.clone()));
        inputs.push(("firmware.install", install.clone()));
    }
    inputs
}

/// What an app's package is built from.
fn app_inputs(pin: &AppPin, app: &App, suite: &str) -> Inputs {
    let App {
        deb,
        build,
        // The pin's, below.
        name: _,
        git: _,
        git_ref: _,
        patch_series: _,
        patches_url: _,
        patches_ref: _,
    } = app;
    let AppPin {
        name,
        reference,
        commit,
        patches,
        dotnet,
        source: _,
        revision: _,
        inputs_sha256: _,
    } = pin;
    let mut inputs: Inputs = vec![
        ("name", name.clone()),
        ("ref", reference.clone()),
        ("commit", commit.clone()),
        ("suite", suite.to_string()),
        ("deb", deb.clone()),
    ];
    push_patches(&mut inputs, patches.as_ref(), reference);
    let AppBuild::DotnetDeb(build) = build;
    inputs.push(("source_dir", build.source_dir.clone()));
    inputs.push(("project", build.project.clone()));
    push_all(
        &mut inputs,
        "build_dep",
        app::layer_packages().iter().copied(),
    );
    inputs.push((
        "msbuild_targets",
        crate::blobs::sha256_hex(app::REPRODUCIBLE_TARGETS.as_bytes()),
    ));
    if let Some(DotnetPins {
        packaging,
        sdk,
        nuget:
            NugetPin {
                // The sidecar's name, which follows the lock's.
                manifest: _,
                manifest_sha256,
            },
    }) = dotnet
    {
        inputs.push(("packaging.commit", packaging.commit.clone()));
        inputs.push(("sdk.version", sdk.version.clone()));
        for (arch, sha512) in &sdk.sha512 {
            inputs.push(("sdk.sha512", format!("{arch} {sha512}")));
        }
        inputs.push(("nuget", manifest_sha256.clone()));
    }
    inputs
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::repo_root;
    use boot2deb_core::{resolve_recipe, Overrides};

    /// The recipe with an app that has a patch series beside every other kind of pin
    /// but a module.
    const APP: &str =
        "turing-rk1/forky+media-accel-rockchip+jellyfin+jellyfin-v4l2request+vulkan+avs-decode";
    /// The recipe with a module that has a firmware package and local patches.
    const KMOD: &str = "h96-max-m9/media-accel";

    fn point(recipe: &str) -> (Lock, ResolvedBuild) {
        let root = repo_root();
        (
            root.lock(&boot2deb_core::BuildPoint::parse(recipe).unwrap())
                .unwrap(),
            resolve_recipe(&root, recipe, &Overrides::default()).unwrap(),
        )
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
            .filter(|(a, b)| a.1 != b.1)
            .map(|(a, _)| a.0)
            .collect()
    }

    fn tree<'a>(image: &'a mut ResolvedImage, name: &str) -> &'a mut UserspaceTree {
        image.userspace.iter_mut().find(|t| t.name == name).unwrap()
    }

    const MPP: &str = "userspace tree mpp";
    const RGA: &str = "userspace tree librga";
    const MALI: &str = "userspace tree libmali";
    const FFMPEG: &str = "ffmpeg package";
    const AIC: &str = "module aic8800";
    const JELLYFIN: &str = "app jellyfin";

    #[test]
    fn a_digest_separates_values_that_join_alike() {
        let one = digest(&[("a", "x\nb 1 y")]);
        assert_ne!(one, digest(&[("a", "x"), ("b", "y")]));
        assert_ne!(digest(&[("a", "x")]), digest(&[("b", "x")]));
        assert_eq!(one.len(), 64);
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
        // The kernel's patch series contains the MPP and FFmpeg patches too.
        assert_eq!(
            moved(APP, |l, _| l.patches.as_mut().unwrap().commit = other()),
            [MPP, FFMPEG]
        );
        assert_eq!(
            moved(APP, |l, _| l.apps[0].patches.as_mut().unwrap().commit =
                other()),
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
        assert!(err.contains("ffmpeg package"), "{err}");
        assert!(!err.contains("jellyfin"), "{err}");
        assert!(err.contains("boot2deb update"), "{err}");

        let mut edited = lock.clone();
        edited.apps[0].commit = "1".repeat(40);
        let err = check(&edited, &build, &[]).unwrap_err().to_string();
        assert!(err.contains("app jellyfin"), "{err}");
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
