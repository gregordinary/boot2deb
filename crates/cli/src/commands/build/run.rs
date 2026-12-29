//! One accepted build and its graph.
//!
//! [`Run`] is what every stage reads and [`BuildState`] is what they leave for each other.
//! The graph is the list of nodes that `--stage` selects from.
//!
//! The compile nodes are here. The rootfs and image nodes are in [`super::assemble`].

use super::patches::Patches;
use super::{materialize_extra_debs, now_rfc3339};
use crate::args::{BuildArgs, StageArg};
use crate::artifacts::{check_packages, published_packages};
use crate::builder::ConfigStamp;
use crate::config::PinnedBuild;
use crate::render::{emit_artifact, note, Verbosity};
use crate::sandboxes::Prepared;
use crate::sourceflags::stage_absent;
use crate::workdir::WorkDir;
use boot2deb_core::assets::BuildAssets;
use boot2deb_core::inventory::{
    role, DiskDigest, Inventory, InventoryFile, Stage as Published, StageEntry,
};
use boot2deb_core::lock::Lock;
use boot2deb_core::model::{ExtraDebTarget, ResolvedBuild, UserspaceTree};
use boot2deb_core::press::ArtifactRole;
use boot2deb_core::provenance::FilesystemProvenance;
use boot2deb_core::{ConfigRoot, ImageBuild};
use boot2deb_engine::build::{
    app, ffmpeg, kernel, kmod, node, uboot, userspace, BuildEnv, NodeKind,
};
use boot2deb_engine::image::{self, ImageCompression};
use boot2deb_engine::sandbox::BuildSandbox;
use boot2deb_engine::secret::CredentialGroup;
use boot2deb_engine::toolchain::HostToolchain;
use boot2deb_engine::{pins, EventSink};
use std::path::{Path, PathBuf};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// One accepted build: every value its stages read, none of which a stage changes.
///
/// What a stage leaves for a later one is in [`BuildState`].
pub(super) struct Run<'a> {
    /// The config root.
    pub(super) root: &'a ConfigRoot,
    /// The command's own arguments.
    pub(super) args: &'a BuildArgs,
    /// The build point, its lock and what it resolves to.
    pub(super) pinned: &'a PinnedBuild,
    /// The files the build reads from the config tree.
    pub(super) assets: &'a BuildAssets,
    /// The userspace trees this run compiles.
    pub(super) userspace: &'a [UserspaceTree],
    /// The containers to compress the finished image into, in preference order.
    pub(super) compress: &'a [ImageCompression],
    /// The group that `--credentials-group` lets read the credential document.
    pub(super) credentials_group: Option<&'a CredentialGroup>,
    /// The build's scratch tree.
    pub(super) work_dir: &'a WorkDir,
    /// Where it publishes.
    pub(super) out_dir: &'a Path,
    /// The roots, and the host and archive facts they were constructed from.
    pub(super) prepared: &'a Prepared,
    /// The probed host toolchain.
    pub(super) toolchain: &'a HostToolchain,
    /// What compiles and archives each node, as the output signatures fold it.
    pub(super) env: &'a BuildEnv,
    /// The artifact store, unless `--no-artifact-cache` turned it off.
    pub(super) store: Option<&'a Path>,
    /// Where each source tree is cloned from.
    pub(super) sources: &'a Sources,
    /// The checkouts the patch series are read from.
    pub(super) patches: &'a Patches,
    /// The plan document that [`reproduce`](crate::commands::reproduce) replays.
    pub(super) replayed_plan: Option<&'a Path>,
    /// The state of the config tree when the build was accepted.
    pub(super) config_stamp: Option<&'a ConfigStamp>,
    /// `--json`.
    pub(super) json: bool,
    /// `--quiet` or `--verbose`.
    pub(super) verbosity: Verbosity,
    /// The sink every stage streams to.
    pub(super) sink: &'a dyn EventSink,
}

