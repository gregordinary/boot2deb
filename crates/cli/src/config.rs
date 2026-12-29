//! Helpers over the [`ConfigRoot`] shared by several commands:
//!
//! - The root's own structural check.
//! - Target resolution.
//! - The early config preflight.
//! - The durable cache locations.
//! - The patches-checkout resolution.
//!
//! Everything here reads config. The side effects belong to the commands that call it.

use crate::fsutil::normalize;
use crate::render::{advise, warn};
use boot2deb_core::assets::{self, BuildAssets};
use boot2deb_core::lock::Lock;
use boot2deb_core::model::{Overrides, ResolvedBuild};
use boot2deb_core::pins::PinKind;
use boot2deb_core::pins::SourcePin;
use boot2deb_core::{
    resolve_device, resolve_recipe, BuildPoint, ConfigError, ConfigRoot, RangeMatch, SeriesSet,
};
use boot2deb_engine::event::Step;
use boot2deb_engine::git::PinnedTree;
use boot2deb_engine::image::ImageIdentity;
use boot2deb_engine::rootfs;
use boot2deb_engine::srcfetch::CachedTree;
use boot2deb_engine::{image, srcfetch, EngineError, EventSink};
use std::path::{Path, PathBuf};

/// Every lookup here fails with a message for the operator, not a type the caller
/// matches on — a missing fragment or an unvendored keyring is a config mistake to
/// print, not a variant to branch on. Shadows the prelude `Result`; [`resolve`], which
/// returns a [`ConfigError`] callers do inspect, writes out
/// `std::result::Result`.
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Structural check that the primary `--root` points at a boot2deb config tree —
/// `base.toml` plus a `devices/` directory — run before any command dispatches
/// against it. Only the primary root is checked: overlays are partial by design
/// (a single retuned layer file is a valid overlay). The message shows the
/// absolutized path, since the offending value is usually the implicit default
/// `.` and "`.` not found" names nothing.
pub(crate) fn ensure_config_root(root: &ConfigRoot) -> Result<()> {
    let primary = root.path();
    if primary.join("base.toml").is_file() && primary.join("devices").is_dir() {
        return Ok(());
    }
    Err(format!(
        "{} does not look like a boot2deb config root (no base.toml + devices/) — \
         run from the boot2deb repo root or pass --root <dir>",
        primary.display()
    )
    .into())
}

/// Fold a positional recipe argument and any `--feature` flags into one
/// [`BuildPoint`], whose [reference](BuildPoint::reference) is in every path the
/// build derives.
///
/// The two spellings are equivalent — `build turing-rk1/forky --feature jellyfin` and
/// `build turing-rk1/forky+jellyfin` are the same point — so the flag form is sugar
/// over the reference, not a second mechanism. Giving *both* is rejected rather than
/// merged: the two lists would have to be concatenated in some order, and feature
/// order changes the build, so there is no answer that is obviously what was meant.
pub(crate) fn build_point(reference: &str, features: Vec<String>) -> Result<BuildPoint> {
    if features.is_empty() {
        return Ok(BuildPoint::parse(reference)?);
    }
    let point = BuildPoint::parse(reference)?;
    if point.is_variant() {
        return Err(format!(
            "'{reference}' already selects features ({}), so --feature has nothing \
             unambiguous to add — put the whole selection in one place, either in the \
             reference or in --feature flags",
            point.features().join(", ")
        )
        .into());
    }
    Ok(BuildPoint::new(point.recipe(), features)?)
}

/// What a command does about a lock that the config tree has moved away from since
/// `update` wrote it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Staleness {
    /// Refuse it, with the error `build` gives. For every command that says what a build
    /// of the lock does, judges what one made, or provisions a root from it. A build of
    /// that lock would not run, so there is nothing to say about it.
    Enforce,
    /// Say how it is stale, and continue. For the two gates of a change in progress,
    /// `verify-patches` and `verify-config`. Both read a series or a fragment from the
    /// working tree so that an edit can be tested before it is pinned. The edit is what
    /// makes the lock stale. Refusing it would ask for the `update` that the gate has to
    /// come before.
    Warn,
    /// Read it as it is. For a command whose subject is the lock itself: a survey of what
    /// has moved, or the first read of a command that checks later.
    Skip,
}

/// A build point with everything its lock and its config say about it, read together.
///
/// The one preamble of every command that acts on a lock. Each command states its
/// [`Staleness`] policy when it loads one.
#[derive(Debug)]
pub(crate) struct PinnedBuild {
    /// The point: a recipe and the features that select a variant of it.
    pub(crate) point: BuildPoint,
    /// The point's reference (`turing-rk1/forky+jellyfin`), which is in every path the
    /// build derives.
    pub(crate) reference: String,
    /// What the name of each of the point's artifacts starts with.
    pub(crate) stem: String,
    /// The point as the config tree resolves it now.
    pub(crate) build: ResolvedBuild,
    /// Its lock.
    pub(crate) lock: Lock,
    /// The lowercase-hex sha256 of the lock file, from the same read as [`lock`](Self::lock).
    /// The artifact inventory binds each stage's files to it.
    pub(crate) lock_sha256: String,
}

impl PinnedBuild {
    /// Read `point`'s lock and resolve the point under `overrides`.
    ///
    /// # Errors
    ///
    /// A point with no lock, naming the `update` line that writes a variant's; one that
    /// does not resolve; and under [`Staleness::Enforce`] a lock the config has moved
    /// away from.
    pub(crate) fn load(
        root: &ConfigRoot,
        point: BuildPoint,
        overrides: &Overrides,
        staleness: Staleness,
    ) -> Result<Self> {
        let read = read_lock_of(root, &point)?;
        Self::of_lock(root, point, read, overrides, staleness)
    }

