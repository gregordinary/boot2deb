//! `update`: resolve upstream refs, pin the rkbin blobs, and write the recipe's `.lock`.
//!
//! The sole path that consults upstream, since `build` reads only the lock. An
//! omitted per-tree ref flag re-pins the config layer's declared ref, so an authored
//! constraint bump propagates. A lock pinned to a bare commit sha is left alone as a
//! deliberate hand-pin ([`boot2deb_core::repin`]). The kernel, whose config declares
//! no ref, inherits the previous lock's. After the lock is written,
//! every pinned source is checked for re-fetch durability and any
//! ephemeral/unadvertised pin is flagged (advisory — it never blocks the write).

use crate::args::UpdateArgs;
use crate::config::{
    default_patches_checkout, extra_debs_store, git_pins, kernel_config_sha256, kmod_local_patches,
    preflight_config,
};
use crate::render::{print_columns, print_event_at, Verbosity};
use boot2deb_core::hex::short;
use boot2deb_core::lock::{Lock, NugetPin};
use boot2deb_core::model::{App, AppBuild, Overrides, ResolvedBuild};
use boot2deb_core::pins::PinKind;
use boot2deb_core::series::Scope;
use boot2deb_core::{resolve_recipe, BuildPoint, ConfigRoot};
use boot2deb_engine::build::app;
use boot2deb_engine::dotnet::DotnetCache;
use boot2deb_engine::error::EngineError;
use boot2deb_engine::event::{Event, Step};
use boot2deb_engine::extradebs::DebStore;
use boot2deb_engine::lockfile::LockFile;
use boot2deb_engine::publish::{self, Staged};
use boot2deb_engine::sandbox::RootlessSandbox;
use boot2deb_engine::{extradebs, pins, sources};
use std::cell::RefCell;
use std::path::{Path, PathBuf};

/// What `update` needs to resolve a `dotnet-deb` app's NuGet pins: the host-arch cross
/// root the restore runs in, the SDK and package caches, and the lock's directory the
/// sidecar is written into.
///
/// It is the one part of `update` that provisions a root. The root is the one `build`
/// compiles the app in — the same inputs name the same tree — so the SDK's runtime
/// dependencies it finds are the ones the build will.
struct AppNuget<'a> {
    root: &'a ConfigRoot,
    recipe: &'a str,
    build: &'a ResolvedBuild,
    patches_path: &'a Path,
    cross: RootlessSandbox,
    dotnet: DotnetCache,
    host_deb_arch: &'static str,
    work_dir: PathBuf,
    /// The lock on `work_dir`, which the restore writes into as a build does.
    _work: LockFile,
    verbosity: Verbosity,
    /// The sidecars resolved so far, written but not in place: they replace the committed
    /// ones together with the lock that names their digests.
    staged: RefCell<Vec<Staged>>,
}

impl AppNuget<'_> {
    /// Stand the context up for `build`, or return `None` when it declares no
    /// `dotnet-deb` app and so has nothing to resolve. Provisions nothing yet: the
    /// cross root is bootstrapped the first time a restore enters it.
    fn for_build<'a>(
        root: &'a ConfigRoot,
        recipe: &'a str,
        build: &'a ResolvedBuild,
        patches_path: &'a Path,
        verbosity: Verbosity,
    ) -> Result<Option<AppNuget<'a>>, Box<dyn std::error::Error>> {
        let has_dotnet = build.image.as_ref().is_some_and(|i| {
            i.apps
                .iter()
                .any(|a| matches!(a.build, AppBuild::DotnetDeb(_)))
        });
        if !has_dotnet {
            return Ok(None);
        }
        let pf = boot2deb_engine::preflight(build.arch);
        pf.ensure_can_build()?;
        let host_deb_arch = crate::sandboxes::host_deb_arch(&pf)?;
        let work_dir = crate::workdir::work_dir_for(root, recipe, None);
        let work = crate::workdir::lock_for_writing(&work_dir, false)?;
        // The live archive, as a build without a snapshot uses: the root only has to run
        // the SDK, and the package set the restore resolves comes from NuGet, not the
        // distribution's archive.
        let archive = boot2deb_engine::Archive::resolve(
            &build.distro,
            None,
            boot2deb_core::lock::SnapshotMode::Off,
        )?;
        let host_archive = crate::sandboxes::host_archive(build, &archive)?;
        let keyring = crate::sandboxes::keyring(root, &build.distro, None, false)?;
        let roots = crate::sandboxes::roots(
            build,
            &crate::sandboxes::RootInputs {
                root,
                work_dir: &work_dir,
                host_deb_arch,
                archive: &archive,
                host_archive: &host_archive,
                host_keyring: crate::sandboxes::host_keyring(root, build, &keyring)?,
                keyring,
            },
            boot2deb_engine::sandbox::MovedBase::SetUp,
        );
        Ok(Some(AppNuget {
            root,
            recipe,
            build,
            patches_path,
            cross: roots.cross,
            dotnet: DotnetCache::open(&crate::config::cache_dir(root))?,
            host_deb_arch,
            work_dir,
            _work: work,
            verbosity,
            staged: RefCell::default(),
        }))
    }
}

