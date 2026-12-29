//! The app compile node: builds one feature-declared
//! [`App`] from its pinned trees into a `.deb`. The image
//! installs it in place of the archive's build of the same package.
//!
//! A [`DotnetDeb`](boot2deb_core::model::AppBuild::DotnetDeb) app is built by its own
//! Debian packaging, the way its upstream builds its release packages. The work
//! directory `<work>/app/<name>/` is laid out for that:
//!
//! - `build/` — the packaging tree at its pinned commit, with the series'
//!   `app_packaging` scope applied.
//! - `build/<source_dir>/` — the app's own tree at its pinned commit, with the `app`
//!   scope applied. It sits where the packaging's `debian/rules` expects it.
//! - `feed/` — the NuGet folder feed: exactly the packages the lock's sidecar pins.
//! - `dotnet/` — the SDK's home and the restore's packages folder, discarded after.
//! - `*.deb` — what `dpkg-buildpackage` writes beside the packaging tree.
//!
//! The build runs in the host-architecture cross root. The SDK runs natively there and
//! publishes for the target, and the packaging's `dh_strip` finds the target's
//! binutils. It runs offline like every build command, so the restore resolves against
//! the folder feed alone. `update` runs the one networked restore that produces the
//! pins ([`resolve_nuget`]).
//!
//! Side effects: git fetches, the sandboxed `dpkg-buildpackage`, and the artifact store.

use crate::build::{
    self, deb_names, pick_deb, purge_stage_debs, stage_artifact, ApplyScope, BuildEnv, Keys,
    NodeKind, PatchSource,
};
use crate::dotnet::{dotnet_env, read_packages_folder, DotnetCache};
use crate::error::EngineError;
use crate::event::{EventSink, Step};
use crate::git::PinnedTree;
use crate::package_inputs::Inputs;
use crate::sandbox::{BuildRootSpec, BuildSandbox, SandboxRun};
use crate::signature::SignatureBuilder;
use crate::srcfetch::place_tree;
use boot2deb_core::lock::{AppPin, DotnetPins, GitPin, Lock, NugetPin, PatchesPin};
use boot2deb_core::model::{dotnet_rid, App, AppBuild, Arch};
use boot2deb_core::nuget::NugetManifest;
use boot2deb_core::series::Scope;
use std::path::{Path, PathBuf};

/// Recipe version of the prepared tree, bumped when how the trees are fetched,
/// laid out or patched changes, so a stale tree is not reused.
const TREE_STAGE_VERSION: u32 = 2;

/// Recipe version of the built `.deb`, bumped when how the build runs changes, so an
/// artifact built the old way is not restored.
const OUTPUT_STAGE_VERSION: u32 = 4;

/// MSBuild targets that make a publish independent of when and where it ran. They
/// stamp the static web assets the SDK compresses with `SOURCE_DATE_EPOCH`, so the
/// endpoint manifest a publish ships records the same `Last-Modified` on every build.
/// They map the build's root directory to a fixed path for the compiler, which builds
/// the name of a source generator's file-local types from a hash of their path.
/// Imported into every project through `CustomAfterMicrosoftCommonTargets`. The file
/// itself says how.
const REPRODUCIBLE_TARGETS: &str = include_str!("app-reproducible.targets");

/// What the targets file is called in the stage directory, which the build sandbox
/// binds at the same path.
const REPRODUCIBLE_TARGETS_FILE: &str = "boot2deb-reproducible.targets";

/// The epoch every app's deb version contains. The rootfs solve and a device's
/// `apt upgrade` both prefer the highest version across their repositories, and the
/// archive's own build of the app has none, so this build is preferred over every
/// release the archive publishes later.
const DEB_EPOCH: &str = "1";

/// The build dependencies layered over the cross root for a `dotnet-deb` app.
///
/// They are the sequencer the packaging's `debian/rules` runs, and the ICU its
/// `dh_gencontrol` override reads the soname from, which the SDK also loads. The cross
/// base includes the rest: `dpkg-dev`, the target's binutils, and the CA store.
pub fn layer_packages() -> &'static [&'static str] {
    &["debhelper", "libicu-dev"]
}