    /// [`load`](Self::load) with a lock that the caller has read, and its digest. For a
    /// sweep over every lock *file*, where one root's lock can hide another's of the same
    /// point.
    pub(crate) fn of_lock(
        root: &ConfigRoot,
        point: BuildPoint,
        (lock, lock_sha256): (Lock, String),
        overrides: &Overrides,
        staleness: Staleness,
    ) -> Result<Self> {
        let reference = point.reference();
        let pinned = Self {
            stem: point.artifact_stem(),
            build: resolve_recipe(root, reference.as_str(), overrides)?,
            reference,
            point,
            lock,
            lock_sha256,
        };
        if staleness == Staleness::Skip {
            return Ok(pinned);
        }
        let current = pinned.check(&BuildAssets::resolve(root, &pinned.build)?);
        match (current, staleness) {
            (Err(why), Staleness::Warn) => warn(why),
            (current, _) => current?,
        }
        Ok(pinned)
    }

    /// Read the lock again, for a command that waited for another one since it loaded this.
    /// The result has not been [checked](Self::check).
    pub(crate) fn reread_lock(&mut self, root: &ConfigRoot) -> Result<()> {
        (self.lock, self.lock_sha256) = read_lock_of(root, &self.point)?;
        Ok(())
    }

    /// Refuse a lock that the config has moved away from. `assets` are this build's.
    pub(crate) fn check(&self, assets: &BuildAssets) -> Result<()> {
        Ok(boot2deb_engine::lockcheck::check_lock(
            &self.lock,
            &self.build,
            assets,
        )?)
    }

    /// The identifiers a build of this point gives its disk and its filesystems, which are
    /// the same on every build of it.
    pub(crate) fn identity(&self) -> ImageIdentity {
        ImageIdentity::derive(&self.reference, &self.build.device)
    }

    /// The userspace trees a build of this point compiles when it is given `asked`
    /// ([`enabled_userspace`]).
    pub(crate) fn userspace(
        &self,
        asked: &[String],
    ) -> Result<Vec<boot2deb_core::model::UserspaceTree>> {
        let declared = self
            .build
            .image
            .as_ref()
            .map(|i| i.userspace.as_slice())
            .unwrap_or(&[]);
        enabled_userspace(declared, asked)
    }
}

/// The lowercase-hex sha256 of a lock file whose text is `text`: the generation every
/// entry of the point's artifact inventory is bound to.
pub(crate) fn lock_digest(text: &str) -> String {
    boot2deb_engine::blobs::sha256_hex(text.as_bytes())
}

/// `point`'s lock and its digest, from one read of the file.
fn read_lock_of(root: &ConfigRoot, point: &BuildPoint) -> Result<(Lock, String)> {
    let reference = point.reference();
    match root.lock_with_text(point) {
        Ok((lock, text)) => Ok((lock, lock_digest(&text))),
        // A variant whose lock was never written is the one likely mistake here, and the
        // generic "lock not found" would leave the operator guessing that `update` takes
        // the same flags. Name the line to run.
        Err(ConfigError::NotFound { .. }) if point.is_variant() => Err(format!(
            "no lock for '{reference}' — this feature selection has not been pinned yet. \
             Run:\n    boot2deb update {} {}",
            point.recipe(),
            point
                .features()
                .iter()
                .map(|f| format!("--feature {f}"))
                .collect::<Vec<_>>()
                .join(" ")
        )
        .into()),
        Err(e) => Err(e.into()),
    }
}

/// Resolve `target` as a recipe if one exists or it is a nested `<device>/<leaf>`
/// reference, else as a device.
pub(crate) fn resolve(
    root: &ConfigRoot,
    target: &str,
    overrides: Overrides,
) -> std::result::Result<ResolvedBuild, boot2deb_core::ConfigError> {
    let is_recipe = root.list_recipes()?.iter().any(|n| n == target);
    // A `/` is unambiguously a recipe reference — devices are flat — so route a
    // slashed target to recipe resolution even when it matches no recipe: a "recipe not
    // found" error reads better than device validation rejecting the separator.
    if is_recipe || target.contains('/') {
        // A bare name that is both a recipe and a device resolves as the recipe;
        // surface the ambiguity rather than silently preferring one. A slashed target
        // can never be a device, so this only fires for a bare recipe.
        if is_recipe && root.list("devices")?.iter().any(|n| n == target) {
            advise(format!(
                "'{target}' is both a recipe and a device — resolving as the recipe"
            ));
        }
        resolve_recipe(root, target, &overrides)
    } else {
        resolve_device(root, target, &overrides)
    }
}

/// Validate the resolved build's cheap, local config invariants, and return the files it
/// reads from the config tree.
///
/// Checked here: the whole image geometry (offset ordering, alignment, GPT/rootfs fit —
/// via the engine), that every file a layer names exists along the config path
/// ([`BuildAssets::resolve`]), and that every apt source's vendored keyring contains only
/// the keys its fingerprint manifest lists.
///
/// Run by `resolve` (the documented first coherence gate), `update` (so a malformed
/// axis fails before the lock is committed), and `build` (so it fails before any
/// stage compiles) — a bad `rootfs_offset`, a typo'd fragment name, or a missing
/// keyring surfaces at resolution rather than deep in the build, the same
/// fail-early discipline as the device/kernel/suite checks.
pub(crate) fn preflight_config(root: &ConfigRoot, build: &ResolvedBuild) -> Result<BuildAssets> {
    image::validate_geometry(build)?;
    let assets = BuildAssets::resolve(root, build)?;
    // A repository is verified against its keyring during the rootfs solve, so the key is
    // checked against the fingerprints a human vetted: a swapped file cannot quietly
    // become a trust anchor.
    for keyring in &assets.apt_keyrings {
        boot2deb_engine::keyring::verify(keyring)?;
    }
    Ok(assets)
}

