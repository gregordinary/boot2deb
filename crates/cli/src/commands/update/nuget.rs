//! The NuGet pins of a build's .NET applications, resolved by a restore in the cross root.

use crate::args::KeyringArgs;
use crate::config::{cache_dir, sources_cache};
use crate::render::{print_event_at, Verbosity};
use crate::sandboxes::{archive_for, prepare};
use crate::workdir::{lock_for_writing, WorkDir};
use boot2deb_core::lock::NugetPin;
use boot2deb_core::model::{App, AppBuild, ResolvedBuild};
use boot2deb_core::{BuildPoint, ConfigRoot};
use boot2deb_engine::build::app;
use boot2deb_engine::dotnet::DotnetCache;
use boot2deb_engine::error::EngineError;
use boot2deb_engine::event::Event;
use boot2deb_engine::lockfile::LockFile;
use boot2deb_engine::pins::{AppTreePins, NugetResolver};
use boot2deb_engine::publish::Staged;
use boot2deb_engine::sandbox::{MovedBase, RootlessSandbox};
use std::cell::RefCell;
use std::path::Path;

/// What `update` needs to resolve a `dotnet-deb` app's NuGet pins: the host-arch cross
/// root the restore runs in, the SDK and package caches, and the lock's directory the
/// sidecar is written into.
///
/// It is the one part of `update` that provisions a root. The root is the one `build`
/// compiles the app in — the same inputs name the same tree — so the SDK's runtime
/// dependencies it finds are the ones the build will.
pub(super) struct AppNuget<'a> {
    root: &'a ConfigRoot,
    point: &'a BuildPoint,
    build: &'a ResolvedBuild,
    patches_path: &'a Path,
    cross: RootlessSandbox,
    dotnet: DotnetCache,
    host_deb_arch: &'static str,
    work_dir: WorkDir,
    /// The lock on `work_dir`, which the restore writes into as a build does.
    _work: LockFile,
    verbosity: Verbosity,
    /// The sidecars resolved so far, written but not in place: they replace the committed
    /// ones together with the lock that names their digests.
    staged: RefCell<Vec<Staged>>,
}

impl<'a> AppNuget<'a> {
    /// Stand the context up for `build`, or return `None` when it declares no
    /// `dotnet-deb` app and so has nothing to resolve. Provisions nothing yet: the
    /// cross root is bootstrapped the first time a restore enters it.
    pub(super) fn for_build(
        root: &'a ConfigRoot,
        point: &'a BuildPoint,
        build: &'a ResolvedBuild,
        patches_path: &'a Path,
        verbosity: Verbosity,
    ) -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let has_dotnet = build.image.as_ref().is_some_and(|i| {
            i.apps
                .iter()
                .any(|a| matches!(a.build, AppBuild::DotnetDeb(_)))
        });
        if !has_dotnet {
            return Ok(None);
        }
        let work_dir = WorkDir::of(root, &point.reference(), None);
        // The live archive, as a build without a snapshot uses: the root only has to run
        // the SDK, and the package set the restore resolves comes from NuGet, not the
        // distribution's archive.
        let prepared = prepare(
            root,
            build,
            &work_dir,
            archive_for(build, None, None)?,
            &KeyringArgs::default(),
            MovedBase::SetUp,
        )?;
        Ok(Some(AppNuget {
            root,
            point,
            build,
            patches_path,
            cross: prepared.roots.cross,
            dotnet: DotnetCache::open(&cache_dir(root))?,
            host_deb_arch: prepared.host_deb_arch,
            _work: lock_for_writing(&work_dir, false)?,
            work_dir,
            verbosity,
            staged: RefCell::default(),
        }))
    }

    /// The sidecars that the restores wrote, to put in place with the lock.
    pub(super) fn into_staged(self) -> Vec<Staged> {
        self.staged.into_inner()
    }
}

impl NugetResolver for AppNuget<'_> {
    fn resolve(&self, app: &App, pins: &AppTreePins) -> Result<NugetPin, EngineError> {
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
                source_cache: Some(&sources_cache(self.root)),
            },
            &self.cross,
            &sink,
        )?;
        let name = boot2deb_core::nuget::sidecar_name(&super::leaf(self.point), &app.name);
        let path = self.root.lock_sibling(self.point, &name)?;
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
pub(super) struct NoDotnetApps;

impl NugetResolver for NoDotnetApps {
    fn resolve(&self, app: &App, _: &AppTreePins) -> Result<NugetPin, EngineError> {
        Err(EngineError::MissingAppPin {
            app: app.name.clone(),
            missing: "a NuGet resolver: the build was classified as having no dotnet-deb app",
        })
    }
}