impl pins::NugetResolver for AppNuget<'_> {
    fn resolve(&self, app: &App, pins: &pins::AppTreePins) -> Result<NugetPin, EngineError> {
        let sink = |e: Event| print_event_at(self.verbosity, &e);
        let manifest = app::resolve_nuget(
            &app::ResolveNuget {
                app,
                app_pin: pins.app,
                packaging: pins.packaging,
                patches_pin: pins.patches,
                patches_root: pins.patches.map(|_| self.patches_path),
                target_arch: self.build.arch,
                host_arch: self.host_deb_arch,
                work_dir: &self.work_dir,
                dotnet: &self.dotnet,
                source_cache: Some(&crate::config::sources_cache(self.root)),
            },
            &self.cross,
            &sink,
        )?;
        // Beside the lock and named for the recipe's leaf, as the rootfs manifest is:
        // inside `recipes/<device>/` the device is already the folder.
        let leaf = self.recipe.rsplit('/').next().unwrap_or(self.recipe);
        let name = boot2deb_core::nuget::sidecar_name(leaf, &app.name);
        let path = self
            .root
            .lock_sibling(&BuildPoint::parse(self.recipe)?, &name)?;
        let text = manifest.to_toml_string()?;
        self.staged
            .borrow_mut()
            .push(Staged::new(&path, text.as_bytes())?);
        let manifest_sha256 = boot2deb_engine::blobs::sha256_hex(text.as_bytes());
        Ok(NugetPin {
            manifest: name,
            manifest_sha256,
        })
    }
}

/// The resolver for a build that declares no `dotnet-deb` app, which `resolve_lock`
/// therefore never consults.
struct NoDotnetApps;

impl pins::NugetResolver for NoDotnetApps {
    fn resolve(&self, app: &App, _: &pins::AppTreePins) -> Result<NugetPin, EngineError> {
        Err(EngineError::MissingAppPin {
            app: app.name.clone(),
            missing: "a NuGet resolver: the build was classified as having no dotnet-deb app",
        })
    }
}

/// Choose the ref to pin for one source axis and record the choice when it follows a
/// moved config constraint.
///
/// Thin wrapper over [`boot2deb_core::repin::pick_ref`] that adds the two things the
/// command needs around it: `configured: None` is the "this build has no such
/// tree" case (an undeclared SoC source, or u-boot on a board whose firmware is its
/// own), which pins nothing and yields the empty string `resolve_lock` never reads;
/// and a followed bump is appended to `bumps` under `axis` for the post-write report.
fn take(
    bumps: &mut Vec<String>,
    axis: PinKind,
    flag: Option<String>,
    locked: Option<&str>,
    configured: Option<&str>,
) -> String {
    let Some(configured) = configured else {
        return String::new();
    };
    let chosen = boot2deb_core::repin::pick_ref(flag, locked, configured);
    if boot2deb_core::repin::is_config_bump(locked, &chosen, configured) {
        bumps.push(format!("{axis} {} -> {chosen}", locked.unwrap_or_default()));
    }
    chosen
}