/// Pair each of an image's apt sources with its keyring from `assets`, for the solve that
/// verifies the source against it.
pub(crate) fn apt_repos<'a>(
    image: &'a boot2deb_core::ResolvedImage,
    assets: &BuildAssets,
) -> Vec<rootfs::AptRepo<'a>> {
    image
        .apt_sources
        .iter()
        .zip(&assets.apt_keyrings)
        .map(|(source, keyring)| rootfs::AptRepo {
            source,
            keyring: keyring.clone(),
        })
        .collect()
}

/// The userspace trees a build actually compiles: every tree the SoC declares, less the
/// [`optional`](boot2deb_core::model::UserspaceTree::optional) ones this run did not name
/// with `--userspace`.
///
/// The narrowing is here rather than in resolution because it is a *build-time* choice:
/// the lock pins every tree the part has, and a run decides which of the optional ones
/// to spend the minutes on. Every consumer of the set — the userspace stage's layer, the
/// ffmpeg key, `why-rebuild`'s prediction, `shell`'s root — has to agree on it, which is
/// why they all call this rather than filtering their own way.
///
/// An `--userspace` naming a tree the SoC does not declare is an error rather than a
/// silent no-op: it is the same mistake `--kmod-src` on an undeclared module is, and
/// left unreported it would compile nothing and say nothing.
pub(crate) fn enabled_userspace(
    trees: &[boot2deb_core::model::UserspaceTree],
    asked: &[String],
) -> Result<Vec<boot2deb_core::model::UserspaceTree>> {
    if let Some(name) = asked.iter().find(|n| !trees.iter().any(|t| &&t.name == n)) {
        let declared: Vec<&str> = trees
            .iter()
            .filter(|t| t.optional)
            .map(|t| t.name.as_str())
            .collect();
        return Err(format!(
            "--userspace names '{name}', which this SoC does not declare. Optional trees: {}",
            if declared.is_empty() {
                "none".to_string()
            } else {
                declared.join(", ")
            }
        )
        .into());
    }
    Ok(trees
        .iter()
        .filter(|t| !t.optional || asked.iter().any(|n| n == &t.name))
        .cloned()
        .collect())
}

/// Make every config lookup a `build` of `reference` makes, discarding the results.
///
/// Run between [`ConfigRoot::record_probes`] and [`ConfigRoot::take_probes`], this is
/// what yields the files and directories that build reads from the config tree, and so
/// what `affected` compares a change against. The assets come from the same
/// [`preflight_config`] that `build` compiles from. The rest is what a build reads beside
/// them: the lock and the files it names, and the archive keyrings.
///
/// # Errors
///
/// A point whose lock or resolution fails, or whose assets are missing. A build of it
/// would fail the same way, so it has no inputs to report.
pub(crate) fn build_inputs(root: &ConfigRoot, reference: &str) -> Result<()> {
    let PinnedBuild {
        point, build, lock, ..
    } = PinnedBuild::load(
        root,
        BuildPoint::parse(reference)?,
        &Overrides::default(),
        Staleness::Skip,
    )?;
    preflight_config(root, &build)?;
    // The committed solved manifest is read only where the lock pins its digest: then a
    // build verifies the file against the pin before anything runs.
    let rootfs = lock.rootfs.as_ref();
    if rootfs.is_some_and(|r| r.manifest_sha256.is_some()) {
        root.manifest_path(&point)?;
    }
    for app in &lock.apps {
        if let Some(dotnet) = &app.dotnet {
            root.lock_sibling(&point, &dotnet.nuget.manifest)?;
        }
    }
    // Every root a build provisions verifies the archive against the distro's keyring,
    // a bootloader-only build's cross and packaging roots included, and those two
    // against the host distribution's where it is another.
    for distro in [&build.distro, &build.host_distro] {
        assets::archive_keyring(root, &distro.keyring, false)?;
    }
    // The rootfs stage installs these, which a bootloader-only build never does.
    if build.produces_image() {
        for path in lock.extra_debs.iter().filter_map(|deb| deb.path.as_ref()) {
            root.find_asset(path);
        }
    }
    Ok(())
}

/// The config root's durable cache tree (`<root>/cache`), parent of every store
/// below. Root-scoped and shared across recipes, so it is untouched by a `clean` of
/// one recipe's work dir; `clean --all-caches` names this directory.
///
/// Always absolute: a store path is handed to sandboxes that chdir elsewhere, and is
/// printed in `clean`'s removal report.
pub(crate) fn cache_dir(root: &ConfigRoot) -> PathBuf {
    root.path().join("cache")
}

/// The base roots every build compiles over (`<root>/cache/sandbox`), one for each
/// package set, architecture and archive ([`boot2deb_engine::sandbox::BaseRoot`]).
/// `clean --sandbox` prunes them to the ones a lock's build asks for.
pub(crate) fn base_roots_dir(root: &ConfigRoot) -> PathBuf {
    cache_dir(root).join("sandbox")
}

/// The `.deb`s every provisioner downloads (`<root>/cache/provisioner-debs`), for a base
/// root, a layer over one, an image's root filesystem and the fixture `try` boots
/// ([`boot2deb_engine::sandbox::PackageCache`]). `clean --packages` removes it.
pub(crate) fn package_cache(root: &ConfigRoot) -> PathBuf {
    cache_dir(root).join("provisioner-debs")
}