/// The artifact-store node for an app, `app:<name>`: the key the store files the
/// built `.deb` under, and the node `why-rebuild` reports.
pub fn node_name(name: &str) -> String {
    boot2deb_core::pins::PinKind::App(name.to_string()).label()
}

/// The name of the app's build root, `app-<name>`: the directory its overlay upper is
/// staged under. Not the node name, whose `:` an overlay mount's options do not allow.
fn root_stage(name: &str) -> String {
    format!("app-{name}")
}

/// The app's work directory, `<work>/app/<name>`.
pub fn stage_dir(work_dir: &Path, name: &str) -> PathBuf {
    work_dir.join("app").join(name)
}

/// The prepared packaging tree the build runs in, `<work>/app/<name>/build`.
pub fn tree_dir(work_dir: &Path, name: &str) -> PathBuf {
    stage_dir(work_dir, name).join("build")
}

/// The version of the deb an app's build produces, `<epoch>:<release>-<revision>`
/// (`1:12.4-2`), from the app's ref, its commit and the lock's
/// [`revision`](AppPin::revision)
/// ([`source_deb_version`](boot2deb_core::version::source_deb_version)).
///
/// The packaging's own version check reads the release back out of it. The revision moves
/// on with every input of the package, so `apt` reads each rebuild from another lock as an
/// upgrade.
pub fn deb_version(pin: &AppPin) -> String {
    let version =
        boot2deb_core::version::source_deb_version(&pin.reference, &pin.commit, pin.revision);
    format!("{DEB_EPOCH}:{version}")
}

/// The app's lock entry and its `dotnet-deb` pins, or the reason the lock cannot
/// build it.
pub fn dotnet_pins<'a>(
    lock: &'a Lock,
    name: &str,
) -> Result<(&'a AppPin, &'a DotnetPins), EngineError> {
    let missing = |missing| EngineError::MissingAppPin {
        app: name.to_string(),
        missing,
    };
    let pin = lock
        .apps
        .iter()
        .find(|p| p.name == name)
        .ok_or_else(|| missing("no [[apps]] entry"))?;
    let dotnet = pin
        .dotnet
        .as_ref()
        .ok_or_else(|| missing("no [apps.dotnet] table"))?;
    Ok((pin, dotnet))
}

/// What an app's `.deb` is built from.
pub(crate) fn inputs(lock: &Lock, app: &App, pin: &AppPin) -> Result<Inputs, EngineError> {
    // Destructured in full, so a field added to either model is a compile error here
    // until its part in the digest and the cache key is decided.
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
        // In the deb's version, so in the key, and moved on by the digest.
        revision: _,
        inputs_sha256: _,
    } = pin;
    let AppBuild::DotnetDeb(build) = build;
    let mut inputs = Inputs::new(NodeKind::App);
    inputs
        .one("name", name)
        .one("ref", reference)
        .one("commit", commit)
        .one("suite", build::image_suite(lock, "app")?)
        .one("deb", deb)
        .patches(patches.as_ref(), reference)
        .one("source_dir", &build.source_dir)
        .one("project", &build.project)
        .set("build_dep", layer_packages().iter().copied())
        .one(
            "msbuild_targets",
            crate::blobs::sha256_hex(REPRODUCIBLE_TARGETS.as_bytes()),
        );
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
        inputs
            .one("packaging.commit", &packaging.commit)
            .one("sdk.version", &sdk.version)
            .set(
                "sdk.sha512",
                sdk.sha512.iter().map(|(arch, sum)| format!("{arch} {sum}")),
            )
            .one("nuget", manifest_sha256);
    }
    Ok(inputs)
}

