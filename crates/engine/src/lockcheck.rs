//! Whether a lock still describes the build its recipe resolves to.
//!
//! `update` writes a lock from the config tree as it was then. A change to the tree since
//! can leave the lock pinning one build and the recipe describing another. A command that
//! acts on both asks [`check_lock`] first. The parts of the question are elsewhere: the
//! axes and the digests in [`pins`], and the packages in [`package_inputs`].
//!
//! Reads the kernel's configuration files and writes nothing.

use crate::build::{kernel, uboot};
use crate::error::EngineError;
use crate::{package_inputs, pins};
use boot2deb_core::assets::BuildAssets;
use boot2deb_core::lock::Lock;
use boot2deb_core::ResolvedBuild;

/// Refuse a lock that the config tree has moved away from since `update` wrote it.
///
/// Every command that says what a build of the lock does asks this first, so each gives
/// the answer `build` gives. Four checks, for the four ways a lock goes stale:
///
/// - The axes a resolve decides, such as the kernel, the patch series and the suite.
/// - The kernel's configuration inputs. They live in the config tree rather than in a pin,
///   so they are compared by digest. A changed fragment under the same revision would
///   build a kernel apt could not tell from the one the lock pins.
/// - The u-boot package's, for the same reason: its defconfig, its offsets and the board
///   description.
/// - What each userspace, FFmpeg, module and app package is built from, by a digest over
///   its pins and its settings ([`package_inputs`]).
pub fn check_lock(
    lock: &Lock,
    build: &ResolvedBuild,
    assets: &BuildAssets,
) -> Result<(), EngineError> {
    check_lock_for_dtb(lock, build)?;
    pins::check_kernel_config(lock, kernel_config_sha256(build, assets)?.as_deref())?;
    pins::check_uboot_config(lock, uboot::config_digest(build).as_deref())?;
    package_inputs::check(lock, build, &assets.kmod_local_patches)
}

/// The part of [`check_lock`] that a build of the board's DTB alone needs. It covers the axes
/// a resolve decides, which select the source tree the DTB is compiled in.
///
/// The kernel's configuration digest covers the board's device-tree sources. Editing one
/// and compiling it is what that build is for, and it makes no package whose version the
/// lock would have to move on.
pub fn check_lock_for_dtb(lock: &Lock, build: &ResolvedBuild) -> Result<(), EngineError> {
    pins::check_lock_consistency(lock, build)
}

/// The digest of a compiled kernel's configuration inputs, as the lock records it in
/// [`KernelPin::config_sha256`](boot2deb_core::lock::KernelPin::config_sha256).
///
/// The inputs are the base defconfig, each fragment and each board device-tree source, read
/// from the files the build itself uses. `None` for a build that compiles no kernel.
///
/// `update` records it and `build` compares against it, so both read it through here.
pub fn kernel_config_sha256(
    build: &ResolvedBuild,
    assets: &BuildAssets,
) -> Result<Option<String>, EngineError> {
    kernel::config_digest(build, &assets.fragments, &assets.device_dts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::repo_root;
    use boot2deb_core::model::Overrides;
    use boot2deb_core::{resolve_recipe, BuildPoint};

    /// Every committed lock is current, and one that any of the four checks covers is
    /// refused once that part of it moves. `build` refuses a stale lock, so a fragment, a
    /// board description or a package setting edited without re-running `update` fails
    /// here, in the change that made it.
    #[test]
    fn every_committed_lock_describes_what_its_recipe_builds() {
        let root = repo_root();
        let (mut kernels, mut uboots, mut packages) = (0, 0, 0);
        let points = root.list_locks().unwrap();
        for point in &points {
            let lock = root.lock(&BuildPoint::parse(point).unwrap()).unwrap();
            let build = resolve_recipe(&root, point, &Overrides::default())
                .unwrap_or_else(|e| panic!("{point}: {e}"));
            let assets = BuildAssets::resolve(&root, &build).unwrap();
            check_lock(&lock, &build, &assets)
                .unwrap_or_else(|e| panic!("{point}: {e}; run `boot2deb update {point}`"));

            let refused = |stale: &Lock| check_lock(stale, &build, &assets).is_err();
            let moved = "0".repeat(64);
            let mut stale = lock.clone();
            if let Some(pin) = &mut stale.kernel {
                pin.config_sha256 = moved.clone();
                assert!(refused(&stale), "{point}: the kernel's configuration");
                check_lock_for_dtb(&stale, &build)
                    .unwrap_or_else(|e| panic!("{point}: an edited device tree: {e}"));
                kernels += 1;
            }
            let mut stale = lock.clone();
            if let Some(pin) = &mut stale.uboot {
                pin.config_sha256 = moved.clone();
                assert!(refused(&stale), "{point}: u-boot's configuration");
                assert!(
                    lock.uboot_deb_version().is_some(),
                    "{point}: the lock names no BL31 to version its u-boot package by"
                );
                uboots += 1;
            }
            for i in 0..lock.kmods.len() {
                let mut stale = lock.clone();
                stale.kmods[i].inputs_sha256 = moved.clone();
                assert!(refused(&stale), "{point}: a module's settings");
            }
            packages += lock.userspace.len()
                + lock.ffmpeg.iter().count()
                + lock.kmods.len()
                + lock.apps.len();
        }
        assert!(
            points.len() > 20 && kernels > 10 && uboots > 10 && packages > 20,
            "too few locks were found to check: {} points, {kernels} kernels, {uboots} \
             u-boots, {packages} packages",
            points.len()
        );
    }
}