/// The durable Tier-2 artifact store (`<root>/cache/artifacts`): completed node
/// outputs keyed by node signature, written and read by `build` and consulted by
/// `why-rebuild`. Shared across recipes — it is what makes a revalidation build cheap.
pub(crate) fn artifact_cache(root: &ConfigRoot) -> PathBuf {
    cache_dir(root).join("artifacts")
}

/// The machine's cache of git sources (`<root>/cache/sources`), one repository per
/// pinned commit ([`boot2deb_engine::srcfetch`]). A build copies the trees it compiles
/// from here, and the verify gates patch the trees in it. It outlives every recipe work
/// dir and is shared by every recipe. `clean --sources` prunes it to the commits the
/// locks still pin, and `clean --all-caches` takes it entire.
pub(crate) fn sources_cache(root: &ConfigRoot) -> PathBuf {
    cache_dir(root).join("sources")
}

/// The commit-addressed cache of fetched firmware blobs (`<root>/cache/blobs`): the
/// rkbin files and the GPU firmware, filled by
/// [`boot2deb_engine::blobrepo::ensure_files`]. Keyed on the lock's `[blobs]` or
/// `[gpu_firmware]` commit, so `clean --sources` sweeps it by the same liveness
/// rule as [`sources_cache`].
pub(crate) fn blob_cache(root: &ConfigRoot) -> PathBuf {
    cache_dir(root).join("blobs")
}

/// The commit-addressed cache of auto-fetched `patches` checkouts
/// (`<root>/cache/patches`), filled by [`resolve_patches_source`] when no local
/// checkout is co-located. Keyed on the lock's `[patches] commit`, so it is swept by
/// the same liveness rule as [`sources_cache`].
pub(crate) fn patches_cache(root: &ConfigRoot) -> PathBuf {
    cache_dir(root).join("patches")
}

/// `verify-config`'s scratch tree (`<root>/cache/kconfig`), one work dir per recipe
/// slug. Pure scratch — each contains the layer over the cross root and an out-of-tree
/// kbuild output dir, both re-created on the next run — which is why `clean --kconfig`
/// removes the whole tree rather than pruning within it.
///
/// Under the config root's cache and deliberately **not** under `TMPDIR`: the config
/// builds run inside a cage that mounts its own `/tmp`, so a scratch dir in the host's
/// temp dir is shadowed by that tmpfs and everything kbuild writes there is discarded.
pub(crate) fn kconfig_cache(root: &ConfigRoot) -> PathBuf {
    cache_dir(root).join("kconfig")
}

/// The tree of `pin` for a verify gate to patch, from the [source cache](sources_cache),
/// wrapping [`srcfetch::ensure_tree`] in a build step so the fetch streams.
/// Shared by the two gates that materialize a tree they were not handed:
/// `verify-patches` and `verify-config`. The caller has the tree to itself while it keeps
/// the returned value, and must not ask for the same commit again until it drops it.
pub(crate) fn fetch_verify_tree(
    pin: &PinnedTree,
    root: &ConfigRoot,
    sink: &dyn EventSink,
) -> Result<CachedTree> {
    let step = Step::start(sink, "fetch-source");
    let tree = srcfetch::ensure_tree(pin, &sources_cache(root), &step)?;
    step.finish();
    Ok(tree)
}

/// The content-addressed store for pre-built `extra_debs`: a durable
/// build-host cache under the config root, shared by `update` (which fills it) and
/// `build` (which reads it). It sits outside any recipe work dir, so cleaning one leaves
/// it intact — the build no longer depends on the source staying put. `clean
/// --all-caches` is the only selector that removes it.
pub(crate) fn extra_debs_store(root: &ConfigRoot) -> PathBuf {
    cache_dir(root).join("extra-debs")
}

/// The default `patches` repo checkout: the config root's sibling `patches/`
/// directory, the side-by-side layout the two repos are developed in.
///
/// Anchored to `--root` rather than the process CWD, because which checkout is
/// "co-located" is a property of where the config tree lives. The divergence this
/// prevents is silent in the case where silence matters most: when the default misses,
/// `build` does not fail — it takes a *different* series source (auto-fetch at the
/// pinned commit), so a run with `--root` from elsewhere would read patches the
/// operator did not stage.
///
/// Normalized, since the value is shown in `update`'s and `patch import`'s
/// missing-checkout errors and in the latter's next-step hints.
pub(crate) fn default_patches_checkout(root: &ConfigRoot) -> PathBuf {
    normalize(root.path().join("../patches"))
}

/// A `patches` checkout to read a series from.
///
/// Keep the value for as long as the series is read. One from the shared cache holds that
/// entry's lock, so no other run replaces the checkout meanwhile.
#[derive(Debug)]
pub(crate) enum PatchesCheckout {
    /// A working checkout of the operator's, used as it stands.
    Local(PathBuf),
    /// The pinned commit, fetched into the cache.
    Cached(CachedTree),
}

impl PatchesCheckout {
    /// The checkout's directory.
    pub(crate) fn path(&self) -> &Path {
        match self {
            PatchesCheckout::Local(path) => path,
            PatchesCheckout::Cached(tree) => tree.path(),
        }
    }
}