/// Where the kernel, u-boot and TF-A trees are cloned from: the flag that names a local
/// tree, else the config's own URL. Empty for a tree that this build does not have.
pub(super) struct Sources {
    kernel: String,
    uboot: String,
    tfa: String,
}

impl Sources {
    /// Decide each source of `build` under `args`.
    ///
    /// # Errors
    ///
    /// A kernel whose configured source names no URL.
    pub(super) fn of(args: &BuildArgs, build: &ResolvedBuild) -> Result<Self> {
        let compiled = build.image.as_ref().and_then(|i| i.kernel.compiled());
        let kernel = match (&args.sources.kernel.kernel_src, compiled) {
            (Some(given), _) => given.clone(),
            (None, Some(kernel)) => pins::kernel_source_url(&kernel.source)?,
            (None, None) => String::new(),
        };
        let boot = build.rkbin_boot();
        Ok(Self {
            kernel,
            uboot: args
                .sources
                .uboot_src
                .clone()
                .or_else(|| boot.map(|b| b.uboot_source.clone()))
                .unwrap_or_default(),
            tfa: args
                .tfa_src
                .clone()
                .or_else(|| boot.and_then(|b| b.bl31.tfa()).map(|tfa| tfa.git.clone()))
                .unwrap_or_default(),
        })
    }
}

/// What one stage leaves for the stages after it, and for the records at the end.
///
/// Each field is set by one stage. It is `None` or empty in a run that stopped before that
/// stage, which is how a partial build comes to write no provenance.
#[derive(Default)]
pub(super) struct BuildState {
    /// The compile stages this build has whose packages the rootfs's local repository is
    /// made from, in build order. Set from the graph before any node runs.
    pub(super) package_stages: Vec<Published>,
    /// What the rootfs stage published.
    pub(super) rootfs: Option<RootfsRecord>,
    /// What the image stage assembled.
    pub(super) image: Option<ImageRecord>,
}

/// The rootfs stage's part of [`BuildState`].
pub(super) struct RootfsRecord {
    /// The solved package manifest.
    pub(super) manifest: PathBuf,
    /// Its sha256, which `--save-manifest` pins.
    pub(super) manifest_sha256: String,
    /// The plan document beside it: the install set and the archive state it resolved
    /// against.
    pub(super) plan: PathBuf,
}

/// The image stage's part of [`BuildState`].
pub(super) struct ImageRecord {
    /// The checks the finished rootfs filesystem passed. The stage reports them, since one
    /// of them needs a tool the host may not have.
    pub(super) verified_with: Vec<String>,
    /// The on-disk contract the rootfs was formatted to. Its geometry follows from the
    /// image's size, so only the format itself knows it.
    pub(super) filesystem: FilesystemProvenance,
    /// The size of the whole disk. A fitted `image_size` is a rule and not a number, so
    /// the recipe does not state it.
    pub(super) bytes: u64,
    /// The image files this run left to write, each with the medium it goes to.
    pub(super) flashables: Vec<crate::nextstep::Flashable>,
    /// The artifacts that contain the image's first-boot password: the image with the
    /// rootfs, each container of it, and the rootfs file manifest.
    pub(super) per_image: Vec<PathBuf>,
}

/// One build node: what `--stage` calls it, why this build does not have it where it does
/// not, and how to run it.
///
/// The list of these ([`Run::graph`]) is the build graph, in order.
struct Node<'a> {
    /// The node's name in a message.
    name: &'static str,
    /// The `--stage` values that select this node. `--stage dtb` is the kernel node
    /// stopping after the device tree.
    selectors: &'static [StageArg],
    /// The inventory stage this node publishes packages under for the rootfs's local
    /// repository, or `None` for a node that publishes none.
    packages: Option<Published>,
    /// Why this build does not have this node, or `None` where it has.
    why_absent: Option<&'static str>,
    /// The node's work.
    run: fn(&Run<'a>, &mut BuildState) -> Result<()>,
}