/// Refuse a ref flag for a source `build` does not have, before anything is resolved.
fn refuse_absent_refs(
    recipe: &str,
    args: &UpdateArgs,
    build: &ResolvedBuild,
) -> Result<(), Box<dyn std::error::Error>> {
    let boot = build.rkbin_boot();
    let ffmpeg = build.image.as_ref().and_then(|i| i.ffmpeg.as_ref());
    let trees: Vec<&str> = build
        .image
        .iter()
        .flat_map(|i| &i.userspace)
        .map(|t| t.name.as_str())
        .collect();
    crate::sourceflags::refuse_absent(
        recipe,
        &[
            (
                "--kernel-ref",
                args.kernel_ref.is_some(),
                build.compiles_kernel(),
            ),
            ("--uboot-ref", args.uboot_ref.is_some(), boot.is_some()),
            (
                "--tfa-ref",
                args.tfa_ref.is_some(),
                boot.is_some_and(|b| b.bl31.tfa().is_some()),
            ),
            (
                "--userspace-ref",
                !args.userspace_refs.is_empty(),
                !trees.is_empty(),
            ),
            (
                "--ffmpeg-base-ref",
                args.ffmpeg_base_ref.is_some(),
                ffmpeg.is_some(),
            ),
            (
                "--ffmpeg-rockchip-ref",
                args.ffmpeg_rockchip_ref.is_some(),
                ffmpeg.is_some_and(|f| f.rockchip.is_some()),
            ),
        ],
    )?;
    crate::sourceflags::refuse_unknown(
        recipe,
        "--userspace-ref",
        args.userspace_refs.iter().map(|(name, _)| name.as_str()),
        &trees,
    )
}

/// What `update` pinned, one row each: the axis, the ref or the file, the short commit or
/// digest, and what else the pin states.
///
/// Every pin of the lock has a row, and only those. The two parts a build can take from
/// elsewhere are the exception. A kernel from the package set and a board that boots its own
/// firmware each get a row that says so.
fn summary_rows(lock: &Lock, build: &ResolvedBuild) -> Vec<Vec<String>> {
    let row = |axis: String, reference: &str, id: &str, note: String| {
        vec![axis, reference.to_string(), short(id).to_string(), note]
    };
    let mut rows = Vec::new();
    let definition = "kernel definition".to_string();
    match (&lock.kernel, &build.image) {
        (Some(pin), _) => rows.push(row(definition, &pin.id, "", String::new())),
        (None, Some(image)) => rows.push(row(
            definition,
            image.kernel.id(),
            "",
            "distro package, version pinned in the package manifest".into(),
        )),
        (None, None) => {}
    }
    for pin in lock.source_pins() {
        let id = pin.commit.as_ref().or(pin.digest.as_ref());
        let note = match pin.revision {
            Some(revision) => format!("revision {revision}"),
            None => pin.series.join(", "),
        };
        // An SDK's digest is one per host architecture, which no short form shows.
        let id = match pin.kind {
            PinKind::AppSdk(_) => "",
            _ => id.map_or("", String::as_str),
        };
        rows.push(row(pin.kind.label(), &pin.reference, id, note));
    }
    if lock.uboot.is_none() {
        let why = "this board's firmware is its own".to_string();
        rows.push(row(PinKind::Uboot.label(), "none", "", why));
    }
    for blob in lock.blob_pins() {
        rows.push(row(blob.label(), &blob.file, &blob.sha256, String::new()));
    }
    for deb in &lock.extra_debs {
        let from = deb.locator_label();
        let file = from.rsplit('/').next().unwrap_or(&from);
        rows.push(row("extra deb".into(), file, &deb.sha256, from.clone()));
    }
    if let Some(r) = &lock.rootfs {
        let release = format!("{} {}", r.distro, r.suite);
        let manifest = format!("manifest {}", r.manifest);
        rows.push(row("rootfs".into(), &release, "", manifest));
    }
    rows
}