/// Resolve the patches source for a build, returning the checkout and
/// whether it is a co-development checkout (patches that differ from the lock's are then a
/// warning rather than a hard error). Precedence:
///
/// 1. An explicit `--patches-path <dir>` — co-development from a working checkout.
/// 2. The [default sibling checkout](default_patches_checkout) if it is a git
///    checkout — a build refuses it where the patches it applies are not the lock's.
/// 3. Auto-fetch the series at the lock's `patches.commit` from `--patches-url`,
///    else from the pin's own [`source`], into a durable commit-addressed cache
///    (`<root>/cache/patches/<commit>`), so a build with no local checkout resolves
///    automatically (the North-Star "selecting a device auto-fetches the right
///    patches"). With no URL available this is a hard [`EngineError::PatchesNoSource`]
///    naming the pinned commit — patches are never silently skipped.
///
/// The URL comes from the *pin*, not from the current config, for two reasons.
/// The commit is the lock's, so the repo must be too: re-pointing a kernel's
/// `patches_url` after a lock was written would otherwise fetch the pinned commit
/// from a different repo. And the pin is the only source every lock has — a
/// `deliverable = "uboot"` recipe resolves no kernel at all
/// ([`resolve_device`]), so a config-derived kernel URL leaves it with nothing to
/// fetch from.
///
/// [`source`]: boot2deb_core::lock::GitPin::source
pub(crate) fn resolve_patches_source(
    patches_path: Option<&Path>,
    patches_url: Option<&str>,
    pin: &boot2deb_core::lock::GitPin,
    root: &ConfigRoot,
    sink: &dyn EventSink,
) -> Result<(PatchesCheckout, bool)> {
    if let Some(path) = patches_path {
        return Ok((PatchesCheckout::Local(path.to_path_buf()), true));
    }
    let default_local = default_patches_checkout(root);
    if default_local.join(".git").exists() {
        return Ok((PatchesCheckout::Local(default_local), false));
    }
    let url = patches_url
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .or_else(|| Some(pin.source.trim()).filter(|s| !s.is_empty()))
        .ok_or_else(|| EngineError::PatchesNoSource {
            commit: pin.commit.clone(),
        })?;
    let cache_root = patches_cache(root);
    let step = Step::start(sink, "patches");
    let dir = srcfetch::fetch_series(url, &pin.commit, &cache_root, &step)?;
    step.finish();
    Ok((PatchesCheckout::Cached(dir), false))
}

/// A series that a lock applies to a version the series makes no claim about.
///
/// It displays as the finding itself. The caller adds what follows from it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Unclaimed {
    /// The source the series is applied to.
    kind: PinKind,
    /// The series.
    series: String,
    /// The range of versions it claims.
    declared: String,
    /// The version that the lock pins.
    version: String,
}

impl Unclaimed {
    /// What the version is of.
    pub(crate) fn what(&self) -> String {
        self.kind.label()
    }

    /// How to find out whether the patches apply, and what to change then. It needs no
    /// re-pin of `recipe`.
    pub(crate) fn remedy(&self, recipe: &str) -> String {
        let (candidate, claim) = match self.kind {
            PinKind::Uboot => (String::new(), "applies_to_uboot"),
            PinKind::App(_) => (String::new(), "applies_to_app"),
            _ => (
                format!(" --kernel {} --kernel-path <checkout>", self.version),
                "applies_to_kernel",
            ),
        };
        format!(
            "Verify it first, which needs no re-pin:\n    boot2deb verify-patches \
             {recipe}{candidate} --keep-going\n  then widen {claim} in the series if it comes \
             back clean, or retire the patches it names."
        )
    }
}

impl std::fmt::Display for Unclaimed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} {} is outside series '{}' (declared {})",
            self.what(),
            self.version,
            self.series,
            self.declared
        )
    }
}

/// The series that `lock` applies to a version they make no claim about, read from the
/// `patches` checkout at `patches_root`. They are in the order of the lock's sources.
///
/// Each source is asked about its own version. FFmpeg and the userspace trees take the
/// kernel's series at the kernel's version, so the kernel's answer is theirs.
///
/// `update` reports them, and `build` refuses the first of them.
pub(crate) fn unclaimed_series(patches_root: &Path, lock: &Lock) -> Result<Vec<Unclaimed>> {
    let mut unclaimed = Vec::new();
    for pin in lock.source_pins() {
        if pin.kind.patched_with() != &pin.kind {
            continue;
        }
        // One range covers every scope of a source, so the first answers for all.
        let scope = pin.kind.patch_scopes().first();
        let version = lock.series_version(&pin.kind);
        let (Some(scope), Some(version), Some(applied)) = (scope, version, &pin.patches) else {
            continue;
        };
        let set = SeriesSet::load(patches_root, &applied.series)?;
        let outside = set.outside(*scope, version, RangeMatch::Release)?;
        unclaimed.extend(outside.into_iter().map(|(series, declared)| Unclaimed {
            kind: pin.kind.clone(),
            series: series.to_string(),
            declared: declared.to_string(),
            version: version.to_string(),
        }));
    }
    Ok(unclaimed)
}