impl<'a> Run<'a> {
    /// Run the node that `--stage` selects, or every node this build has.
    ///
    /// # Errors
    ///
    /// A node that fails, and a `--stage` that names one this build does not have.
    pub(super) fn stages(&self) -> Result<BuildState> {
        let nodes = self.graph();
        // Decided before any node runs, so `--stage rootfs` on its own asks for the same
        // stages that a full build runs.
        let mut state = BuildState {
            package_stages: nodes
                .iter()
                .filter(|node| node.why_absent.is_none())
                .filter_map(|node| node.packages)
                .collect(),
            ..BuildState::default()
        };
        for node in nodes {
            let named = node.selectors.contains(&self.args.stage);
            if !named && self.args.stage != StageArg::All {
                continue;
            }
            match node.why_absent {
                None => (node.run)(self, &mut state)?,
                Some(why) if named => {
                    return Err(stage_absent(&self.pinned.reference, node.name, why).into())
                }
                Some(_) => {}
            }
        }
        Ok(state)
    }

    /// Every node, in build order, the ones this build does not have included.
    fn graph(&self) -> Vec<Node<'a>> {
        let build = &self.pinned.build;
        let compile = |kind: NodeKind, selectors, publishes, run| Node {
            name: kind.as_str(),
            selectors,
            packages: Some(publishes),
            why_absent: node(build, kind).why_absent,
            run,
        };
        let assemble = |name, selectors, run| Node {
            name,
            selectors,
            packages: None,
            why_absent: (!build.produces_image())
                .then_some("it builds only a bootloader, so it has no root filesystem or image"),
            run,
        };
        vec![
            compile(
                NodeKind::Kernel,
                &[StageArg::Kernel, StageArg::Dtb],
                Published::Kernel,
                Run::kernel,
            ),
            compile(
                NodeKind::Kmod,
                &[StageArg::Kmod],
                Published::Kmod,
                Run::kmod,
            ),
            // The TF-A it packs is compiled inside this stage.
            compile(
                NodeKind::Uboot,
                &[StageArg::Uboot],
                Published::Uboot,
                Run::uboot,
            ),
            compile(
                NodeKind::Userspace,
                &[StageArg::Userspace],
                Published::Userspace,
                Run::userspace,
            ),
            compile(
                NodeKind::Ffmpeg,
                &[StageArg::Ffmpeg],
                Published::Ffmpeg,
                Run::ffmpeg,
            ),
            // After the media-accel nodes, since an app is a consumer of the image's stack
            // rather than a part of it, and before the rootfs that installs it.
            compile(NodeKind::App, &[StageArg::App], Published::App, Run::app),
            assemble("rootfs", &[StageArg::Rootfs], Run::rootfs),
            assemble("image", &[StageArg::Image], Run::image),
        ]
    }

    /// The build and its image half, for a node that only an image build has.
    pub(super) fn image_build(&self) -> ImageBuild<'a> {
        self.pinned
            .build
            .as_image()
            .expect("the node applies only to a build that resolves an image")
    }

    /// The build's lock.
    pub(super) fn lock(&self) -> &'a Lock {
        &self.pinned.lock
    }

    /// The target-arch root, for a node that only a build with an image suite has.
    fn target_root(&self) -> &'a dyn BuildSandbox {
        self.prepared
            .roots
            .target
            .as_deref()
            .expect("the node applies only to a build that resolves a suite and its root")
    }

    /// Say `line` under `step`, on the event stream or to the operator.
    pub(super) fn note(&self, step: &str, line: String) {
        note(self.json, self.verbosity, self.sink, step, line);
    }

    /// Announce the artifact at `path`.
    pub(super) fn emit(&self, step: &str, role: &str, path: &Path) {
        emit_artifact(self.sink, step, role, path);
    }

    /// Start `stage`: nothing it published before is current until it finishes.
    pub(super) fn begin(&self, stage: Published) -> Result<()> {
        crate::inventory::begin(self.out_dir, &self.pinned.stem, stage)
    }

    /// The entry of `stage` with `files`, under this run's lock and finished now.
    pub(super) fn entry(&self, stage: Published, files: Vec<InventoryFile>) -> Result<StageEntry> {
        Ok(StageEntry::published(
            stage,
            &self.pinned.lock_sha256,
            now_rfc3339()?,
            files,
        ))
    }

    /// Record `entry` in the point's inventory.
    pub(super) fn publish(&self, entry: StageEntry) -> Result<()> {
        crate::inventory::publish(self.out_dir, &self.pinned.stem, entry)
    }

    /// The point's inventory as it stands.
    pub(super) fn inventory(&self) -> Result<Inventory> {
        crate::inventory::load(self.out_dir, &self.pinned.stem)
    }

    /// The entry that `stage` published in `inventory` under this run's lock.
    pub(super) fn current<'i>(
        &self,
        inventory: &'i Inventory,
        stage: Published,
    ) -> Result<&'i StageEntry> {
        crate::inventory::current(
            inventory,
            stage,
            &self.pinned.lock_sha256,
            self.out_dir,
            &self.pinned.reference,
        )
    }

    /// The packages that `stages` published under this run's lock.
    pub(super) fn packages_of(
        &self,
        stages: &[Published],
    ) -> Result<Vec<crate::artifacts::StagedPackage>> {
        published_packages(
            self.out_dir,
            &self.pinned.stem,
            &self.pinned.reference,
            &self.pinned.lock_sha256,
            stages,
        )
    }

    /// Announce the `.deb`s that `stage` produced and publish them as its entry, once every
    /// one of them follows the package rules.
    ///
    /// All or nothing: one package the rules refuse leaves the stage with no entry, so none
    /// of its packages gets into the local repository. Each package sits directly in the
    /// output directory, where the rootfs stage reads it by its recorded name and digest.
    fn publish_packages(&self, stage: Published, debs: &[PathBuf]) -> Result<()> {
        check_packages(debs, self.pinned.build.arch)?;
        let mut rows = Vec::with_capacity(debs.len());
        for deb in debs {
            if deb.parent() != Some(self.out_dir) {
                return Err(format!(
                    "{} is not in the output directory {}, where the {} stage stages its \
                     packages",
                    deb.display(),
                    self.out_dir.display(),
                    stage.as_str()
                )
                .into());
            }
            rows.push(crate::inventory::hashed(deb, role::PACKAGE)?);
        }
        self.publish(self.entry(stage, rows)?)
    }

    /// What the kernel node compiles from. The kmod node compiles against the same
    /// `<work>/linux` tree, and may have to make it.
    fn kernel_options(&self) -> kernel::KernelOptions<'_> {
        kernel::KernelOptions {
            source: &self.sources.kernel,
            patches: self.patches.kernel(self.lock()),
            fragments: &self.assets.fragments,
            device_dts: &self.assets.device_dts,
            work_dir: self.work_dir,
            cross: &self.prepared.roots.cross,
            out_dir: self.out_dir,
            store: self.store,
        }
    }

    /// Compile the kernel and package it, or compile the board's device tree alone.
    fn kernel(&self, _: &mut BuildState) -> Result<()> {
        let build = &self.pinned.build;
        let opts = self.kernel_options();
        if self.args.stage == StageArg::Dtb {
            let dtb = kernel::build_dtb(build, self.lock(), &opts, self.env, self.sink)?;
            self.emit("dtb", "dtb", &dtb);
            return Ok(());
        }
        self.begin(Published::Kernel)?;
        let artifacts = kernel::build_kernel(build, self.lock(), &opts, self.env, self.sink)?;
        self.emit("kernel", "image_deb", &artifacts.image_deb);
        self.emit("kernel", "headers_deb", &artifacts.headers_deb);
        self.publish_packages(
            Published::Kernel,
            &[artifacts.image_deb, artifacts.headers_deb],
        )
    }

    /// Compile each of the board's out-of-tree modules against the kernel tree, and stage a
    /// `<name>-modules-<kver>` package for each.
    fn kmod(&self, _: &mut BuildState) -> Result<()> {
        self.begin(Published::Kmod)?;
        let opts = kmod::KmodOptions {
            kernel: &self.kernel_options(),
            sources: &self.args.kmod_srcs,
            local_patches: &self.assets.kmod_local_patches,
            work_dir: self.work_dir,
            out_dir: self.out_dir,
            packaging: &self.prepared.roots.packaging,
            store: self.store,
        };
        let artifacts =
            kmod::build_kmods(self.image_build(), self.lock(), &opts, self.env, self.sink)?;
        for deb in &artifacts.debs {
            self.emit("kmod", "deb", deb);
        }
        self.publish_packages(Published::Kmod, &artifacts.debs)
    }

    /// Compile the bootloader, with its Trusted Firmware-A BL31 where the board builds one.
    fn uboot(&self, _: &mut BuildState) -> Result<()> {
        self.begin(Published::Uboot)?;
        let build = &self.pinned.build;
        let blob_cache = crate::config::blob_cache(self.root);
        let opts = uboot::UbootOptions {
            source: &self.sources.uboot,
            patches: self.patches.uboot(self.lock()),
            tfa_source: &self.sources.tfa,
            blobs: match &self.args.blobs_dir {
                Some(dir) => uboot::BlobSource::Dir(dir),
                None => uboot::BlobSource::Fetch(&blob_cache),
            },
            work_dir: self.work_dir,
            cross: &self.prepared.roots.cross,
            out_dir: self.out_dir,
            packaging: &self.prepared.roots.packaging,
            stem: &self.pinned.stem,
            store: self.store,
        };
        let artifacts = uboot::build_uboot(build, self.lock(), &opts, self.env, self.sink)?;
        check_packages(std::slice::from_ref(&artifacts.deb), build.arch)?;
        let mut files = vec![
            ("idbloader", role::IDBLOADER, &artifacts.idbloader),
            ("uboot_itb", role::UBOOT_ITB, &artifacts.uboot_itb),
            ("deb", role::PACKAGE, &artifacts.deb),
        ];
        // The payloads that run this u-boot from RAM over maskrom USB. `rkdeveloptool db`
        // reads the loader, which is the raw pair in one file.
        if let Some(maskrom) = &artifacts.maskrom {
            files.push(("usb471", role::USB471, &maskrom.usb471));
            files.push(("usb472", role::USB472, &maskrom.usb472));
            files.push(("maskrom_loader", role::MASKROM_LOADER, &maskrom.loader));
        }
        let mut published = Vec::with_capacity(files.len() + 1);
        for (event_role, role, path) in files {
            self.emit("uboot", event_role, path);
            published.push(crate::inventory::hashed(path, role)?);
        }
        // The medium for a split install, whose OS is on another disk. In an image build's
        // `--stage all` the image stage puts u-boot where the layout needs it.
        if self.args.stage == StageArg::Uboot || !build.produces_image() {
            let boot_img = image::build_bootloader_image(
                build,
                &self.pinned.stem,
                &artifacts.idbloader,
                &artifacts.uboot_itb,
                self.out_dir,
                self.sink,
            )?;
            self.emit("bootloader-image", "boot_img", &boot_img);
            // A raw disk image, so the disk it contains is the file itself.
            let file = crate::inventory::hashed(&boot_img, ArtifactRole::Boot.key())?;
            published.push(InventoryFile {
                disk: Some(DiskDigest {
                    bytes: file.size,
                    sha256: file.sha256.clone(),
                }),
                ..file
            });
        }
        self.publish(self.entry(Published::Uboot, published)?)
    }

    /// Compile the userspace trees of the transcode stack.
    fn userspace(&self, _: &mut BuildState) -> Result<()> {
        self.begin(Published::Userspace)?;
        let opts = userspace::UserspaceOptions {
            trees: self.userspace,
            sources: &self.args.sources.userspace_srcs,
            work_dir: self.work_dir,
            out_dir: self.out_dir,
            patches: self.patches.kernel(self.lock()),
            store: self.store,
        };
        let artifacts = userspace::build_userspace(
            self.lock(),
            &opts,
            self.pinned.build.arch.debian_arch(),
            self.env,
            self.target_root(),
            self.sink,
        )?;
        for deb in &artifacts.debs {
            self.emit("userspace", "deb", deb);
        }
        self.publish_packages(Published::Userspace, &artifacts.debs)
    }

    /// Compile FFmpeg against the userspace packages this lock's userspace stage published.
    fn ffmpeg(&self, _: &mut BuildState) -> Result<()> {
        self.begin(Published::Ffmpeg)?;
        let image = self.image_build().image;
        let sources = image
            .ffmpeg
            .as_ref()
            .expect("a media-accel build resolves ffmpeg sources");
        // The libraries it links that Debian does not include, as pinned bytes.
        let extra_debs: Vec<PathBuf> =
            materialize_extra_debs(self.lock(), self.root, ExtraDebTarget::Ffmpeg, self.sink)?
                .into_iter()
                .map(|deb| deb.path)
                .collect();
        let userspace_debs: Vec<PathBuf> = self
            .packages_of(&[Published::Userspace])?
            .into_iter()
            .map(|package| package.path)
            .collect();
        let opts = ffmpeg::FfmpegOptions {
            base_src: self
                .args
                .sources
                .ffmpeg_base_src
                .as_deref()
                .unwrap_or(&sources.base.git),
            patches: self.patches.kernel(self.lock()),
            userspace_debs: &userspace_debs,
            // The features of the build point decide the license, so the recipe or its
            // variant reference records it. There is no flag for it.
            selection: ffmpeg::Selection::of(image, self.userspace),
            work_dir: self.work_dir,
            out_dir: self.out_dir,
            store: self.store,
            extra_debs: &extra_debs,
        };
        let artifacts = ffmpeg::build_ffmpeg(
            self.lock(),
            &opts,
            self.pinned.build.arch.debian_arch(),
            self.env,
            self.target_root(),
            self.sink,
        )?;
        self.emit("ffmpeg", "deb", &artifacts.deb);
        self.publish_packages(Published::Ffmpeg, &[artifacts.deb])
    }

    /// Compile each application that a selected feature builds from source, in the
    /// host-arch cross root.
    fn app(&self, _: &mut BuildState) -> Result<()> {
        self.begin(Published::App)?;
        let dotnet =
            boot2deb_engine::dotnet::DotnetCache::open(&crate::config::cache_dir(self.root))?;
        // One entry for every application, published once the last is built, so a run that
        // fails part way leaves none of them current.
        let mut debs = Vec::new();
        for app in &self.image_build().image.apps {
            let (pin, pins) = app::dotnet_pins(self.lock(), &app.name)?;
            // The sidecar beside the lock is checked against the digest the lock pins before
            // anything is fetched from it. A copy goes beside the image, where an SBOM of
            // the image reads it.
            let sidecar = self
                .root
                .lock_sibling(&self.pinned.point, &pins.nuget.manifest)?;
            let nuget = boot2deb_engine::dotnet::read_pinned_manifest(
                &app.name,
                &sidecar,
                &pins.nuget.manifest_sha256,
            )?;
            boot2deb_engine::dotnet::write_manifest(
                &self.out_dir.join(boot2deb_core::nuget::sidecar_name(
                    &self.pinned.stem,
                    &app.name,
                )),
                &nuget,
            )?;
            let artifacts = app::build_app(
                self.lock(),
                &app::AppOptions {
                    app,
                    patches: self.patches.app(pin),
                    nuget: &nuget,
                    dotnet: &dotnet,
                    host_arch: self.prepared.host_deb_arch,
                    work_dir: self.work_dir,
                    out_dir: self.out_dir,
                    store: self.store,
                },
                self.pinned.build.arch,
                self.env,
                &self.prepared.roots.cross,
                self.sink,
            )?;
            self.emit("app", "deb", &artifacts.deb);
            debs.push(artifacts.deb);
        }
        self.publish_packages(Published::App, &debs)
    }
}