/// Run `update <recipe>`.
pub(crate) fn run(
    root: &ConfigRoot,
    recipe: &str,
    args: UpdateArgs,
    verbosity: Verbosity,
) -> Result<(), Box<dyn std::error::Error>> {
    // A `--feature` selection makes this a *variant* of the recipe. Every path below
    // is derived from the reference rather than the recipe name, so the variant's
    // lock and solved manifest land beside — never on top of — the recipe's own.
    let point = crate::config::build_point(recipe, args.features.clone())?;
    let reference = point.reference();
    let recipe = reference.as_str();
    let build = resolve_recipe(root, recipe, &Overrides::default())?;
    // Validate the local config invariants (image geometry, kernel-fragment and
    // apt-keyring existence) before resolving/committing the lock, so a bad
    // `rootfs_offset` or a typo'd fragment fails here rather than being pinned into
    // the lock and failing at the next build.
    preflight_config(root, &build)?;
    refuse_absent_refs(recipe, &args, &build)?;
    // An omitted per-tree ref flag takes the *config's* declared ref, so editing a
    // constraint in `boot-methods/` or `socs/` applies to every already-locked recipe on
    // the next `update` rather than moving only the boards that have no lock yet. A
    // lock pinned to a bare commit sha is the exception and is left alone — see
    // [`boot2deb_core::repin`] for the whole rule. Flags still override.
    //
    // A variant's *first* update inherits the recipe's lock instead of starting bare.
    // A feature selection is the only thing that differs from the recipe, so every
    // source axis should start where the recipe already pinned it — otherwise the
    // variant would demand a `--kernel-ref` the operator never chose and could easily
    // answer differently, silently building the "same" image against another kernel.
    let own = crate::recipelock::read(root, &point)?;
    let prev = match &own {
        None if point.is_variant() => crate::recipelock::read(root, &point.authored())?,
        own => own.clone(),
    };
    // Constraint bumps this run followed, reported after the lock is written so a
    // propagated move is visible at pin time instead of surfacing later as an
    // unexplained ref change in the lock diff.
    let mut bumps: Vec<String> = Vec::new();
    // The kernel ref has no config default (the config contains only a `track`, not a
    // concrete tag), so an omitted `--kernel-ref` inherits the previous lock's ref —
    // the "re-pin what changed" model for a patch-only update. Only the first update
    // (no prior lock) must supply it.
    // Only a compiled kernel has a ref to pin; a distro kernel's version comes from the
    // package set, so an absent `--kernel-ref` is fine and the value goes unread.
    let kernel_ref = match (args.kernel_ref, build.compiles_kernel()) {
        (Some(r), _) => r,
        (None, false) => String::new(),
        (None, true) => prev
            .as_ref()
            .and_then(|l| l.kernel.as_ref())
            .map(|k| k.reference.clone())
            .ok_or_else(|| {
                format!(
                    "no --kernel-ref given and no existing lock for '{recipe}' to inherit it \
                     from — pass --kernel-ref <tag> (e.g. v7.2) for the first update"
                )
            })?,
    };
    // Likewise u-boot: only the boot method that compiles one has a ref. The *boot
    // method* declares it, not the device, so bumping that one constraint is a
    // statement about every board on the method and applies to all of them here.
    let uboot_ref = take(
        &mut bumps,
        PinKind::Uboot,
        args.uboot_ref,
        prev.as_ref()
            .and_then(|l| l.uboot.as_ref())
            .map(|u| u.reference.as_str()),
        build.rkbin_boot().map(|b| b.uboot_ref.as_str()),
    );
    // TF-A, likewise: only a build whose BL31 provider is `tfa` has a ref, and the SoC
    // declares it, so a constraint bump applies to every board on the SoC that selects
    // it.
    let tfa_ref = take(
        &mut bumps,
        PinKind::Tfa,
        args.tfa_ref,
        prev.as_ref()
            .and_then(|l| l.tfa.as_ref())
            .map(|t| t.reference.as_str()),
        build
            .rkbin_boot()
            .and_then(|b| b.bl31.tfa())
            .map(|t| t.git_ref.as_str()),
    );
    // Media-accel source refs are pinned only when the recipe builds the transcode
    // stack (its resolved build contains the sources). A base build leaves them empty —
    // `resolve_lock` never reads a ref without a matching source, and the lock omits
    // both pin tables.
    let prev_us = prev.as_ref().map(|l| l.userspace.as_slice()).unwrap_or(&[]);
    let prev_ff = prev.as_ref().and_then(|l| l.ffmpeg.as_ref());
    // One ref per tree the resolved build contains, keyed by name — the same rule the
    // out-of-tree modules follow, and for the same reason: which trees exist is the
    // SoC's statement, so there is no fixed set of flags to write.
    let userspace_refs: Vec<(String, String)> = build
        .image
        .iter()
        .flat_map(|i| &i.userspace)
        .map(|t| {
            let flag = args
                .userspace_refs
                .iter()
                .find(|(name, _)| name == &t.name)
                .map(|(_, r)| r.clone());
            let locked = prev_us
                .iter()
                .find(|p| p.name == t.name)
                .map(|p| p.reference.as_str());
            (
                t.name.clone(),
                take(
                    &mut bumps,
                    PinKind::Userspace(t.name.clone()),
                    flag,
                    locked,
                    Some(&t.git_ref),
                ),
            )
        })
        .collect();
    let ff = build.image.as_ref().and_then(|i| i.ffmpeg.as_ref());
    let ffmpeg_base_ref = take(
        &mut bumps,
        PinKind::FfmpegBase,
        args.ffmpeg_base_ref,
        prev_ff.map(|f| f.base.reference.as_str()),
        ff.map(|f| f.base.git_ref.as_str()),
    );
    let ffmpeg_rockchip_ref = take(
        &mut bumps,
        PinKind::FfmpegRockchip,
        args.ffmpeg_rockchip_ref,
        prev_ff
            .and_then(|f| f.rockchip.as_ref())
            .map(|p| p.reference.as_str()),
        ff.and_then(|f| f.rockchip.as_ref())
            .map(|s| s.git_ref.as_str()),
    );
    // Out-of-tree module refs follow the same rule, keyed by name. There is no
    // per-module `--*-ref` flag — a `device_kmods` entry has its own ref, so the
    // kmod layer's `ref` is the only constraint there is to follow.
    let prev_kmods = prev.as_ref().map(|l| l.kmods.as_slice()).unwrap_or(&[]);
    let kmod_refs: Vec<(String, String)> = build
        .image
        .iter()
        .flat_map(|i| &i.device_kmods)
        .map(|k| {
            let locked = prev_kmods
                .iter()
                .find(|p| p.name == k.name)
                .map(|p| p.reference.as_str());
            let reference = take(
                &mut bumps,
                PinKind::Kmod(k.name.clone()),
                None,
                locked,
                Some(&k.git_ref),
            );
            (k.name.clone(), reference)
        })
        .collect();
    // The `patches` checkout whose HEAD pins the series: the explicit flag, else the
    // config root's sibling — anchored to `--root` so the same tree is read whichever
    // directory `update` runs from.
    let patches_path = args
        .patches_path
        .clone()
        .unwrap_or_else(|| default_patches_checkout(root));
    let manifest = args.rootfs_manifest.unwrap_or_else(|| {
        // The manifest is a bare filename living beside the recipe in its device
        // folder, so it is named for the recipe's leaf, not the slashed reference:
        // `recipes/turing-rk1/media-accel-forky.pkgs.lock`, filename
        // `media-accel-forky.pkgs.lock`. Deliberately *not* the point's artifact stem,
        // which contains the device: the stem exists to disambiguate a flat output
        // directory, and inside `recipes/turing-rk1/` the device is the folder name
        // already. `build` publishes its own copy under the stem.
        let leaf = recipe.rsplit('/').next().unwrap_or(recipe);
        boot2deb_core::manifest::manifest_name(leaf)
    });
    let app_nuget = AppNuget::for_build(root, recipe, &build, &patches_path, verbosity)?;
    let nuget: &dyn pins::NugetResolver = match &app_nuget {
        Some(resolver) => resolver,
        None => &NoDotnetApps,
    };
    let kernel_config = kernel_config_sha256(root, &build)?;
    let kmod_patches = kmod_local_patches(root, &build)?;
    // The previous lock's sources are the ones the new lock will pin, unless the config
    // has moved one. Listed at once, and read again for the durability warnings below.
    let expected = prev.iter().flat_map(git_pins).filter_map(|pin| pin.source);
    let remotes = sources::RemoteRefs::expecting(expected);
    let opts = pins::UpdateOptions {
        remotes: &remotes,
        kernel_ref: &kernel_ref,
        uboot_ref: &uboot_ref,
        tfa_ref: &tfa_ref,
        userspace_refs: &userspace_refs,
        ffmpeg_base_ref: &ffmpeg_base_ref,
        ffmpeg_rockchip_ref: &ffmpeg_rockchip_ref,
        kmod_refs: &kmod_refs,
        previous_blobs: prev.as_ref().and_then(|l| l.blobs.as_ref()),
        previous_gpu_firmware: prev.as_ref().and_then(|l| l.gpu_firmware.as_ref()),
        patches_path: &patches_path,
        rootfs_manifest: &manifest,
        source_date_epoch: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| format!("the system clock reads before 1970: {e}"))?
            .as_secs(),
        kernel_config_sha256: kernel_config.as_deref(),
        kmod_local_patches: &kmod_patches,
        nuget,
    };
    let mut lock = pins::resolve_lock(&build, &opts)?;
    // The rootfs epoch is this update's time only when a pin moved. An update that
    // re-resolves to the same pins keeps the epoch it had, so it neither changes the
    // times a rebuild stamps nor invalidates the rootfs cache.
    // The package revisions follow the lock this replaces: kept while each package is
    // built from the same inputs, moved on when any of its inputs moved under the same
    // upstream version.
    if let Some(prev) = &prev {
        lock.follow(prev);
    }
    // Fetch + verify + store each pre-built extra_deb before committing the lock, so
    // a dead URL, a missing file, or a wrong hash fails now rather than at the next
    // build. Fills the durable content store `build` later reads.
    if !lock.extra_debs.is_empty() {
        let sink = move |e: Event| print_event_at(verbosity, &e);
        let step = Step::start(&sink, "extra-debs");
        let store = DebStore::open(&extra_debs_store(root))?;
        extradebs::materialize(root, &lock.extra_debs, &store, &step)?;
        step.finish();
    }
    let path = root.lock_path(&point)?;
    let staged = app_nuget
        .map(|resolver| resolver.staged.into_inner())
        .unwrap_or_default();
    {
        let _guard = crate::recipelock::guard(root, &point)?;
        // Everything above was decided from the lock as it was when this run started.
        if crate::recipelock::read(root, &point)? != own {
            return Err(format!(
                "{} was changed while this update ran, and writing now would undo that \
                 change — run the update again",
                path.display()
            )
            .into());
        }
        publish::publish_with(&staged, || pins::write_lock(&path, &lock))?;
    }

    println!("wrote {}", path.display());
    // List every pin that moved because a config constraint moved, not because the
    // caller asked for it. Without this the ref change is indistinguishable from a no-op
    // re-pin until someone reads the lock diff, which is exactly when a bump that
    // should have been noticed has already been committed.
    for bump in &bumps {
        println!("  bumped   {bump} (config constraint)");
    }
    // A release's snapshot and package manifest describe the lock just replaced, so the
    // new one has neither. Said here because the next build would otherwise quietly
    // return to the live mirror.
    for capture in prev.iter().flat_map(|p| lock.captures_dropped_from(p)) {
        println!("  dropped  {capture}");
    }
    let mut summary = summary_rows(&lock, &build);
    for row in &mut summary {
        row[0].insert_str(0, "  ");
    }
    print_columns(&summary);

    // Source-pin durability: flag, at pin time, any source that did not
    // resolve to a durable release tag — an ephemeral branch tip, or a commit
    // advertised by no ref (which may exist only in a local checkout and is then not
    // reproducible from upstream). Cheap: read from the listing of its *configured* URL
    // that resolved the pin, no ancestry fetch; `verify-sources` does the deep reachability
    // probe. Advisory — never blocks the lock write (the onus is on whoever pins a
    // non-durable source).
    let mut flagged = false;
    for pin in git_pins(&lock) {
        let Some((url, commit)) = pin.git().filter(|_| pin.kind != PinKind::Rkbin) else {
            continue;
        };
        let axis = &pin.kind;
        match remotes.pin_warning(url, &pin.reference, commit) {
            sources::PinWarning::Durable => {}
            sources::PinWarning::Ephemeral(branch) => {
                flagged = true;
                eprintln!(
                    "  warning: {axis} pins the tip of branch '{branch}' — a force-push/rebase/delete \
                     can orphan it; pin a release tag for durability"
                );
            }
            sources::PinWarning::Unadvertised => {
                flagged = true;
                eprintln!(
                    "  note: {axis} commit {} is advertised by no tag or branch on {url} — if it exists \
                     only in a local checkout this pin is NOT reproducible from upstream; run \
                     `boot2deb verify-sources {recipe}` to confirm reachability",
                    short(commit),
                );
            }
            sources::PinWarning::Skipped(reason) => {
                eprintln!("  note: could not check {axis} pin durability: {reason}");
            }
        }
    }
    if flagged {
        eprintln!(
            "  (durable = a release tag, re-fetchable forever; see \
             `boot2deb verify-sources {recipe}` for the full reachability report)"
        );
    }

    // Prerequisite check: does every composed series even *claim* the kernel just
    // pinned? Pure metadata — the manifests are already on disk — so it costs nothing
    // and shows at pin time what would otherwise surface only after the build had
    // cloned the kernel. Bumping onto a kernel the series predates is exactly the
    // routine move that hits this, and finding out then is late.
    //
    // Advisory, like the durability checks above. The lock is not wrong: pinning the
    // new kernel is the first step of adopting it, and the envelope is widened once
    // the evidence says it can be. Blocking here would force the claim to be widened
    // before anything had measured it, which is backwards.
    if let (Some(pin), Some(kernel)) = (&lock.patches, &lock.kernel) {
        let outside = crate::config::series_outside_envelope(
            &patches_path,
            &pin.series,
            Scope::Kernel,
            &kernel.reference,
        )?;
        for (name, declared) in &outside {
            eprintln!(
                "  note: kernel {} is outside series '{name}' (declared {declared}) — a build \
                 will refuse it. Measure it first, which needs no re-pin:\n    \
                 boot2deb verify-patches {recipe} --kernel {} --kernel-path <checkout> \
                 --keep-going\n  then widen applies_to_kernel in the series if it comes back \
                 clean, or retire the patches it names.",
                kernel.reference, kernel.reference
            );
        }
    }
    // The same advisory on the u-boot axis, against the u-boot tag this update just
    // pinned. Bumping a board's `uboot_ref` past what its series claims is the u-boot
    // equivalent of the kernel bump above, and equally worth hearing about at pin
    // time rather than after the build has cloned u-boot. There is no candidate path
    // here — u-boot has no `--kernel` equivalent — so the remedy is the claim itself.
    if let (Some(pin), Some(uboot)) = (&lock.uboot_patches, &lock.uboot) {
        let outside = crate::config::series_outside_envelope(
            &patches_path,
            &pin.series,
            Scope::Uboot,
            &uboot.reference,
        )?;
        for (name, declared) in &outside {
            eprintln!(
                "  note: u-boot {} is outside series '{name}' (declared {declared}) — a build \
                 will refuse it. Verify it first, which needs no re-pin:\n    \
                 boot2deb verify-patches {recipe} --keep-going\n  then widen \
                 applies_to_uboot in the series if it comes back clean, or retire the patches \
                 it names.",
                uboot.reference
            );
        }
    }

    // A `validated` claim asserts that an image from *these* pins booted. Moving any
    // of them retires that evidence, whether it is a commit, the series list, the kernel
    // configuration or a revision. This is the only moment both locks exist to
    // compare — after the write the previous pins are gone. Advisory like the
    // durability checks above: re-validating is the caller's call, not the tool's,
    // and a lock write that already succeeded is not undone by a stale claim.
    //
    // A variant is skipped: the claim belongs to the recipe, and a different feature
    // selection is a different build, so a variant neither inherits the claim nor can
    // retire it. Comparing here would be actively wrong on a variant's *first* update,
    // whose `prev` is the recipe's own lock — every pin would read as unmoved while
    // the build is not the one the claim describes at all.
    if point.is_variant() {
        return Ok(());
    }
    if let (Some(prev), Some(claim)) = (&prev, root.recipe(recipe)?.support) {
        let moved = boot2deb_core::support::pin_changes(prev, &lock);
        if claim.status == boot2deb_core::model::SupportStatus::Validated && !moved.is_empty() {
            eprintln!(
                "  warning: recipe '{recipe}' claims support = \"validated\" as of {}, but this \
                 update moved its pins:",
                claim.date
            );
            for change in &moved {
                eprintln!("    {change}");
            }
            eprintln!(
                "  that claim now describes a combination nothing has booted — re-validate on \
                 hardware and update the date, or set status = \"expected\" until you do"
            );
        }
        // The published support matrix is generated from these pins, so moving one
        // makes the committed page describe a build that no longer exists. A gate test
        // catches it, but only after the fact — as a red CI on whoever pushed the
        // re-pin. The reminder belongs at the moment the pins move, which is here, and
        // only when they actually did: a no-op re-pin has nothing to regenerate.
        if !moved.is_empty() {
            eprintln!(
                "  note: this re-pin can change the generated support matrix — regenerate it:\n    \
                 boot2deb support-matrix --markdown > docs/src/reference/support-matrix.md"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What [`refuse_absent_refs`] says to an `update` command line, against the shipped
    /// config.
    fn checked(recipe: &str, flags: &[&str]) -> Result<(), String> {
        use clap::Parser;
        let argv = ["boot2deb", "update", recipe]
            .into_iter()
            .chain(flags.iter().copied());
        let crate::args::Command::Update { args, .. } =
            crate::args::Cli::try_parse_from(argv).unwrap().command
        else {
            unreachable!("an update command line parses as update");
        };
        let build = resolve_recipe(
            &crate::testsupport::repo_root(),
            recipe,
            &Overrides::default(),
        )
        .unwrap();
        refuse_absent_refs(recipe, &args, &build).map_err(|e| e.to_string())
    }

    #[test]
    fn a_ref_flag_for_a_source_the_recipe_lacks_is_refused() {
        let rk1 = "turing-rk1/media-accel-forky";
        let given = ["--kernel-ref", "v7.4", "--userspace-ref", "mpp=v1"];
        assert_eq!(checked(rk1, &given), Ok(()));
        for (recipe, flags, says) in [
            (rk1, ["--tfa-ref", "v2.16"], "--tfa-ref "),
            (rk1, ["--userspace-ref", "mmp=v1"], "names 'mmp'"),
            (
                "rk3576-generic/loader",
                ["--kernel-ref", "v7.4"],
                "--kernel-ref ",
            ),
            ("asus-c201/forky", ["--uboot-ref", "v1"], "--uboot-ref "),
            (
                "turing-rk1/forky",
                ["--ffmpeg-base-ref", "n9"],
                "--ffmpeg-base-ref ",
            ),
        ] {
            let err = checked(recipe, &flags).unwrap_err();
            assert!(err.contains(says), "{flags:?}: {err}");
        }
    }

    /// Every pin of a lock has a summary row, and a build with no kernel or u-boot to pin
    /// says where those come from.
    #[test]
    fn the_summary_has_a_row_for_every_pin() {
        let root = crate::testsupport::repo_root();
        let build = |recipe: &str| resolve_recipe(&root, recipe, &Overrides::default()).unwrap();
        let lock = boot2deb_core::testsupport::full_lock();
        let rows = summary_rows(&lock, &build("turing-rk1/forky"));
        let has = |axis: &str| rows.iter().any(|r| r[0] == axis);
        for pin in lock.source_pins() {
            assert!(has(&pin.kind.label()), "{:?}", pin.kind);
        }
        for blob in lock.blob_pins() {
            assert!(has(&blob.label()), "{blob:?}");
        }
        assert!(rows.contains(&vec![
            "u-boot-patches".into(),
            "uboot-ref".into(),
            "upc".into(),
            "rk3588-uboot-fixes, turing-rk1-uboot".into(),
        ]));
        assert!(rows
            .iter()
            .any(|r| r[0] == "kernel" && r[3] == "revision 1"));

        let recipe = "asus-c201/forky";
        let rows = summary_rows(
            &root.lock(&BuildPoint::parse(recipe).unwrap()).unwrap(),
            &build(recipe),
        );
        assert!(rows[0][3].contains("distro package"), "{rows:?}");
        assert!(rows.iter().any(|r| r[0] == "u-boot" && r[1] == "none"));
    }
}