/// The pins of `lock` that a build fetches from git, each to be checked against the
/// repository the lock records. A build refuses a lock whose repositories are not the
/// configured ones, so the two are the same for any lock that builds.
///
/// `verify-sources` probes all of them. `update` and `outdated` leave out
/// [`Rkbin`](boot2deb_core::pins::PinKind::Rkbin), whose repository publishes no tags. The one would only ever
/// warn of that, and the other surveys each rkbin file by its version instead.
pub(crate) fn git_pins(lock: &boot2deb_core::lock::Lock) -> Vec<SourcePin> {
    let mut pins = lock.source_pins();
    pins.retain(|p| p.kind.is_fetched_from_git());
    pins
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testsupport::repo_root;
    use boot2deb_core::testsupport::image_of;
    use boot2deb_engine::testrepo::TestRepo;

    /// A lock pinning a version that a series does not claim is reported on the source whose
    /// version it is, with the way to find out whether the patches apply.
    #[test]
    fn a_pinned_version_outside_a_series_is_reported_on_its_source() {
        let tmp = tempfile::tempdir().unwrap();
        let series = tmp.path().join("series");
        std::fs::create_dir(&series).unwrap();
        for (name, manifest) in [
            // The kernel range says nothing about the u-boot this one is applied to.
            (
                "rk3588-uboot-fixes",
                "applies_to_kernel = \"<5.0\"\napplies_to_uboot = \">=2026.01, <2027.01\"\n",
            ),
            // No range at all claims every version.
            ("turing-rk1-uboot", ""),
            ("rk3588-accel", "applies_to_kernel = \">=7.0, <7.2\"\n"),
            ("jellyfin", "applies_to_app = \">=12.4, <12.5\"\n"),
        ] {
            std::fs::write(series.join(format!("{name}.toml")), manifest).unwrap();
        }
        let mut lock = boot2deb_core::testsupport::full_lock();
        let mut found = |kernel: &str, uboot: &str, app: &str| {
            lock.kernel.as_mut().unwrap().reference = kernel.into();
            lock.uboot.as_mut().unwrap().reference = uboot.into();
            lock.apps[0].reference = app.into();
            unclaimed_series(tmp.path(), &lock).unwrap()
        };
        assert!(found("v7.1.5", "v2026.10", "v12.4").is_empty());
        // A release candidate is in no range of releases.
        assert_eq!(found("v7.1-rc5", "v2026.10", "v12.4").len(), 1);
        // The kernel's is reported once, though FFmpeg and MPP take the same series.
        let found = found("v7.2", "v2027.04", "v12.5");
        let what: Vec<_> = found.iter().map(|u| u.what()).collect();
        assert_eq!(what, ["kernel", "u-boot", "app:jellyfin"]);
        assert_eq!(
            found[0].to_string(),
            "kernel v7.2 is outside series 'rk3588-accel' (declared >=7.0, <7.2)"
        );
        assert!(found[0].remedy("b/f").contains("--kernel v7.2 "));
        assert!(found[1].remedy("b/f").contains("applies_to_uboot"));
        assert!(found[2].remedy("b/f").contains("applies_to_app"));
    }

    /// Every committed lock is exactly what `update` writes for its pins, and so is
    /// every app's NuGet sidecar beside one. Both files say "do not hand-edit", and this
    /// is what enforces that: a hand edit, or a file left in a shape the format no
    /// longer has, fails here rather than at the next build.
    #[test]
    fn every_committed_lock_is_in_the_form_update_writes() {
        let root = repo_root();
        let points = root.list_locks().unwrap();
        for reference in &points {
            let point = &BuildPoint::parse(reference).unwrap();
            let (lock, text) = root.lock_with_text(point).unwrap();
            assert_eq!(
                lock.to_toml_string().unwrap(),
                text,
                "{point}: the lock is not in the form `update` writes"
            );
            for pin in lock.apps.iter().filter_map(|app| app.dotnet.as_ref()) {
                let path = root.lock_sibling(point, &pin.nuget.manifest).unwrap();
                let shown = path.display().to_string();
                let text = std::fs::read_to_string(&path).unwrap();
                let sidecar =
                    boot2deb_core::nuget::NugetManifest::from_toml_str(&text, &shown).unwrap();
                assert_eq!(
                    sidecar.to_toml_string().unwrap(),
                    text,
                    "{shown} is not in the form `update` writes"
                );
            }
        }
        assert!(points.len() > 20, "only {} locks were found", points.len());
    }

    #[test]
    fn preflight_accepts_shipped_config_and_rejects_bad_geometry_or_fragment() {
        // Geometry + fragment existence are validated up front (by both update
        // and build), so a bad axis fails at resolution, not deep in the build.
        let root = repo_root();
        let resolved = resolve_recipe(&root, "turing-rk1/forky", &Overrides::default()).unwrap();
        // The shipped RK1 config passes.
        preflight_config(&root, &resolved).unwrap();

        // A nonsensical rootfs offset (the review's own probe value) is rejected.
        let mut bad_geom = resolved.clone();
        if let boot2deb_core::model::ResolvedBoot::RockchipRkbin(boot) = &mut bad_geom.boot {
            boot.offsets.partitions = "1".parse().unwrap();
        }
        assert!(
            preflight_config(&root, &bad_geom).is_err(),
            "bad geometry must fail preflight"
        );

        // A referenced-but-missing kernel fragment is rejected.
        let mut bad_frag = resolved.clone();
        if let boot2deb_core::model::ResolvedKernel::Compiled(k) =
            &mut bad_frag.image.as_mut().unwrap().kernel
        {
            k.config_fragments
                .push("definitely-no-such-fragment".to_string());
        }
        let err = preflight_config(&root, &bad_frag).unwrap_err().to_string();
        assert!(
            err.contains("fragment not found"),
            "expected a fragment error, got: {err}"
        );

        // A declared apt source whose signing keyring is not vendored is rejected at
        // preflight, not after the compile stages.
        let mut bad_key = resolved.clone();
        bad_key
            .image
            .as_mut()
            .unwrap()
            .apt_sources
            .push(boot2deb_core::model::AptSource {
                name: "third-party".into(),
                uri: "https://example.invalid/debian".into(),
                suite: "trixie".into(),
                components: vec!["main".into()],
                signed_by: "no-such-keyring.gpg".into(),
            });
        let err = preflight_config(&root, &bad_key).unwrap_err().to_string();
        assert!(
            err.contains("no-such-keyring.gpg") && err.contains("not vendored"),
            "expected a keyring error naming the file, got: {err}"
        );
    }

    #[test]
    fn preflight_accepts_the_shipped_jellyfin_composition() {
        // The jellyfin recipes declare a third-party apt source; its signing
        // keyring is vendored, so the shipped composition passes the same gate
        // that rejects a missing one — `resolve turing-rk1/jellyfin-forky` stays green.
        let root = repo_root();
        let resolved =
            resolve_recipe(&root, "turing-rk1/jellyfin-forky", &Overrides::default()).unwrap();
        assert!(
            image_of(&resolved)
                .apt_sources
                .iter()
                .any(|s| s.name == "jellyfin"),
            "the jellyfin feature declares its apt source"
        );
        preflight_config(&root, &resolved).unwrap();
    }

    #[test]
    fn the_default_patches_checkout_is_the_config_roots_sibling() {
        // Anchored to --root, not the CWD: when this default misses, `build` does not
        // fail — it auto-fetches a different series — so a run with --root from
        // elsewhere would silently read patches the operator did not stage.
        let tmp = tempfile::tempdir().unwrap();
        let nested = tmp.path().join("work/boot2deb");
        std::fs::create_dir_all(&nested).unwrap();
        assert_eq!(
            default_patches_checkout(&ConfigRoot::new(&nested)),
            tmp.path().join("work/patches")
        );
    }

    /// A pin at `commit` naming `source`, for the auto-fetch precedence tests.
    fn patches_pin(source: &str) -> boot2deb_core::lock::GitPin {
        boot2deb_core::lock::GitPin {
            source: source.to_string(),
            reference: "main".to_string(),
            commit: "7b3bcb9d59040f0f1a5c1f0b2e3d4c5a69788899".to_string(),
        }
    }

    /// A config root with no sibling `../patches`, so auto-fetch is the only path
    /// left. Returns the `TempDir` so the caller keeps it alive.
    fn root_without_sibling_patches() -> (tempfile::TempDir, ConfigRoot) {
        let tmp = tempfile::tempdir().unwrap();
        let nested = tmp.path().join("isolated/cfg");
        std::fs::create_dir_all(&nested).unwrap();
        let root = ConfigRoot::new(&nested);
        assert!(!default_patches_checkout(&root).join(".git").exists());
        (tmp, root)
    }

    #[test]
    fn the_patch_pin_supplies_the_fetch_url_without_any_kernel() {
        // A `deliverable = "uboot"` recipe resolves no kernel at all, so a
        // config-derived kernel URL would leave both shipped u-boot-only recipes
        // unable to fetch the series they pin. The pin contains the repo itself, and
        // that is what the fetch takes — no ResolvedBuild is consulted.
        let (_tmp, root) = root_without_sibling_patches();
        let mut pin = patches_pin("https://example.invalid/patches.git");
        // Pre-seed the commit-addressed cache so the fetch is a hit and the test
        // stays hermetic; reaching a hit at all is what today's kernel-only fallback
        // could not do.
        let seed = root.path().join("cache/patches/seed");
        pin.commit = TestRepo::init(&seed).commit("series");
        let cached = seed.with_file_name(&pin.commit);
        std::fs::rename(&seed, &cached).unwrap();
        let sink = |_: boot2deb_engine::Event| {};
        let (dir, dev) = resolve_patches_source(None, None, &pin, &root, &sink).unwrap();
        assert_eq!(dir.path(), cached);
        assert!(!dev, "an auto-fetched checkout is not a co-dev checkout");
    }

    #[test]
    fn the_fetch_url_comes_from_the_pin_and_an_explicit_flag_outranks_it() {
        // The commit is the lock's, so the repo must be too: re-pointing a kernel's
        // `patches_url` after a lock was written must not fetch the pinned commit
        // from somewhere else. `--patches-url` is the one deliberate override.
        let (tmp, root) = root_without_sibling_patches();
        let sink = |_: boot2deb_engine::Event| {};

        // Both URLs are local paths that do not exist, so the clone fails without
        // touching the network — and gives the URL it tried.
        let pinned = tmp.path().join("pinned-repo.git");
        let pin = patches_pin(&pinned.display().to_string());
        let err = resolve_patches_source(None, None, &pin, &root, &sink)
            .unwrap_err()
            .to_string();
        assert!(err.contains(&pinned.display().to_string()), "{err}");

        let overridden = tmp.path().join("overridden-repo.git");
        let err = resolve_patches_source(
            None,
            Some(&overridden.display().to_string()),
            &pin,
            &root,
            &sink,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains(&overridden.display().to_string()), "{err}");
        assert!(!err.contains(&pinned.display().to_string()), "{err}");
    }

    #[test]
    fn a_pin_with_no_source_names_both_axes_in_its_remediation() {
        // The only way to reach this now is a lock whose pin records no repo. A
        // u-boot-only recipe has no kernel definition to set `patches_url` on, so a
        // message naming only that one is unactionable for half the recipes.
        let (_tmp, root) = root_without_sibling_patches();
        let sink = |_: boot2deb_engine::Event| {};
        let err = resolve_patches_source(None, None, &patches_pin("  "), &root, &sink)
            .unwrap_err()
            .to_string();
        assert!(err.contains("no patches source"), "{err}");
        assert!(err.contains("kernel definition"), "{err}");
        assert!(err.contains("rockchip-rkbin.toml"), "{err}");
    }

    #[test]
    fn ensure_config_root_accepts_a_config_tree_and_names_a_wrong_dir() {
        // The shipped repo root passes.
        ensure_config_root(&repo_root()).unwrap();
        // A directory that is not a config root fails, naming the path and the
        // --root remedy — the one clear error that replaces the per-command
        // "not found" cascade.
        let dir = tempfile::tempdir().unwrap();
        let err = ensure_config_root(&ConfigRoot::new(dir.path()))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("does not look like a boot2deb config root"),
            "{err}"
        );
        assert!(err.contains("--root"), "remedy names the flag: {err}");
        // base.toml alone is not enough — devices/ must exist too.
        std::fs::write(dir.path().join("base.toml"), "packages = []\n").unwrap();
        assert!(ensure_config_root(&ConfigRoot::new(dir.path())).is_err());
        std::fs::create_dir(dir.path().join("devices")).unwrap();
        ensure_config_root(&ConfigRoot::new(dir.path())).unwrap();
    }

    /// The probed set is exactly what a build fetches. FFmpeg's Rockchip tree is not one,
    /// because the build compiles patches made from it and never clones it. The `patches`
    /// pin needs the check most, since `update` takes their commit from a local HEAD.
    #[test]
    fn git_pins_are_every_tree_a_build_fetches() {
        let root = repo_root();
        let labels = |recipe: &str| -> Vec<String> {
            let point = BuildPoint::parse(recipe).unwrap();
            let pins = git_pins(&root.lock(&point).unwrap());
            assert!(pins.iter().all(|p| p.git().is_some()), "{recipe}");
            pins.iter().map(|p| p.kind.label()).collect()
        };
        assert_eq!(
            labels("turing-rk1/media-accel-forky"),
            [
                "kernel",
                "patches",
                "u-boot",
                "rkbin",
                "mpp",
                "librga",
                "libmali",
                "ffmpeg-base",
            ]
        );
        assert_eq!(
            labels("raspberrypi-zero-w/forky"),
            ["kernel", "gpu-firmware"]
        );
        assert!(labels("asus-c201/forky").is_empty());
    }

    #[test]
    fn a_feature_flag_and_a_reference_suffix_are_the_same_point() {
        // The two spellings must agree exactly, because they name the same lock: if
        // they diverged, `update --feature X` would pin one file and
        // `build <recipe>+X` would look for another, and the second would report a
        // missing lock the first had just written.
        let flags = build_point("turing-rk1/forky", vec!["jellyfin".into()]).unwrap();
        let suffix = build_point("turing-rk1/forky+jellyfin", vec![]).unwrap();
        assert_eq!(flags, suffix);
        assert_eq!(flags.reference(), "turing-rk1/forky+jellyfin");
    }

    #[test]
    fn no_features_leaves_the_recipe_name_untouched() {
        // Every existing lock, manifest, and build directory is named for the recipe.
        // A plain build must keep resolving to exactly that name.
        let point = build_point("turing-rk1/forky", vec![]).unwrap();
        assert_eq!(point.reference(), "turing-rk1/forky");
        assert!(!point.is_variant());
    }

    #[test]
    fn giving_both_spellings_at_once_is_refused() {
        // Merging them would mean concatenating two lists in some order, and feature
        // order decides which fragment wins a kconfig conflict — so there is no
        // reading that is obviously what was meant. Refuse and say where to put it.
        let err = build_point(
            "turing-rk1/forky+jellyfin",
            vec!["media-accel-rockchip".into()],
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("already selects features"), "{err}");
        assert!(
            err.contains("jellyfin"),
            "the error names what is there: {err}"
        );
    }

    #[test]
    fn a_variant_reference_names_a_lock_beside_the_recipes_own() {
        // The variant's lock must land in the recipe's directory (so it is versioned
        // and found by every lock-reading command) without colliding with the
        // recipe's, and its work dir must be distinct or two selections would compile
        // over each other.
        let root = repo_root();
        let point = build_point("h96-max-m9/forky", vec!["media-accel-v4l2".into()]).unwrap();
        let variant = root.lock_path(&point).unwrap();
        let recipe = root.lock_path(&point.authored()).unwrap();
        assert_ne!(variant, recipe);
        assert_eq!(variant.parent(), recipe.parent());
        assert_eq!(variant.file_name().unwrap(), "forky+media-accel-v4l2.lock");
        assert_ne!(
            crate::workdir::WorkDir::of(&root, &point.reference(), None),
            crate::workdir::WorkDir::of(&root, point.recipe(), None)
        );
    }

    #[test]
    fn a_variant_reference_resolves_the_recipes_axes_with_its_own_features() {
        // The point of the whole mechanism: everything but the feature list comes from
        // the recipe, so a variant cannot drift from the board it is for.
        let root = repo_root();
        let recipe = resolve_recipe(&root, "h96-max-m9/forky", &Overrides::default()).unwrap();
        let variant = resolve_recipe(
            &root,
            "h96-max-m9/forky+media-accel-v4l2",
            &Overrides::default(),
        )
        .unwrap();
        assert_eq!(recipe.device, variant.device);
        assert_eq!(image_of(&recipe).suite, image_of(&variant).suite);
        assert_eq!(image_of(&recipe).features, ["wifi"]);
        assert_eq!(
            image_of(&variant)
                .features
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["wifi", "media-accel-v4l2"]
        );
        // And the feature changes the kernel, which is what makes a variant more than
        // a package list — the RGA series is on the variant and not on the recipe.
        fn series(b: &ResolvedBuild) -> Vec<&str> {
            image_of(b)
                .kernel
                .patch_series()
                .iter()
                .map(String::as_str)
                .collect()
        }
        assert!(!series(&recipe).contains(&"rk3576-rga"));
        assert!(series(&variant).contains(&"rk3576-rga"));
    }
}
