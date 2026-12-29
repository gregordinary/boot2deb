//! The checkout a build reads its patch series from.
//!
//! A lock pins one commit of the `patches` repository, and every source that applies a
//! series reads it from there. Which series each gets, and at which version, is the lock's
//! to say.

use crate::args::{PatchesSourceArgs, StageArg};
use crate::config::{resolve_patches_source, unclaimed_series, PatchesCheckout, PinnedBuild};
use boot2deb_core::ConfigRoot;
use boot2deb_engine::build::PatchCheckout;
use boot2deb_engine::EventSink;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// The checkout a build needs, and whether it is a co-development one (`--patches-path`).
/// Empty for a run that applies no series.
pub(super) struct Patches(Option<(PatchesCheckout, bool)>);

impl Patches {
    /// Resolve the checkout that the series of `pinned` are read from, for a run of
    /// `stage`.
    ///
    /// A stage that applies no series reads and fetches nothing. The series are then
    /// checked against the versions the lock pins. Each compile node checks the same, but
    /// only once its tree is cloned.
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
        // The kmod stage applies them too: it may have to make the kernel tree it compiles
        // against, which needs the kernel's series.
        let applies = !matches!(stage, StageArg::Rootfs | StageArg::Image);
        let Some(pin) = pinned.lock.patches.as_ref().filter(|_| applies) else {
            return Ok(Self(None));
        };
        let (checkout, dev) = resolve_patches_source(
            source.patches_path.as_deref(),
            source.patches_url.as_deref(),
            pin,
            root,
            sink,
        )?;
        if let Some(series) = unclaimed_series(checkout.path(), &pinned.lock)?.first() {
            return Err(format!(
                "{series} — this build would apply a series that makes no claim about this \
                 {}. {}",
                series.what(),
                series.remedy(&pinned.reference)
            )
            .into());
        }
        Ok(Self(Some((checkout, dev))))
    }

    /// The checkout as every stage takes it.
    pub(super) fn checkout(&self) -> Option<PatchCheckout<'_>> {
        self.0.as_ref().map(|(checkout, dev)| PatchCheckout {
            root: checkout.path(),
            dev: *dev,
        })
    }
}