/// The cache keys of an app.
///
/// The tree key folds the two commits, where the app tree sits, and the applied series.
/// The app's ref selects patches from the series, so it is folded with it.
///
/// The output key folds the tree key and the app's inputs, then the version the changelog
/// stamps. The target `arch`, the cross root the build runs in, and `host_arch`, which
/// selects the SDK tarball, come last. `dev` is the patches checkout of a co-development build.
pub fn keys(
    lock: &Lock,
    app: &App,
    dev: Option<&Path>,
    arch: &str,
    host_arch: &str,
    env: &BuildEnv,
) -> Result<Keys, EngineError> {
    let (pin, dotnet) = dotnet_pins(lock, &app.name)?;
    let AppBuild::DotnetDeb(build) = &app.build;
    let node = node_name(&app.name);
    let mut b = SignatureBuilder::new(&node, TREE_STAGE_VERSION);
    b.fold_scalar("commit", &pin.commit)
        .fold_scalar("packaging.commit", &dotnet.packaging.commit)
        .fold_scalar("source_dir", &build.source_dir);
    build::fold_patch_series(
        &mut b,
        pin.patches.as_ref(),
        &pin.reference,
        &[Scope::App, Scope::AppPackaging],
        dev,
    );
    let tree = b.manifest();
    let mut b = SignatureBuilder::new(&format!("{node}:out"), OUTPUT_STAGE_VERSION);
    b.fold_dep(&tree.signature());
    inputs(lock, app, pin)?.fold_into(&mut b);
    b.fold_scalar("version", &deb_version(pin))
        .fold_scalar("arch", arch)
        .fold_scalar("toolchain", &env.toolchain_id)
        .fold_scalar("host_arch", host_arch);
    Ok(Keys {
        tree,
        output: b.manifest(),
    })
}

/// Where an app's two trees come from, and the series applied to them.
struct TreeSource<'a> {
    name: &'a str,
    app: &'a GitPin,
    packaging: &'a GitPin,
    source_dir: &'a str,
    patches: Option<PatchSource<'a>>,
}

/// Fetch the packaging tree into `tree`, lay the app's tree at its `source_dir`, and
/// apply both of the series' app scopes, gated on the app's ref.
///
/// It starts from nothing: a tree with the app's laid inside it cannot be reset to take
/// the packaging's patches again.
fn prepare_tree(
    src: &TreeSource,
    cache: Option<&Path>,
    tree: &Path,
    step: &Step,
) -> Result<(), EngineError> {
    build::remove_tree(tree)?;
    let packaging = PinnedTree {
        what: &format!("app {} packaging", src.name),
        url: &src.packaging.source,
        reference: &src.packaging.reference,
        commit: &src.packaging.commit,
    };
    place_tree(&packaging, cache, tree, step)?;
    let target = format!("{} @ {}", src.name, src.app.reference);
    let apply = |tree: &Path, scope: Scope| {
        let spec = ApplyScope {
            tree,
            patches: src.patches,
            scope,
            target: &target,
        };
        build::apply_series_scope(&spec, step)
    };
    // The packaging tree is patched before the app's tree is laid inside it. `git am`
    // refuses a tree with uncommitted changes, and the app's tree sits where the
    // packaging has a submodule, which reads as a modification once it is there.
    apply(tree, Scope::AppPackaging)?;
    let app_dir = tree.join(src.source_dir);
    let app = PinnedTree {
        what: &format!("app {}", src.name),
        url: &src.app.source,
        reference: &src.app.reference,
        commit: &src.app.commit,
    };
    // The packaging tree has the app's tree as a submodule, so its checkout leaves
    // an empty directory where the app's tree goes. This replaces it.
    place_tree(&app, cache, &app_dir, step)?;
    apply(&app_dir, Scope::App)
}

