//! The checkouts a build reads its patch series from.
//!
//! The kernel and u-boot series are pinned at one commit of the `patches` repo, and each
//! app's series at its own. One checkout is resolved for each commit, since a run must not
//! take one cached checkout's lock twice.

use crate::args::{PatchesSourceArgs, StageArg};
use crate::config::{resolve_patches_source, unclaimed_series, PatchesCheckout, PinnedBuild};
use boot2deb_core::lock::{AppPin, Lock, PatchesPin};
use boot2deb_core::ConfigRoot;
use boot2deb_engine::build::PatchSource;
use boot2deb_engine::EventSink;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Each checkout a build needs, with the commit it was resolved for and whether it is a
/// co-development checkout (`--patches-path`).
pub(super) struct Patches {
    checkouts: Vec<(String, PatchesCheckout, bool)>,
}

impl Patches {
    /// Resolve the checkouts that the series of `pinned` are read from, for a run of
    /// `stage`.
    ///
    /// A stage that applies no series reads and fetches nothing. The kernel's and the
    /// u-boot's series are then checked against the versions the lock pins. Each compile
    /// node checks the same, but only once its tree is cloned.
    ///
    /// # Errors
    ///
    /// A checkout that cannot be found or fetched, and a series that makes no claim about
    /// the version the lock pins.
    pub(super) fn resolve(
        root: &ConfigRoot,
        pinned: &PinnedBuild,
        stage: StageArg,
        source: &PatchesSourceArgs,
        sink: &dyn EventSink,
    ) -> Result<Self> {
        let mut patches = Self {
            checkouts: Vec::new(),
        };
        // The kmod stage is one of them: it may have to make the kernel tree it compiles
        // against, which needs the kernel's series.
        if matches!(stage, StageArg::Rootfs | StageArg::Image) {
            return Ok(patches);
        }
        let lock = &pinned.lock;
        let trees = lock.patches.iter().chain(&lock.uboot_patches);
        for pin in trees.chain(lock.apps.iter().filter_map(|app| app.patches.as_ref())) {
            if patches.checkout(pin).is_some() {
                continue;
            }
            let (checkout, dev) = resolve_patches_source(
                source.patches_path.as_deref(),
                source.patches_url.as_deref(),
                pin,
                root,
                sink,
            )?;
            patches.checkouts.push((pin.commit.clone(), checkout, dev));
        }
        patches.check_claims(&pinned.reference, lock)?;
        Ok(patches)
    }

    /// Refuse a kernel or u-boot series that makes no claim about the version `lock` pins.
    fn check_claims(&self, recipe: &str, lock: &Lock) -> Result<()> {
        // Only a compiled kernel has a series, and its version is what the ranges in the
        // series are compared with. A default for it would select the wrong patches.
        if lock.patches.is_some() && lock.kernel.is_none() {
            return Err(format!(
                "the lock for '{recipe}' pins a patch series but no kernel to apply it to \
                 — re-run `boot2deb update`"
            )
            .into());
        }
        let checkout = |pin: &PatchesPin| self.checkout(pin).map(|(checkout, _)| checkout.path());
        let Some(at) = lock
            .patches
            .as_ref()
            .or(lock.uboot_patches.as_ref())
            .and_then(checkout)
        else {
            return Ok(());
        };
        match unclaimed_series(at, lock)?.first() {
            Some(series) => Err(format!(
                "{series} — this build would apply a series that makes no claim about this \
                 {}. {}",
                series.what(),
                series.remedy(recipe)
            )
            .into()),
            None => Ok(()),
        }
    }

    /// The checkout resolved for `pin`'s commit, and whether it is for co-development.
    fn checkout(&self, pin: &PatchesPin) -> Option<(&PatchesCheckout, bool)> {
        self.checkouts
            .iter()
            .find(|(commit, ..)| *commit == pin.commit)
            .map(|(_, checkout, dev)| (checkout, *dev))
    }

    /// `pin`'s series, narrowed by `version`. `None` where the stage reads no series.
    fn source<'a>(&'a self, pin: &'a PatchesPin, version: &'a str) -> Option<PatchSource<'a>> {
        let (checkout, dev) = self.checkout(pin)?;
        Some(PatchSource {
            root: checkout.path(),
            pin,
            dev,
            version,
        })
    }

    /// The kernel's series, which the userspace trees and FFmpeg take theirs from too.
    pub(super) fn kernel<'a>(&'a self, lock: &'a Lock) -> Option<PatchSource<'a>> {
        self.source(lock.patches.as_ref()?, &lock.kernel.as_ref()?.reference)
    }

    /// The u-boot series.
    pub(super) fn uboot<'a>(&'a self, lock: &'a Lock) -> Option<PatchSource<'a>> {
        self.source(
            lock.uboot_patches.as_ref()?,
            &lock.uboot.as_ref()?.reference,
        )
    }

    /// The series of the app `pin` pins.
    pub(super) fn app<'a>(&'a self, pin: &'a AppPin) -> Option<PatchSource<'a>> {
        self.source(pin.patches.as_ref()?, &pin.reference)
    }
}