/// Set every regular file under `dir` to modification time `epoch`, skipping git
/// metadata.
///
/// A self-contained .NET publish writes the modification time of each static web
/// asset into a manifest it ships (`*.staticwebassets.endpoints.json`, as a
/// `Last-Modified` header). A fresh checkout's times are the time of the checkout.
/// With this, the entries for assets read from the source tree contain the commit's time
/// instead. The `.gz` and `.br` variants the SDK compresses during the build still
/// have the time they were written.
fn set_source_mtimes(dir: &Path, epoch: u64) -> Result<(), EngineError> {
    let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(epoch);
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).map_err(|s| EngineError::io(&d, s))? {
            let entry = entry.map_err(|s| EngineError::io(&d, s))?;
            let path = entry.path();
            let kind = entry.file_type().map_err(|s| EngineError::io(&path, s))?;
            if kind.is_dir() {
                if entry.file_name() != ".git" {
                    stack.push(path);
                }
            } else if kind.is_file() {
                std::fs::File::open(&path)
                    .and_then(|f| f.set_modified(when))
                    .map_err(|s| EngineError::io(&path, s))?;
            }
        }
    }
    Ok(())
}

/// The `debian/changelog` entry the build is versioned from.
///
/// The packaging's own release tooling generates this file rather than committing it,
/// so the build writes it: the source package name the packaging's `debian/control`
/// declares, the [`deb_version`], and a trailer dated at the app commit.
fn changelog(source: &str, pin: &AppPin, epoch: u64) -> String {
    let mut what = format!("{} {} ({})", pin.name, pin.reference, pin.commit);
    if let Some(p) = &pin.patches {
        what.push_str(&format!(
            ", with patch series {} at {}",
            p.series.join(", "),
            p.commit
        ));
    }
    build::changelog_entry(source, &deb_version(pin), &what, epoch)
}

/// The `Source:` name a packaging tree's `debian/control` declares.
fn control_source(tree: &Path) -> Result<String, EngineError> {
    let control = tree.join("debian/control");
    let text = std::fs::read_to_string(&control).map_err(|s| EngineError::io(&control, s))?;
    text.lines()
        .find_map(|l| l.strip_prefix("Source:").map(|v| v.trim().to_string()))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| EngineError::ArtifactMissing {
            what: "a Source: field".into(),
            location: control.display().to_string(),
        })
}

/// Inputs of [`build_app`].
pub struct AppOptions<'a> {
    /// The app as resolved.
    pub app: &'a App,
    /// The `patches` checkout the app's series is read from, or `None` when it applies
    /// none. Its `version` is the app's pinned ref.
    pub patches: Option<PatchSource<'a>>,
    /// The NuGet sidecar the lock pins, already verified against its digest.
    pub nuget: &'a NugetManifest,
    /// The SDK and NuGet caches.
    pub dotnet: &'a DotnetCache,
    /// The build host's Debian architecture.
    pub host_arch: &'a str,
    /// Recipe work directory.
    pub work_dir: &'a Path,
    /// Where the built `.deb` is staged.
    pub out_dir: &'a Path,
    /// The artifact store, or `None` when it is disabled.
    pub store: Option<&'a Path>,
}

/// What [`build_app`] produced.
pub struct AppArtifacts {
    /// The app's `.deb`, staged in the out dir.
    pub deb: PathBuf,
}

/// Build one app into its `.deb`, or restore it from the artifact store.
///
/// `cross` is the host-architecture root the build runs in. It is acquired only on a
/// store miss, so a fully cached app provisions nothing.
pub fn build_app(
    lock: &Lock,
    opts: &AppOptions,
    arch: Arch,
    env: &BuildEnv,
    cross: &dyn BuildSandbox,
    sink: &dyn EventSink,
) -> Result<AppArtifacts, EngineError> {
    let name = opts.app.name.as_str();
    let node = node_name(name);
    let step = Step::start(sink, node.clone());
    let AppBuild::DotnetDeb(app_build) = &opts.app.build;
    let (pin, dotnet) = dotnet_pins(lock, name)?;
    let target_arch = arch.debian_arch();
    let keys = keys(
        lock,
        opts.app,
        build::dev_patches(opts.patches),
        target_arch,
        opts.host_arch,
        env,
    )?;
    let out_sig = keys.output.signature();
    if let Some(restored) =
        build::restore_stage_outputs(opts.store, &node, &out_sig, opts.out_dir, &["deb"], &step)?
    {
        step.finish();
        return Ok(AppArtifacts {
            deb: restored[0].clone(),
        });
    }

    let stage = stage_dir(opts.work_dir, name);
    let tree = tree_dir(opts.work_dir, name);
    std::fs::create_dir_all(&stage).map_err(|s| EngineError::io(&stage, s))?;
    let sdk = opts
        .dotnet
        .ensure_sdk(name, &dotnet.sdk, opts.host_arch, &step)?;
    step.progress(10);

    let app_pin = GitPin {
        source: pin.source.clone(),
        reference: pin.reference.clone(),
        commit: pin.commit.clone(),
    };
    let src = TreeSource {
        name,
        app: &app_pin,
        packaging: &dotnet.packaging,
        source_dir: &app_build.source_dir,
        patches: opts.patches,
    };
    // The two trees and their patches interleave, so all of it is the fetch.
    let reused = build::reuse_or_refresh_tree(
        &tree,
        &keys.tree,
        name,
        &step,
        || prepare_tree(&src, env.source_cache.as_deref(), &tree, &step),
        || Ok(()),
    )?;
    let app_dir = tree.join(&app_build.source_dir);
    if reused {
        // MSBuild writes its objects into the app's tree and reuses them. The
        // packaging's own output is `debian/rules clean`'s to remove.
        build::restore_pristine_tree(&app_dir, name, &step)?;
    }
    // The build records the modification time of some sources in what it publishes.
    let epoch = crate::git::commit_epoch(&app_dir, &pin.commit)?;
    set_source_mtimes(&tree, epoch)?;
    step.progress(25);

    let feed = stage.join("feed");
    opts.dotnet.materialize_feed(opts.nuget, &feed, &step)?;
    step.progress(40);

    let source = control_source(&tree)?;
    let changelog_path = tree.join("debian/changelog");
    std::fs::write(&changelog_path, changelog(&source, pin, epoch))
        .map_err(|s| EngineError::io(&changelog_path, s))?;

    let root = build::stage_root(
        cross,
        &BuildRootSpec {
            packages: layer_packages(),
            pool: None,
            stage: &root_stage(name),
        },
        &[stage.clone(), sdk.clone()],
        &step,
    )?;
    step.progress(50);

    // A fresh home and packages folder per build, so nothing a previous build
    // restored can stand in for a package the feed lacks.
    let scratch = stage.join("dotnet");
    build::remove_tree(&scratch)?;
    std::fs::create_dir_all(scratch.join("home")).map_err(|s| EngineError::io(&scratch, s))?;
    let deb_prefix = format!("{}_", opts.app.deb);
    purge_stage_debs(&stage, &[&deb_prefix])?;

    let mut extra = dotnet_env(&sdk, &scratch);
    // An MSBuild property from the environment: the restore resolves against the
    // folder feed and nothing else, whatever sources the tree's own NuGet config names.
    extra.push(("RestoreSources".into(), feed.display().to_string()));
    // Also an MSBuild property from the environment: Microsoft.Common.targets imports
    // the file it points to into every project, after the SDK's own targets.
    let targets = stage.join(REPRODUCIBLE_TARGETS_FILE);
    std::fs::write(&targets, REPRODUCIBLE_TARGETS).map_err(|s| EngineError::io(&targets, s))?;
    extra.push((
        "CustomAfterMicrosoftCommonTargets".into(),
        targets.display().to_string(),
    ));
    // The directory every path of the build is under: the tree, the NuGet scratch and
    // the feed. The targets above map it to a fixed path.
    extra.push(("Boot2debBuildRoot".into(), stage.display().to_string()));
    let argv: Vec<String> = [
        "dpkg-buildpackage",
        "-us",
        "-uc",
        // The architecture-dependent packages only: the server, not the web client
        // this build takes from the archive.
        "-B",
        // Build dependencies are the layer above, not the packaging's declared set,
        // which includes the web client's Node.js toolchain as well.
        "-d",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain([format!("--host-arch={target_arch}")])
    .collect();
    build::run_in_root(
        &root,
        &tree,
        &argv,
        &build::dpkg_buildpackage_env(env.jobs(), epoch, extra),
        &format!("dpkg-buildpackage {name}"),
        None,
        &step,
    )?;
    step.progress(90);

    let built =
        pick_deb(&deb_names(&stage)?, &deb_prefix).ok_or_else(|| EngineError::ArtifactMissing {
            what: format!("{} .deb", opts.app.deb),
            location: stage.display().to_string(),
        })?;
    let built = stage.join(built);
    purge_stage_debs(opts.out_dir, &[&deb_prefix])?;
    let deb = stage_artifact(opts.out_dir, &built)?;
    build::store_stage_outputs(opts.store, &node, &out_sig, &[("deb", &built)], &step)?;
    step.log(format!("{name}: built {}", deb.display()));
    step.progress(100);
    step.finish();
    Ok(AppArtifacts { deb })
}

/// Inputs of [`resolve_nuget`].
pub struct ResolveNuget<'a> {
    /// The app as resolved.
    pub app: &'a App,
    /// The app's tree, as `update` has just pinned it.
    pub app_pin: &'a GitPin,
    /// The packaging tree, as `update` has just pinned it.
    pub packaging: &'a GitPin,
    /// The app's patch-series pin, when it applies one.
    pub patches_pin: Option<&'a PatchesPin>,
    /// The `patches` checkout the series is read from. Required when `patches_pin` is
    /// set.
    pub patches_root: Option<&'a Path>,
    /// The target architecture the restore resolves runtime packs for.
    pub target_arch: Arch,
    /// The build host's Debian architecture, which selects the SDK tarball.
    pub host_arch: &'a str,
    /// Recipe work directory. The restore works under `<work>/app/<name>/resolve`.
    pub work_dir: &'a Path,
    /// The SDK and NuGet caches.
    pub dotnet: &'a DotnetCache,
    /// The machine's source cache ([`BuildEnv::source_cache`]). The build of the lock
    /// being written reads both trees from it.
    pub source_cache: Option<&'a Path>,
}

/// Restore a `dotnet-deb` app's packages from its pinned trees with the network. What
/// the restore downloaded becomes the [`NugetManifest`] a build restores from offline.
/// It is the one networked command boot2deb runs, and only `update` runs it.
///
/// The restore evaluates the project exactly as the packaging's publish does: release
/// configuration, the target's runtime identifier, and self-contained. The pinned set
/// is therefore the one the build needs. A build that needed a package outside it
/// would fail its offline restore rather than reach the network.
pub fn resolve_nuget(
    spec: &ResolveNuget,
    cross: &dyn BuildSandbox,
    sink: &dyn EventSink,
) -> Result<NugetManifest, EngineError> {
    let name = spec.app.name.as_str();
    let step = Step::start(sink, format!("{}:nuget", node_name(name)));
    let AppBuild::DotnetDeb(build) = &spec.app.build;
    let target_arch = spec.target_arch.debian_arch();
    let rid = dotnet_rid(target_arch).ok_or_else(|| {
        EngineError::Config(boot2deb_core::ConfigError::AppArchUnsupported {
            app: name.to_string(),
            feature: "(resolved)".to_string(),
            arch: target_arch.to_string(),
        })
    })?;
    let sdk = spec
        .dotnet
        .ensure_sdk(name, &build.sdk, spec.host_arch, &step)?;

    let dir = stage_dir(spec.work_dir, name).join("resolve");
    build::remove_tree(&dir)?;
    std::fs::create_dir_all(dir.join("dotnet/home")).map_err(|s| EngineError::io(&dir, s))?;
    let patches = match (spec.patches_pin, spec.patches_root) {
        (Some(pin), Some(root)) => Some(PatchSource {
            root,
            pin,
            dev: false,
            version: &spec.app_pin.reference,
        }),
        _ => None,
    };
    let tree = dir.join("build");
    prepare_tree(
        &TreeSource {
            name,
            app: spec.app_pin,
            packaging: spec.packaging,
            source_dir: &build.source_dir,
            patches,
        },
        spec.source_cache,
        &tree,
        &step,
    )?;

    let root = build::stage_root(
        cross,
        &BuildRootSpec {
            packages: layer_packages(),
            pool: None,
            stage: &root_stage(name),
        },
        &[dir.clone(), sdk.clone()],
        &step,
    )?;
    let scratch = dir.join("dotnet");
    // The properties the packaging's `dotnet publish --configuration Release
    // --self-contained --runtime <rid>` evaluates under. `RuntimeIdentifier` is set
    // directly rather than through `restore --runtime`, which sets only the plural
    // `RuntimeIdentifiers`: a self-contained project with no singular identifier takes
    // the build host's, and the restore would then pin the host's runtime packs too.
    let argv: Vec<String> = [
        "dotnet".to_string(),
        "restore".to_string(),
        build.project.clone(),
        format!("-p:RuntimeIdentifier={rid}"),
        "-p:SelfContained=true".to_string(),
        "-p:Configuration=Release".to_string(),
    ]
    .into_iter()
    .collect();
    let context = format!("dotnet restore {name}");
    root.root.run_networked(
        &SandboxRun {
            work: &tree.join(&build.source_dir),
            binds: &root.binds,
            env: &dotnet_env(&sdk, &scratch),
            argv: &argv,
            context: &context,
            probe: None,
        },
        &step,
    )?;
    let manifest = read_packages_folder(&scratch.join("packages"), rid, name)?;
    step.log(format!(
        "{name}: the restore pinned {} NuGet package(s) for {rid}",
        manifest.packages.len()
    ));
    step.finish();
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{cross_build_env, rk1_lock};
    use boot2deb_core::model::{DotnetDebBuild, DotnetSdk, GitSource};

    fn app() -> App {
        App {
            name: "jellyfin".into(),
            git: "https://x/jellyfin.git".into(),
            git_ref: "v12.1".into(),
            deb: "jellyfin-server".into(),
            patch_series: vec!["jellyfin".into()],
            patches_url: Some("https://x/patches.git".into()),
            patches_ref: Some("main".into()),
            build: AppBuild::DotnetDeb(DotnetDebBuild {
                packaging: GitSource {
                    git: "https://x/jellyfin-packaging.git".into(),
                    git_ref: "v12.1-1".into(),
                },
                source_dir: "jellyfin-server".into(),
                project: "Jellyfin.Server".into(),
                sdk: sdk(),
            }),
        }
    }

    fn sdk() -> DotnetSdk {
        DotnetSdk {
            version: "10.0.401".into(),
            sha512: [("amd64".to_string(), "a".repeat(128))]
                .into_iter()
                .collect(),
        }
    }

    fn pin() -> AppPin {
        AppPin {
            name: "jellyfin".into(),
            source: "https://x/jellyfin.git".into(),
            reference: "v12.1".into(),
            commit: "ee91c75e7".to_string() + &"0".repeat(31),
            revision: 1,
            inputs_sha256: "0".repeat(64),
            patches: Some(PatchesPin {
                series: vec!["jellyfin".into()],
                source: "https://x/patches.git".into(),
                reference: "main".into(),
                commit: "4350b1a5e405".to_string() + &"0".repeat(28),
            }),
            dotnet: Some(DotnetPins {
                packaging: GitPin {
                    source: "https://x/jellyfin-packaging.git".into(),
                    reference: "v12.1-1".into(),
                    commit: "3".repeat(40),
                },
                sdk: sdk(),
                nuget: NugetPin {
                    manifest: "x.jellyfin.nuget.lock".into(),
                    manifest_sha256: "4".repeat(64),
                },
            }),
        }
    }

    /// The version contains the epoch that keeps the archive's own build from
    /// replacing this one, the release the packaging reads back out, and the lock's
    /// revision.
    #[test]
    fn the_deb_version_contains_the_epoch_the_release_and_the_revision() {
        let mut pin = pin();
        assert_eq!(deb_version(&pin), "1:12.1-1");
        pin.revision = 2;
        assert_eq!(deb_version(&pin), "1:12.1-2");
        // What `debian/rules` reads the release with: the epoch off the front, and
        // everything from the first `+`, `~` or `-` off the end.
        let version = deb_version(&pin);
        let release = version.split_once(':').unwrap().1;
        assert_eq!(release.split(['+', '~', '-']).next(), Some("12.1"));
    }

    fn key(pin: &AppPin, host: &str) -> String {
        let lock = Lock {
            apps: vec![pin.clone()],
            ..rk1_lock()
        };
        let keys = keys(&lock, &app(), None, "arm64", host, &cross_build_env()).unwrap();
        keys.output.signature().as_str().to_string()
    }

    /// Every input that affects the deb's bytes moves its key: the patches, the NuGet
    /// set, the SDK release. A new packaging commit moves it through the tree. The
    /// build host's architecture moves it too, since it selects the SDK tarball.
    #[test]
    fn every_input_of_the_build_moves_the_output_key() {
        let base = key(&pin(), "amd64");
        assert_eq!(
            base,
            key(&pin(), "amd64"),
            "the key is a function of its inputs"
        );

        let mut patched = pin();
        patched.patches.as_mut().unwrap().commit = "5".repeat(40);
        let mut nuget = pin();
        nuget.dotnet.as_mut().unwrap().nuget.manifest_sha256 = "6".repeat(64);
        let mut sdk = pin();
        sdk.dotnet.as_mut().unwrap().sdk.version = "10.0.402".into();
        let mut packaging = pin();
        packaging.dotnet.as_mut().unwrap().packaging.commit = "7".repeat(40);
        for (what, moved) in [
            ("patches", key(&patched, "amd64")),
            ("nuget", key(&nuget, "amd64")),
            ("sdk", key(&sdk, "amd64")),
            ("packaging", key(&packaging, "amd64")),
            ("host", key(&pin(), "arm64")),
        ] {
            assert_ne!(moved, base, "{what} must move the key");
        }
    }

    /// The build root's name becomes an overlay upper directory, and an overlay
    /// mount's options do not allow a `:` or a `,`. The node name has a `:`.
    #[test]
    fn the_build_root_is_named_without_what_an_overlay_does_not_allow() {
        assert_eq!(node_name("jellyfin"), "app:jellyfin");
        let stage = root_stage("jellyfin");
        assert!(!stage.contains(':') && !stage.contains(','), "{stage}");
    }

    #[test]
    fn the_changelog_names_the_source_version_and_what_was_built() {
        let text = changelog("jellyfin", &pin(), 1_767_225_600);
        let mut lines = text.lines();
        assert_eq!(
            lines.next().unwrap(),
            "jellyfin (1:12.1-1) unstable; urgency=medium"
        );
        assert!(text.contains("with patch series jellyfin at 4350b1a5e405"));
        assert!(
            text.ends_with(" -- boot2deb <boot2deb@localhost>  Thu, 01 Jan 2026 00:00:00 +0000\n")
        );
    }

    #[test]
    fn source_mtimes_are_set_to_the_commit_time_outside_git_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("a/b.txt");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "x").unwrap();
        let git = tmp.path().join(".git/HEAD");
        std::fs::create_dir_all(git.parent().unwrap()).unwrap();
        std::fs::write(&git, "ref").unwrap();
        let before = std::fs::metadata(&git).unwrap().modified().unwrap();
        set_source_mtimes(tmp.path(), 1_767_225_600).unwrap();
        let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_767_225_600);
        assert_eq!(std::fs::metadata(&file).unwrap().modified().unwrap(), when);
        assert_eq!(std::fs::metadata(&git).unwrap().modified().unwrap(), before);
    }
}
