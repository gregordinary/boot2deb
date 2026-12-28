//! The rootfs bootstrap — an in-process `Debian` provisioner run, no external
//! bootstrap binary.
//!
//! [`build_rootfs`] resolves and materializes the device userland with
//! [`ferroday_cage`]'s pure-Rust Debian provisioner, talking to the archive
//! directly. That is the same library the build sandbox uses ([`crate::sandbox`]).
//!
//! The image is a **deployed product**, so its files have real system ownership
//! (`root:shadow` on `/etc/shadow`, `_apt`, `systemd-journald`, the setgid `dbus`
//! and `ssh` helpers). The provisioner therefore runs under ferroday-cage's
//! **subordinate** identity map (real ids, via the `subid` feature's
//! `newuidmap`/`newgidmap`). The finished tree is emitted with [`Export`], which
//! re-enters that map so the on-host offset ids (`100000 + n`) round-trip to the
//! ids the rootfs intends. A plain host-side `tar` would record the offset ids and
//! miss the `security.*` xattrs a setcap'd binary has. Device nodes are
//! excluded, as the runtime provides its own.
//!
//! The pipeline, keyed by the resolved [`Plan`]:
//!
//! 1. **Resolve** the plan (`Debian::resolve`) — the exact install set with each
//!    `.deb`'s archive-recorded sha256, without downloading. The build resolves
//!    **once**. This one call keys the early-cutoff cache, is handed back to the
//!    bootstrap as the set to install, and becomes the content-pinned manifest. All
//!    three therefore describe the same packages by construction. The plan is
//!    published beside the tar as a deb822 document containing the archive state it
//!    resolved against. A later run replays that document instead of resolving
//!    ([`RootfsOptions::pinned_plan`]), which is what `reproduce` does.
//! 2. On a cache miss, **provision** that plan into a staging tree
//!    (`provision::ensure`). The build's own `.deb`s go in as a local trusted
//!    `dists/` mirror, alongside the feature repositories. The pre-install overlay
//!    is laid in via [`pre_configure_overlay`](ferroday_cage::provision::debian::DebianBuilder::pre_configure_overlay),
//!    so a package's maintainer scripts see the l10n/depthcharge config as they
//!    configure. A pinned install fetches neither a release nor a package index —
//!    see [`build_debian`].
//! 3. **Customize** the tree boot2deb-side: lay the post-install overlay in, then
//!    run the account/`postinst.d`/depthcharge steps as commands in a subordinate
//!    cage over the finished tree.
//! 4. **Export** the ownership-preserving tar and write the plan manifest. Store
//!    both in the shared [`RootfsStore`].
//!
//! The account is created **locked**. The unique per-image first-boot password is
//! spliced into `/etc/shadow` at image assembly, keeping the cached tree reusable.
//! Everything else the customize step writes *is* part of the tree. The whole
//! environment that step receives is therefore part of the
//! [`cache_key`](crate::rootcache::cache_key), and so is the program it runs.

use super::{
    config, stage_overlay, stage_preinstall_overlay, AptRepo, BootConfig, Partitions,
    RootfsArtifacts, RootfsOptions,
};
use crate::archfetch::ArchiveFetch;
use crate::error::{cage_message, EngineError};
use crate::event::{EventSink, Step};
use crate::repo::LocalDistsRepo;
use crate::rootcache::{self, RootfsStore};
use crate::sandbox::{forward_bootstrap_event, StepObserver};
use boot2deb_core::distro::InitramfsGenerator;
use boot2deb_core::initramfs::InitrdReport;
use boot2deb_core::model::{ImageBuild, ResolvedImage};
use boot2deb_core::weight::PlannedWeight;
use ferroday_cage::provision::debian::{Debian, DebianEvent, Plan, Priority, Repository};
use ferroday_cage::provision::{self, Export};
use ferroday_cage::IdentityMap;
use std::path::{Path, PathBuf};

/// The name of the build's own `.deb` pool as a provisioner [`Repository`].
///
/// This repo is a **build-time-only** trusted `file://` mirror living under a temp dir
/// that is gone by the time the image runs. The provisioner writes no apt source for a
/// repository whose mirror is a `file://` URL, so the image contains none for it, unlike
/// the feature repositories, whose entries are meant to persist for on-device updates.
///
/// The pool's own `Release` publishes this as its `Label`, because it *is* that
/// constant: the sources entry, `apt policy`'s rendering, and a `Pin: release l=…` name
/// one archive by construction rather than by two strings staying in step.
const LOCAL_REPO_NAME: &str = crate::repo::POOL_LABEL;

/// What the **published** plan document records as the local pool's mirror, in place
/// of the `file://` URL the resolve used.
///
/// The real URL is a path on the build host, under a per-run directory that the node
/// deletes before the build ends. It therefore points to nothing a reader of the artifact
/// can open, on that machine or any other, while showing the build user, the checkout
/// and the process that ran — the same reason the provenance manifest drops it from
/// `[[archives]]` and the sandbox record contains no working or artifact path.
///
/// The scheme stays `file://`, because that is what says the row is a local pool and
/// is what [`archive_records`] reads to mark it one. `/nonexistent` is Debian's own
/// idiom for a path that is deliberately not there.
///
/// Nothing dereferences it. A plan's package refers to its archive **by index** into the
/// repository list the bootstrap is configured with, so a `reproduce` run replaying
/// this document fetches through the pool that run assembles for itself.
const PUBLISHED_POOL_URL: &str = "file:///nonexistent/boot2deb-local";

/// Header line of the solved rootfs manifest — the lock's `[rootfs].manifest`, whose
/// sha256 covers this line too, so it is part of the pinned identity.
const ROOTFS_MANIFEST_HEADER: &str =
    "Solved rootfs package manifest: installed name version arch sha256.";

/// Bootstrap `build`'s rootfs per `opts`, emitting the step's
/// [`Event`](crate::event::Event)s to `sink`: the `tar` archive the image node
/// formats and the content-pinned package manifest beside it.
pub fn build_rootfs(
    ib: ImageBuild,
    opts: &RootfsOptions,
    sink: &dyn EventSink,
) -> Result<RootfsArtifacts, EngineError> {
    let ImageBuild { build, image } = ib;
    let step = Step::start(sink, "rootfs");
    std::fs::create_dir_all(opts.out_dir).map_err(|s| EngineError::io(opts.out_dir, s))?;
    let arch = build.arch.debian_arch();

    // Caller-owned staging (overlays + local repo). A private temp under the
    // caller's own ownership suffices: the provisioner's acquire runs in-process
    // as the caller, not under a separate mapped `_apt` uid, so nothing here has
    // to be traversable by another identity. Removed on drop.
    //
    // It sits in this node's own directory in the build's scratch tree, beside the
    // provisioned rootfs — see [`provisioned_dir`]. What a killed run left there goes
    // first, so its overlays, its pool and its half-provisioned tree all go together.
    let rootfs_dir = provisioned_dir(opts.scratch_dir, "image")?;
    let staging = rootfs_dir.with_file_name("staging");
    std::fs::create_dir(&staging).map_err(|s| EngineError::io(&staging, s))?;
    let work = StagingDir(staging);

    // 1. Overlays: the pre-install tree (laid before maintainer scripts run,
    //    via the provisioner's pre-configure hook) and the customize tree
    //    (laid after, so it wins). Both merge the layer overlays plus this
    //    node's generated config.
    let preinstall = work.0.join("overlay-pre");
    stage_preinstall_overlay(
        &preinstall,
        opts.preinstall_overlay_dirs,
        image,
        opts.boot_config,
        opts.source_date_epoch,
        &step,
    )?;
    let overlay = work.0.join("overlay");
    stage_overlay(
        &overlay,
        opts.overlay_dirs,
        ib,
        opts.partitions,
        opts.image_identity,
        opts.gpu_firmware,
        opts.source_date_epoch,
        &step,
    )?;

    // 2. The persistent download cache (content-addressed, reused across
    //    builds), beside boot2deb's own rootfs cache when one is configured.
    let deb_cache = match opts.cache_dir {
        Some(dir) => dir.join("provisioner-debs"),
        None => work.0.join("debs"),
    };

    // 3. The build's own `.deb`s as a trusted `dists/` local mirror, and the
    //    feature repositories, both merged into the provisioner's resolution.
    //
    //    The pool is staged in the work dir too, on a filesystem that can share extents
    //    with the build tree, so it keeps each `.deb` as a reflink rather than a second
    //    copy where the filesystem can.
    let pool_dir = work.0.join("localrepo");
    let localrepo = LocalDistsRepo::assemble(
        &pool_dir,
        opts.repo_debs,
        &image.suite,
        arch,
        Some(opts.source_date_epoch),
        &step,
    )?;

    let tarball = opts.out_dir.join(format!("{}-rootfs.tar", opts.stem));

    // 4. Obtain the plan: read the one a `reproduce` run handed in, or resolve one
    //    against the mirrors. The plan is the cache key, the install set, and the
    //    manifest, so it is taken up front, before the cache is even consulted. The
    //    progress sink is bound per call, so its borrow of `step` lasts one run and
    //    never outlives the provisioner into the logging below.
    let (plan, plan_document) =
        match opts.pinned_plan {
            Some(path) => read_pinned_plan(path, &step)?,
            None => {
                let mut sink_fn = |event: DebianEvent<'_>| forward_bootstrap_event(&step, event);
                let mut resolver = build_debian(
                    ib,
                    opts,
                    localrepo.file_url(),
                    feature_repositories(opts.apt_sources)?,
                    &deb_cache,
                    &preinstall,
                    None,
                )?;
                step.log("resolving the rootfs package plan (ferroday-cage provisioner)");
                let plan = resolver.observe(&mut sink_fn).resolve().map_err(|e| {
                    EngineError::Bootstrap {
                        context: "resolve the rootfs plan".into(),
                        message: cage_message(&e),
                    }
                })?;
                drop(resolver);
                step.log(format!(
                    "resolved {} packages ({} pocket(s), {} local .deb(s))",
                    plan.packages.len(),
                    opts.archive.pockets.len(),
                    opts.repo_debs.len()
                ));
                let document =
                    published_plan(&plan)
                        .to_document()
                        .map_err(|e| EngineError::Bootstrap {
                            context: "render the rootfs plan document".into(),
                            message: cage_message(&e),
                        })?;
                (plan, document)
            }
        };
    // The plan document is published beside the tar whether the plan was resolved or
    // replayed, so every build's artifact set has the same shape and a replay's own
    // output is itself replayable. It is written outside the cache branch because a
    // cache hit skips the bootstrap, not the plan — the resolve above already happened.
    let plan_out = opts.out_dir.join(format!("{}.plan", opts.stem));
    std::fs::write(&plan_out, plan_document.as_bytes())
        .map_err(|s| EngineError::io(&plan_out, s))?;
    step.log(format!(
        "wrote the plan document ({} packages, {} archive(s)) to {}",
        plan.packages.len(),
        plan.archives.len(),
        plan_out.display()
    ));

    // 5. Early-cutoff cache, keyed by the plan's solved set plus the overlay
    //    and local-repo content: a moved mirror resolves a different plan, so a
    //    hit can never be stale.
    //    What the customize step runs with is computed here, once: the key folds the
    //    value the step is given further down.
    let customize_env = customize_env(
        image,
        &CustomizeInputs {
            boot: opts.boot_config,
            partitions: &opts.partitions,
            apt_replaced: &apt_replaced(opts.archive),
            source_date_epoch: opts.source_date_epoch,
        },
    );
    let cache = match opts.cache_dir {
        Some(dir) => {
            let key = rootfs_key(
                ib,
                opts,
                &plan,
                &preinstall,
                &overlay,
                CUSTOMIZE,
                &customize_env,
            )?;
            step.log(format!("rootfs cache key {}", key.short()));
            Some((RootfsStore::new(dir), key))
        }
        None => None,
    };
    let hit = match &cache {
        Some((store, key)) if !opts.refresh => store.get(key),
        _ => None,
    };

    if let Some(hit) = hit {
        let key = &cache.as_ref().expect("hit implies a cache").1;
        step.log(format!(
            "rootfs cache hit {} — restoring, skipping bootstrap",
            key.short()
        ));
        std::fs::copy(&hit.tar, &tarball).map_err(|s| EngineError::io(&hit.tar, s))?;
        std::fs::copy(&hit.manifest, opts.manifest_out)
            .map_err(|s| EngineError::io(&hit.manifest, s))?;
        step.progress(75);
    } else {
        step.progress(20);
        step.log(format!(
            "bootstrapping {} {} rootfs into a staging tree (subordinate id-map, real ownership)",
            build.arch, image.suite,
        ));
        // The provisioned tree has subordinate-mapped ownership, which the caller cannot
        // unlink; the guard removes it through the map once the tar is written.
        // The bootstrap installs the plan resolved above, verbatim. That is what
        // makes the cache key, the installed set, and the manifest one claim
        // rather than three: a bootstrap left to resolve for itself could pick up
        // an archive that published in between, and the entry cached under the
        // earlier key would then hold a tar and a manifest describing a different
        // set. Handing the plan back also drops the second resolution's release
        // and index fetches, which are the bulk of what a resolve costs.
        let mut installer = build_debian(
            ib,
            opts,
            localrepo.file_url(),
            feature_repositories(opts.apt_sources)?,
            &deb_cache,
            &preinstall,
            Some(plan.clone()),
        )?;
        let mut bootstrap_sink = |event: DebianEvent<'_>| forward_bootstrap_event(&step, event);
        provision::ensure(&rootfs_dir, &mut installer.observe(&mut bootstrap_sink)).map_err(
            |e| EngineError::Bootstrap {
                context: "provision the rootfs".into(),
                message: cage_message(&e),
            },
        )?;
        let _provisioned = ProvisionedRoot::new(rootfs_dir.clone());
        step.progress(55);

        customize(&rootfs_dir, &overlay, image, &customize_env, &step)?;
        step.progress(65);

        export_rootfs_tar(&rootfs_dir, &tarball, opts.source_date_epoch, &step)?;
        write_plan_manifest(&plan, opts.manifest_out, &step)?;
        step.progress(70);

        if let Some((store, key)) = &cache {
            store.put(key, &tarball, opts.manifest_out, &step)?;
        }
        step.progress(75);
        // `_provisioned` drops here: the staging tree is removed through the map.
    }

    step.progress(100);
    step.finish();
    Ok(RootfsArtifacts {
        tar: tarball,
        manifest: opts.manifest_out.to_path_buf(),
        plan: plan_out,
    })
}

/// Read a plan document a `reproduce` run handed in, returning the parsed plan and the
/// document's own bytes.
///
/// Both halves are returned because they are not interchangeable. The plan drives the
/// install; the *document* is what gets republished, verbatim, so the artifact this run
/// leaves behind is the one it was given rather than this build's re-rendering of it. A
/// document may contain fields written by a newer library than this one links — those are
/// preserved through a round trip, but re-emitted after the fields this version knows
/// rather than where they were, so a re-render is a different file with the same
/// meaning. Publishing the original keeps the digest a reader compares against stable.
///
/// The plan's suite, architecture, and archive count are checked against the configured
/// bootstrap by the provisioner library at `build()` time, so they are not re-checked
/// here — a mismatch surfaces as its own configuration error naming both values.
fn read_pinned_plan(path: &Path, step: &Step) -> Result<(Plan, String), EngineError> {
    let document = std::fs::read_to_string(path).map_err(|s| EngineError::io(path, s))?;
    let plan = Plan::parse_document(&document).map_err(|e| EngineError::PlanDocument {
        path: path.display().to_string(),
        message: cage_message(&e),
    })?;
    step.log(format!(
        "replaying the pinned plan {} ({} packages, {} archive(s)) — the archive is not consulted",
        path.display(),
        plan.packages.len(),
        plan.archives.len()
    ));
    Ok((plan, document))
}

/// Read a published plan document into what the provenance manifest records of it.
///
/// The digest is of the file's bytes, and the archive rows are parsed from the same
/// read. The manifest therefore describes the document that was published rather than
/// a value passed alongside it. An `--stage image` re-run over an existing rootfs tar
/// therefore records the plan the earlier rootfs stage left in the output directory.
/// It does so the same way it records that stage's solved manifest.
pub fn read_plan_record(path: &Path) -> Result<PlanRecord, EngineError> {
    let bytes = std::fs::read(path).map_err(|s| EngineError::io(path, s))?;
    let text = String::from_utf8(bytes.clone()).map_err(|_| EngineError::PlanDocument {
        path: path.display().to_string(),
        message: "the document is not valid UTF-8".into(),
    })?;
    let plan = Plan::parse_document(&text).map_err(|e| EngineError::PlanDocument {
        path: path.display().to_string(),
        message: cage_message(&e),
    })?;
    Ok(PlanRecord {
        sha256: crate::blobs::sha256_hex(&bytes),
        archives: archive_records(&plan),
    })
}

/// What a published plan document contributes to the provenance manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanRecord {
    /// Lowercase-hex sha256 of the document's bytes on disk.
    pub sha256: String,
    /// One row per repository the plan resolved against, in configuration order.
    pub archives: Vec<boot2deb_core::provenance::ArchiveProvenance>,
}

/// Read a published plan document into what a size report rolls up.
///
/// The plan is the right file to read this from, and the solved manifest is the wrong
/// one. That manifest is a **content pin**. Its sha256 is committed in the lock's
/// `RootfsPin.manifest_sha256`, and a mismatch is a hard `ManifestDrift`. Adding
/// columns to it would invalidate every committed pin for a reason that has nothing to
/// do with the package set. The plan contains the same rows plus the archive's own
/// `Installed-Size` and `Source`, and nothing pins its shape.
///
/// A document written before those fields existed parses fine and reports every size as
/// absent. A report says how many that was rather than presenting the result as
/// complete.
pub fn read_plan_weights(path: &Path) -> Result<PlanWeights, EngineError> {
    let text = std::fs::read_to_string(path).map_err(|s| EngineError::io(path, s))?;
    let plan = Plan::parse_document(&text).map_err(|e| EngineError::PlanDocument {
        path: path.display().to_string(),
        message: cage_message(&e),
    })?;
    Ok(PlanWeights {
        packages: plan
            .packages
            .iter()
            .map(|p| PlannedWeight {
                name: p.name.clone(),
                version: p.version.clone(),
                source: p.source.clone(),
                installed_kib: p.installed_size,
                archive: p.archive,
            })
            .collect(),
        archives: archive_records(&plan),
    })
}

/// A published plan document's package rows and the repositories they name.
///
/// Both halves come from one read, so the labels a report puts on its archive rows are
/// the ones that document's own packages index into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanWeights {
    /// One row per package the plan installs, in document order.
    pub packages: Vec<PlannedWeight>,
    /// One row per repository, in configuration order. This is the same projection
    /// the provenance manifest's `[[archives]]` contains. A `file://` pool is marked
    /// local, and its build-host path is dropped here too.
    pub archives: Vec<boot2deb_core::provenance::ArchiveProvenance>,
}

/// The plan as it ships: every `file://` archive's URL replaced with
/// [`PUBLISHED_POOL_URL`], and everything else as the resolve reported it.
///
/// A copy rather than an edit of the plan the node goes on to install from, so what is
/// redacted is the *record* and not the run. The install is unaffected either way — a
/// package refers to its archive by index — but a build whose behavior depended on which
/// of the two values it held would be a build that reads its own provenance.
fn published_plan(plan: &Plan) -> Plan {
    let mut published = plan.clone();
    for archive in &mut published.archives {
        if archive.mirror.starts_with("file://") {
            archive.mirror = PUBLISHED_POOL_URL.to_string();
        }
    }
    published
}

/// Project a plan's archive states into the provenance manifest's `[[archives]]` rows.
///
/// A repository served over `file://` is marked local and its URL dropped: that URL is a
/// path on the build host — for the build's own `.deb` pool, a per-run path under a
/// per-run directory — and a record whose value is being portable may not contain one, the
/// same reason the sandbox record drops a run's own working and artifact binds. Every
/// other field is kept as the resolve reported it.
fn archive_records(plan: &Plan) -> Vec<boot2deb_core::provenance::ArchiveProvenance> {
    plan.archives
        .iter()
        .enumerate()
        .map(|(index, archive)| {
            let local = archive.mirror.starts_with("file://");
            boot2deb_core::provenance::ArchiveProvenance {
                index,
                local,
                mirror: (!local).then(|| archive.mirror.clone()),
                // The plan does not say who asked for a repository. The provenance join
                // fills it in from the resolved build.
                apt_source: None,
                suite: archive.suite.clone(),
                components: archive.components.clone(),
                release_sha256: archive.release_sha256.hex().to_string(),
                date: archive.date.clone(),
                valid_until: archive.valid_until.clone(),
                signed_by: archive.signed_by.clone(),
                signing_key: archive.signing_key.clone(),
            }
        })
        .collect()
}

/// Removes a provisioned staging tree through the subordinate map on drop, so a
/// tree whose non-root files the plain caller cannot unlink never leaks — the
/// bundled delegate chain (including the `subid` `newuidmap`/`newgidmap` helpers)
/// re-enters the map to delete it. Best-effort: a removal failure is swallowed, as
/// there is nothing more to do with it in a destructor.
///
/// Held by every node that provisions such a tree: this one for the image's userland,
/// and [`crate::tryboot`] for the root it harvests the fixture kernel out of.
pub(crate) struct ProvisionedRoot(PathBuf);

impl ProvisionedRoot {
    /// Guard the tree at `dir`, which the caller has just provisioned.
    pub(crate) fn new(dir: PathBuf) -> Self {
        ProvisionedRoot(dir)
    }
}

impl Drop for ProvisionedRoot {
    fn drop(&mut self) {
        let _ = provision::remove(&self.0);
    }
}

/// Where a transient provisioned tree goes: a directory named for the node that asked
/// (`label`), inside a private one under `scratch_dir` that this creates empty.
///
/// The private directory contains everything the node leaves on disk if it is killed:
///
/// - The tree itself.
/// - What the provisioner keeps beside a tree while it builds one: its staging copy and
///   its lock.
/// - The node's own staging.
///
/// An earlier run's is removed here, before anything new is written. `provision::ensure`
/// takes a tree that is already at its destination as finished, so a leftover would
/// otherwise become this run's rootfs. A leftover that cannot be removed is an error for
/// that reason.
///
/// The caller has `scratch_dir` to itself. `build` and `try` each lock the directory they
/// pass, so what is there belongs to a run that has ended. A tree's files belong to
/// subuids outside the caller's own, and [`reclaim_tree`](crate::sandbox::reclaim_tree)
/// removes them through the id-map that owns them.
///
/// It is private because a tree contains setuid programs owned by the calling user.
pub(crate) fn provisioned_dir(scratch_dir: &Path, label: &str) -> Result<PathBuf, EngineError> {
    let dir = scratch_dir.join(PROVISIONED_DIR);
    crate::sandbox::reclaim_tree(&dir, crate::sandbox::PublicationLock::Keep)?;
    crate::sandbox::private_dir(&dir)?;
    Ok(dir.join(label))
}

/// The directory [`provisioned_dir`] keeps under a scratch tree.
const PROVISIONED_DIR: &str = "prov-rootfs";

/// A node's staged overlays and `.deb` pool, removed on drop. Every file in it belongs to
/// the caller, so a plain recursive delete reaches all of it. Best-effort: what a failure
/// leaves, the next run removes.
struct StagingDir(PathBuf);

impl Drop for StagingDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Assemble the [`Debian`] provisioner from the resolved build and options, either to
/// **resolve** a plan (`plan` is `None`) or to **install** one it was already given.
///
/// The build's [`Archive`](crate::Archive) is configured on the builder: the release
/// pocket as the primary, each further pocket as a [`Repository`] of its own, and a
/// relaxed release freshness check where a snapshot is active. The local trusted
/// `dists/` pool and the feature repositories are merged in after them. The
/// subordinate map gives the tree real ownership, the pre-install overlay is handed to
/// the provisioner's pre-configure hook, and the download cache is content-addressed
/// for reuse. All of that describes *how* a bootstrap runs and applies to both modes.
///
/// What differs is *what* it installs, and the two are mutually exclusive by the
/// library's own rule:
///
/// - **Resolving.** The base seeds the `important` variant — a full base system, unlike
///   the build sandbox's minimal one — the resolved package set and the build's
///   `extra_packages` are the includes, and the resolved excludes are dropped.
/// - **Installing.** A pinned [`Plan`] already lists every package, so the selectors
///   that would shape a resolution contradict it and are refused at `build()` with a
///   configuration error; they are omitted here rather than passed and rejected. The
///   bootstrap then fetches exactly the plan's packages by the digests it records,
///   touching neither a release nor a package index — the resolve those pay for already
///   happened.
///
/// Both modes configure the same repositories in the same order, which is what lets a
/// plan resolved by the first be installed by the second: a planned package refers to its
/// archive as an index into that list.
///
/// The provisioner borrows nothing from the caller — its progress sink is bound
/// per call by [`Debian::observe`] — so it is a `Debian<'static>` that outlives
/// every observed run.
fn build_debian(
    ib: ImageBuild,
    opts: &RootfsOptions,
    local_url: &str,
    feature_repos: Vec<Repository>,
    deb_cache: &Path,
    preinstall: &Path,
    plan: Option<Plan>,
) -> Result<Debian, EngineError> {
    let ImageBuild { build, image } = ib;
    let arch = build.arch.debian_arch();

    let b = Debian::builder(&image.suite)
        .architecture(arch)
        .identity_map(IdentityMap::Subordinate)
        // Every maintainer script runs under the lock's epoch, so the system accounts
        // the install creates record its day in `/etc/shadow` rather than the day the
        // bootstrap ran, as the default account [`customize`] creates already does.
        // An epoch past `i64` is not a time any lock records; saturating is the reading
        // the tar export's clamp gives it too.
        .source_date_epoch(i64::try_from(opts.source_date_epoch).unwrap_or(i64::MAX))
        .cache_dir(deb_cache)
        .pre_configure_overlay(preinstall)
        // A feature repository can be published at any URL its vendor chose, and the
        // library's own client speaks no TLS — so the transport is boot2deb's to
        // supply. See [`ArchiveFetch`].
        .fetcher(ArchiveFetch::new());
    // Every pocket of the suite, at the image's own components: what the solve may
    // install is what the booted board's apt offers.
    let mut b = opts.archive.configure(b, &image.components, opts.keyring)?;
    b = match plan {
        Some(plan) => b.plan(plan),
        None => b
            .base_priority(Priority::Important)
            .include(image.rootfs_packages.iter().cloned())
            .include(opts.extra_packages.iter().cloned())
            .exclude(image.rootfs_exclude.iter().cloned()),
    };

    // The build's own `.deb`s: a trusted `file://` pool, apt's `[trusted=yes]`.
    let local = Repository::builder(&image.suite)
        .mirror(local_url)
        .components(["main"])
        .trust_unsigned(true)
        .name(LOCAL_REPO_NAME)
        .build()
        .map_err(|e| EngineError::Bootstrap {
            context: "configure the local .deb repository".into(),
            message: cage_message(&e),
        })?;
    b = b.repository(local);
    for repo in feature_repos {
        b = b.repository(repo);
    }

    b.build().map_err(|e| EngineError::Bootstrap {
        context: format!("configure the {} {} bootstrap", build.arch, image.suite),
        message: cage_message(&e),
    })
}

/// Build a signed [`Repository`] per resolved feature apt source (e.g. Jellyfin),
/// each verified against its own keyring and containing its own suite/components, so
/// an out-of-mirror app resolves in the provisioner's closure. Each writes its own
/// `/etc/apt/sources.list.d/<name>.list` into the finished rootfs.
///
/// The source's `name` is passed through verbatim, because resolution already held it
/// to the portable file-name stem a repository name accepts. Reducing an
/// out-of-set name to a legal one instead would not be safer: the map is not
/// injective, so two sources resolution accepted as distinct could land on one
/// `sources.list.d` entry, and the repository whose line lost would be absent from the
/// finished image with its packages already installed. An unusable name is rejected
/// where it is authored.
pub(crate) fn feature_repositories(
    apt_sources: &[AptRepo],
) -> Result<Vec<Repository>, EngineError> {
    apt_sources
        .iter()
        .map(|repo| {
            Repository::builder(&repo.source.suite)
                .mirror(&repo.source.uri)
                .components(repo.source.components.iter().cloned())
                .keyring(&repo.keyring)
                .name(&repo.source.name)
                .build()
                .map_err(|e| EngineError::Bootstrap {
                    context: format!("configure feature repository {}", repo.source.name),
                    message: cage_message(&e),
                })
        })
        .collect()
}

/// The rootfs cache key: the plan's solved set plus the two staged overlay trees'
/// content, the local-repo `.deb`s' content, the feature repositories, the
/// interpreter that configures the tree, and the customize step. Keying on the *solved*
/// set is what makes a hit safe — a moved mirror resolves a different plan, hence a
/// different key, and rebuilds.
///
/// `program` and `customize_env` are what [`customize`] runs and the value it is given, not a list drawn up for the key.
/// The step writes parts of the tree from resolved config rather than from a staged file,
/// and the overlay fingerprints cannot see them. A build that took the account out of a
/// group, or moved its rootfs partition, would otherwise be served the older tree.
fn rootfs_key(
    ib: ImageBuild,
    opts: &RootfsOptions,
    plan: &Plan,
    preinstall: &Path,
    overlay: &Path,
    program: &str,
    customize_env: &[(String, String)],
) -> Result<crate::signature::Signature, EngineError> {
    let ImageBuild { build, image } = ib;
    let solved = plan_solved(plan)?;
    let mut overlay_fp = Vec::new();
    for (stage, dir) in [("overlay", overlay), ("overlay-pre", preinstall)] {
        overlay_fp.extend(
            rootcache::dir_fingerprints(dir)?
                .into_iter()
                .map(|record| format!("{stage}\0{record}")),
        );
    }
    let repo_fp = rootcache::file_fingerprints(opts.repo_debs)?;
    let apt_fp = apt_source_records(opts.apt_sources)?;
    let arch = build.arch.to_string();
    let customize: Vec<String> = customize_env
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect();
    Ok(rootcache::cache_key(&rootcache::CacheKeyInputs {
        solved: &solved,
        overlay: &overlay_fp,
        repo_debs: &repo_fp,
        apt_sources: &apt_fp,
        arch: &arch,
        suite: &image.suite,
        components: &image.components.join(","),
        customize: &customize,
        customize_sha256: &crate::blobs::sha256_hex(program.as_bytes()),
        interpreter: opts.interpreter_id,
        source_date_epoch: opts.source_date_epoch,
    }))
}

/// One cache-key record per feature apt repository: the source's identity plus the
/// *content* of the keyring it is verified against.
///
/// Both halves reach the image directly — [`feature_repositories`] hands each to the
/// provisioner, which writes its `sources.list.d` entry and its keyring into the
/// finished tree — so a re-pointed URI or a rotated key changes what the image contains
/// without moving a single package version. Fields are NUL-separated for the same
/// reason [`rootcache::dir_fingerprints`] does it: no value can forge a field boundary.
///
/// A keyring that cannot be read is an error, not a skipped record: the CLI resolved
/// and existence-checked the path, so a failure here means the build is about to
/// verify a repository against a keyring it does not have.
fn apt_source_records(sources: &[AptRepo]) -> Result<Vec<String>, EngineError> {
    sources
        .iter()
        .map(|repo| {
            let bytes =
                std::fs::read(&repo.keyring).map_err(|s| EngineError::io(&repo.keyring, s))?;
            let source = repo.source;
            Ok(format!(
                "{}\0{}\0{}\0{}\0{}",
                source.name,
                source.uri,
                source.suite,
                source.components.join(" "),
                crate::blobs::sha256_hex(&bytes),
            ))
        })
        .collect()
}

/// The plan's packages as `name version arch sha256` lines — the solved set folded into
/// the cache key. Order-insensitive there.
fn plan_solved(plan: &Plan) -> Result<Vec<String>, EngineError> {
    Ok(crate::manifest::packages(plan)?
        .iter()
        .map(|p| format!("{} {} {} {}", p.name, p.version, p.architecture, p.sha256))
        .collect())
}

/// Write the content-pinned manifest from the resolved plan, the lock's
/// `[rootfs].manifest`.
fn write_plan_manifest(plan: &Plan, out: &Path, step: &Step) -> Result<(), EngineError> {
    let count = crate::manifest::write(ROOTFS_MANIFEST_HEADER, plan, out)?;
    step.log(format!(
        "wrote solved manifest ({count} packages, sha256-pinned from the plan) to {}",
        out.display()
    ));
    Ok(())
}

/// The apt sources files and keyring copies the bootstrap wrote for the distribution's
/// own archive, which the image's deb822 sources replace: the release pocket's
/// `sources.list`, and each further pocket's entry and keyring.
///
/// A feature repository's entry is not among them. It is the image's only record of
/// that repository, and the board updates from it.
fn apt_replaced(archive: &crate::Archive) -> Vec<String> {
    std::iter::once("/etc/apt/sources.list".to_string())
        .chain(archive.pocket_entries())
        .collect()
}

/// Customize the provisioned tree: lay the post-install overlay in with
/// [`provision::CopyIn`], then run the account, kernel-`postinst.d`, l10n, and
/// depthcharge steps as commands in a subordinate cage over the finished tree.
///
/// The copy is the mirror of [`export_rootfs_tar`]'s [`Export`]: both enter the
/// subordinate map, one to write the tree at the ownership it intends and one to read it
/// back. No host tool is on this path — the same posture the filesystem write and the
/// bootstrap hold to.
///
/// The customize program runs with `env`, from [`customize_env`]. That includes the
/// rootfs build's `SOURCE_DATE_EPOCH`.
/// `mkinitramfs` then stamps the initrd's members with it and builds with single-threaded
/// compression, and `useradd` records it as the new account's last password change.
fn customize(
    rootfs: &Path,
    overlay: &Path,
    image: &ResolvedImage,
    env: &[(String, String)],
    step: &Step,
) -> Result<(), EngineError> {
    // Lay the customize overlay (layer trees + generated config) into the rootfs
    // through the same subordinate map the tree was provisioned under, so each entry
    // is created at the ownership the rootfs intends: the copy forks a child into the
    // map and reads each source id *backwards* through it, so a caller-owned staged
    // file is created as root inside — and a file the host stores at `100000 + n` would be created
    // as uid n, which is the thing a caller-side `cp` structurally cannot express.
    // A directory already in the rootfs is kept and descended into; a file or symlink
    // at an existing path is replaced.
    step.log("laying the customize overlay into the provisioned rootfs");
    let report = provision::CopyIn::new(overlay, rootfs)
        .identity_map(IdentityMap::Subordinate)
        .run()
        .map_err(|e| EngineError::Bootstrap {
            context: "lay the customize overlay into the rootfs".into(),
            message: cage_message(&e),
        })?;
    // A device node or socket the copy could not create is not something these trees
    // hold — they are git-tracked config, and the runtime supplies its own `/dev` — so
    // a non-empty list means the staged tree gained something unexpected, and a rootfs
    // quietly missing a file it was told to include is exactly the failure the report
    // exists to prevent. Fail rather than log it past.
    if !report.skipped.is_empty() {
        let listed = report
            .skipped
            .iter()
            .map(|entry| format!("{} ({})", entry.path.display(), entry.kind))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(EngineError::Bootstrap {
            context: "lay the customize overlay into the rootfs".into(),
            message: format!(
                "the staged overlay holds {} entry/entries the copy cannot create, so the \
                 rootfs would be missing them: {listed}",
                report.skipped.len()
            ),
        });
    }

    // Run the target-side config in one cage over the rootfs (rootfs = `/`), under
    // the same subordinate map the tree was built with. Target binaries
    // (`useradd`, `run-parts`, `depthchargectl`) run directly, or via the host's
    // `qemu-user` binfmt when cross-arch — as the build sandbox's do.
    step.log("running the target-chroot customize steps in a cage");
    run_customize_cage(rootfs, env, step)?;
    check_initrd(
        rootfs,
        image.initramfs_generator,
        &image.initramfs_modules,
        step,
    )
}

/// The target-side initrd report program: one committed POSIX `sh` file, like
/// [`CUSTOMIZE`], that prints what the built initrd contains in the tagged-line grammar
/// [`InitrdReport`] parses. It reports and
/// never judges. The rules are [`coverage`](boot2deb_core::initramfs::coverage) and
/// [`missing_builtin_firmware`](boot2deb_core::initramfs::missing_builtin_firmware).
const INITRD_REPORT: &str = include_str!("customize/initrd-report.sh");

/// Fail the build unless the initrd the customize step built contains what the kernel
/// needs from it before the root mounts.
///
/// It runs after [`CUSTOMIZE`], which built the initrd and, on a depthcharge board,
/// signed it into the kernel partition. A failure here means neither ships. Two checks,
/// neither of which a generator makes:
///
/// - **Built-in drivers' firmware**, on every image. A file a built-in driver declares
///   and the image contains has to be in the initrd, since the driver probes from it.
///   Both generators install such a file, so its absence is a generator that skipped
///   it, which otherwise shows only on hardware.
/// - **The image's [`initramfs_modules`](ResolvedImage::initramfs_modules)**, where it
///   lists any. `initramfs-tools` drops a listed name it cannot find without a word,
///   and dracut logs it as an error and still exits 0. A module in the initrd that
///   declares firmware the initrd does not hold is reported as a warning, since a
///   driver's declarations name alternatives. An empty list leaves the generator to
///   select modules on its own, and the build declared nothing to hold it to.
fn check_initrd(
    rootfs: &Path,
    generator: InitramfsGenerator,
    modules: &[String],
    step: &Step,
) -> Result<(), EngineError> {
    let report = initrd_report(rootfs, generator, !modules.is_empty())?;

    let missing = boot2deb_core::initramfs::missing_builtin_firmware(&report);
    if !missing.is_empty() {
        return Err(EngineError::InitrdBuiltinFirmwareMissing {
            kernel: report.kernel,
            missing: missing
                .iter()
                .map(|m| format!("{} ({})", m.module, m.firmware.join(", ")))
                .collect(),
        });
    }
    let held = report
        .builtin_firmware
        .iter()
        .filter(|(_, file)| report.image_firmware.contains(file))
        .count();
    step.log(format!(
        "the initramfs for kernel {} holds all {held} firmware file(s) its built-in \
         drivers declare and the image contains",
        report.kernel
    ));

    if modules.is_empty() {
        return Ok(());
    }
    let verdict = boot2deb_core::initramfs::coverage(modules, &report);
    for missing in &verdict.missing_firmware {
        step.log(format!(
            "warning: initramfs module {} declares firmware the initrd does not hold: {}",
            missing.module,
            missing.firmware.join(", ")
        ));
    }
    if !verdict.complete() {
        return Err(EngineError::InitramfsModulesMissing {
            kernel: report.kernel,
            modules: verdict.missing,
        });
    }
    step.log(format!(
        "the initramfs for kernel {} covers all {} listed module(s): {} in the initrd, \
         {} built into the kernel",
        report.kernel,
        modules.len(),
        verdict.in_initrd.len(),
        verdict.built_in.len()
    ));
    Ok(())
}

/// What the initrd built in `rootfs` contains: [`run_initrd_report`]'s output, parsed.
pub(crate) fn initrd_report(
    rootfs: &Path,
    generator: InitramfsGenerator,
    module_firmware: bool,
) -> Result<InitrdReport, EngineError> {
    InitrdReport::parse(&run_initrd_report(rootfs, generator, module_firmware)?)
        .map_err(|message| EngineError::InitrdReport { message })
}

/// Run [`INITRD_REPORT`] in a cage rooted at the customized `rootfs` and return what it
/// printed. The same profile and subordinate map as [`run_customize_cage`], because it
/// reads the tree that cage wrote. `generator` is the one that built the initrd, and
/// picks the program that lists it. `module_firmware` asks for each initrd module's
/// declared firmware, which runs `modinfo` once per module.
fn run_initrd_report(
    rootfs: &Path,
    generator: InitramfsGenerator,
    module_firmware: bool,
) -> Result<String, EngineError> {
    let context = || "report on the built initrd".to_string();
    let cage = crate::sandbox::baseline(rootfs)
        .identity_map(IdentityMap::Subordinate)
        .command("sh")
        .args(["-c", INITRD_REPORT])
        .env("B2D_INITRAMFS_GENERATOR", generator.package())
        .env(
            "B2D_INITRD_MODULE_FIRMWARE",
            if module_firmware { "yes" } else { "no" },
        )
        .current_dir("/")
        .build()
        .map_err(|source| EngineError::Sandbox {
            context: context(),
            source,
        })?;
    let output = cage.output().map_err(|source| EngineError::Sandbox {
        context: context(),
        source,
    })?;
    if !output.status.success() {
        return Err(EngineError::CommandFailed {
            command: "sh".into(),
            context: context(),
            status: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    String::from_utf8(output.stdout).map_err(|_| EngineError::InitrdReport {
        message: "the report is not valid UTF-8".into(),
    })
}

/// The target-side customize program: one committed POSIX `sh` file, byte-identical for
/// every build.
///
/// **Nothing this build resolved is interpolated into it.** Every value arrives through
/// the environment ([`customize_env`]), so a hostname containing a newline or a board
/// profile spelling a heredoc delimiter cannot change what runs — it can only be a wrong
/// value in a right program. That is the same split
/// [`core::expect`](boot2deb_core::expect) and the on-image selftest runner use, and it
/// is what makes the program reviewable as a file rather than as the output of six
/// `format!` calls: `shellcheck` reads it, a diff shows what changed, and the tests below
/// drive these exact bytes through `dash`.
const CUSTOMIZE: &str = include_str!("customize/customize.sh");

/// The environment [`CUSTOMIZE`] runs under, from the resolved build: the `B2D_*`
/// values the program reads, and `SOURCE_DATE_EPOCH` for the tools it runs.
///
/// Every entry is a value, never syntax. The absent cases are the empty string rather
/// than a missing variable, because the script runs under `set -u` and a branch on
/// `[ -n "$X" ]` reads better than one on whether a variable exists at all: an image
/// that authorizes nobody, generates no locale, or boots from a raw gap takes the empty
/// string and the script's own `if` decides.
///
/// The program itself never reads `SOURCE_DATE_EPOCH`. `mkinitramfs`, `useradd` and
/// `mkimage` do, which is why it is set for the whole run rather than passed as a value.
fn customize_env(image: &ResolvedImage, inputs: &CustomizeInputs) -> Vec<(String, String)> {
    let CustomizeInputs {
        boot,
        partitions,
        apt_replaced,
        source_date_epoch,
    } = *inputs;
    let depthcharge_board = match boot {
        Some(BootConfig::Depthcharge { board, .. }) => board,
        _ => "",
    };
    // Chosen by the image's time client. The drop-in that bounds the unit is staged with
    // the overlay, from the same value.
    let wait = crate::rootfs::clock_wait(image.time_client);
    vec![
        ("B2D_USER".into(), image.user.clone()),
        // One absolute path per line. Each is built from a validated suite name, so
        // none contains a newline and the split on the other side is unambiguous.
        ("B2D_APT_REPLACED".into(), apt_replaced.join("\n")),
        ("B2D_SUDOERS".into(), image.sudo.sudoers_spec().to_string()),
        // One key per line, exactly as authored. Resolution guarantees each entry is a
        // single well-formed `authorized_keys` line, which is what makes the join
        // unambiguous.
        (
            "B2D_AUTHORIZED_KEYS".into(),
            image.ssh_authorized_keys.join("\n"),
        ),
        // Comma-separated, which is the form `usermod -aG` takes. Resolution
        // guarantees no entry contains a comma, so the join is unambiguous; empty when
        // the account is to get its login group and nothing else.
        ("B2D_GROUPS".into(), image.groups.join(",")),
        // One absolute path per line, each a constant of this crate's.
        (
            "B2D_INITRAMFS_STUBS".into(),
            crate::rootfs::initramfs_stubs(image.initramfs_generator).join("\n"),
        ),
        (
            "B2D_INITRAMFS_STUB_LOG".into(),
            crate::rootfs::INITRAMFS_STUB_LOG.to_string(),
        ),
        ("B2D_TIMEZONE".into(), image.timezone.clone()),
        ("B2D_CLOCK_WAIT_UNIT".into(), wait.unit.to_string()),
        (
            "B2D_CLOCK_WAIT_WANTED_BY".into(),
            wait.wanted_by.to_string(),
        ),
        ("B2D_CLOCK_WAIT_PROGRAM".into(), wait.program.to_string()),
        // A flag, not the list: the script only asks whether `locale-gen` was given
        // anything to do, and the list itself gets into the image through
        // `/etc/locale.gen` in the pre-install overlay.
        (
            "B2D_LOCALES_GENERATED".into(),
            if image.locales_generate.is_empty() {
                String::new()
            } else {
                "1".to_string()
            },
        ),
        (
            "B2D_DEPTHCHARGE_BOARD".into(),
            depthcharge_board.to_string(),
        ),
        // The armed form — `enable-system-hooks = True` — which the build-time config in
        // the pre-install overlay deliberately is not: during the build the hooks must
        // not hunt the build host's disks.
        (
            "B2D_DEPTHCHARGE_CONFIG".into(),
            if depthcharge_board.is_empty() {
                String::new()
            } else {
                config::depthcharge_config(depthcharge_board, true)
            },
        ),
    ]
    .into_iter()
    .chain(boot_env(image, partitions))
    .chain([("SOURCE_DATE_EPOCH".into(), source_date_epoch.to_string())])
    .collect()
}

/// What [`customize_env`] takes beyond the resolved image: the values the rootfs node
/// was handed or derived for this build.
#[derive(Clone, Copy)]
struct CustomizeInputs<'a> {
    /// The boot-method configuration the rootfs generates (depthcharge's board profile).
    boot: Option<BootConfig<'a>>,
    /// The partitions the image node will write ([`Partitions`]).
    partitions: &'a Partitions,
    /// The bootstrap's own apt sources files, which the image's deb822 sources replace.
    apt_replaced: &'a [String],
    /// The rootfs build's `SOURCE_DATE_EPOCH`.
    source_date_epoch: u64,
}

/// The GRUB module that reads the rootfs's filesystem
/// ([`ROOTFS_FS_KIND`](crate::image::ROOTFS_FS_KIND)): GRUB's `ext2` driver reads
/// ext2, ext3 and ext4 alike.
const GRUB_ROOTFS_MODULE: &str = "ext2";

/// The values [`CUSTOMIZE`] writes the boot files from. `B2D_BOOT_VOLUME_MOUNT` is
/// where the boot volume is mounted on the board, the empty string when the image has
/// none. The `B2D_GRUB_*` and `B2D_ROOTFS_*` values install GRUB under the `efi`
/// loader: the architecture's GRUB names and the rootfs partition the image node will
/// write. Each is the empty string under any other loader, which is what skips the step.
///
/// The partition values reach GRUB's core image and update-grub's menu, which the tree
/// keeps.
fn boot_env(image: &ResolvedImage, partitions: &Partitions) -> Vec<(String, String)> {
    let efi = image.loader.as_ref().and_then(|l| l.efi());
    let value =
        |f: &dyn Fn(&boot2deb_core::model::ResolvedEfi) -> String| efi.map(f).unwrap_or_default();
    vec![
        (
            "B2D_BOOT_VOLUME_MOUNT".into(),
            partitions
                .boot_volume
                .map(|(kind, _)| kind.mount_point().to_string())
                .unwrap_or_default(),
        ),
        (
            "B2D_GRUB_PLATFORM".into(),
            value(&|e| e.arch.grub_platform.to_string()),
        ),
        (
            "B2D_GRUB_PACKAGE".into(),
            value(&|e| e.arch.grub_package.to_string()),
        ),
        (
            "B2D_GRUB_REMOVABLE".into(),
            value(&|e| e.arch.removable_file.to_string()),
        ),
        (
            "B2D_GRUB_FILE".into(),
            value(&|e| e.arch.grub_file.to_string()),
        ),
        (
            "B2D_GRUB_FS_MODULE".into(),
            value(&|_| GRUB_ROOTFS_MODULE.to_string()),
        ),
        (
            "B2D_ROOTFS_PARTITION".into(),
            value(&|_| partitions.rootfs_index.to_string()),
        ),
        (
            "B2D_ROOTFS_PARTUUID".into(),
            value(&|_| partitions.rootfs_partuuid.to_string()),
        ),
        (
            "B2D_ROOTFS_FS_UUID".into(),
            value(&|_| partitions.rootfs_fs_uuid.hyphenated().to_string()),
        ),
    ]
}

/// Run [`CUSTOMIZE`] in a subordinate-mapped cage rooted at `rootfs`, streaming its
/// output to `step`. Customize needs no network, and the profile's
/// isolated network gives it none.
///
/// It runs under the same [`baseline`](crate::sandbox::baseline) profile as the package
/// stages, and adds only the subordinate map its ownership-preserving tree needs. The
/// maintainer scripts it runs are sensitive to `LC_ALL`, `TZ`, and `DEBIAN_FRONTEND`,
/// and the profile declares all three — so what they see is the environment the image's
/// provenance records. The `B2D_*` entries are this run's own, applied over the
/// profile's.
fn run_customize_cage(
    rootfs: &Path,
    env: &[(String, String)],
    step: &Step,
) -> Result<(), EngineError> {
    let mut builder = crate::sandbox::baseline(rootfs)
        .identity_map(IdentityMap::Subordinate)
        .command("sh")
        .args(["-c", CUSTOMIZE])
        .current_dir("/");
    for (key, value) in env {
        builder = builder.env(key, value);
    }
    let cage = builder.build().map_err(|source| EngineError::Sandbox {
        context: "customize the rootfs".into(),
        source,
    })?;
    let mut observer = StepObserver::new(step);
    let status = cage
        .run_with(&mut observer)
        .map_err(|source| EngineError::Sandbox {
            context: "customize the rootfs".into(),
            source,
        })?;
    observer.flush();
    if status.success() {
        Ok(())
    } else {
        Err(EngineError::CommandFailed {
            command: "sh".into(),
            context: "customize the rootfs".into(),
            status: status.code(),
            stderr: observer.stderr_tail(),
        })
    }
}

/// Export the provisioned tree to the ownership-preserving `tar` the image node
/// formats. [`Export`] re-enters the subordinate map, so the on-host offset ids
/// round-trip to the ids the rootfs intends, and the setcap `security.*` xattrs and
/// setgid ownerships come through. Everything under `/dev` is left out — see the
/// filter below — as are device nodes anywhere, which the export never includes.
///
/// `source_date_epoch` is the `SOURCE_DATE_EPOCH` upper bound: each member's mtime is
/// recorded as `min(mtime, epoch)`, pulling the bootstrap's wall-clock stamps down
/// to the epoch.
fn export_rootfs_tar(
    rootfs: &Path,
    tarball: &Path,
    source_date_epoch: u64,
    step: &Step,
) -> Result<(), EngineError> {
    step.log(format!(
        "exporting ownership-preserving rootfs tar to {}",
        tarball.display()
    ));
    let file = std::fs::File::create(tarball).map_err(|s| EngineError::io(tarball, s))?;
    let writer = std::io::BufWriter::new(file);
    let mut export = Export::new(rootfs).identity_map(IdentityMap::Subordinate);
    // Everything under /dev is left out of the archive: the kernel mounts devtmpfs over
    // /dev at boot, so an image needs the mount point and nothing inside it. The rule
    // lives here rather than in the image formatter because it is a statement about what
    // this artifact contains, and the export is where the tree is read.
    //
    // The path an entry is offered under is absolute inside the tree -- `/dev`, not
    // `./dev` -- and comparing it as a `Path` matches whole components, so `/devices` is
    // not `/dev`. Excluding a directory excludes its subtree, so naming `/dev`'s children
    // is enough and the mount point itself is the one entry kept.
    let dev = Path::new("/dev");
    export = export.filter(move |entry| entry.path() == dev || !entry.path().starts_with(dev));

    // The tar encoder applies the clamp as it writes: under the subordinate map the
    // provisioned files sit at ids the host user cannot set times on, so the encoder
    // is the one place that can pull an mtime down to the epoch.
    export = export.clamp_mtime(i64::try_from(source_date_epoch).unwrap_or(i64::MAX));
    export.write_to(writer).map_err(|e| EngineError::Bootstrap {
        context: "export the rootfs tar".into(),
        message: cage_message(&e),
    })
}

#[cfg(test)]
mod tests {
    use boot2deb_core::model::ResolvedBuild;

    /// The image half of a fixture build. Every fixture here resolves a shipped image
    /// recipe, so the axis is there; the unwrap states that rather than threading an
    /// `Option` through every assertion.
    fn image_of(build: &boot2deb_core::ResolvedBuild) -> &boot2deb_core::ResolvedImage {
        pair_of(build).image
    }

    /// The same fixture build as an [`ImageBuild`] pair, for the stages that take one.
    fn pair_of(build: &boot2deb_core::ResolvedBuild) -> boot2deb_core::ImageBuild<'_> {
        build.as_image().expect("the fixture recipes build images")
    }
    use super::*;

    /// The partitions every customize test hands over: the raw-gap layout, seed then
    /// rootfs.
    const PARTITIONS: Partitions = Partitions {
        rootfs_partuuid: crate::image::PartUuid::Gpt(uuid::Uuid::nil()),
        rootfs_fs_uuid: uuid::Uuid::nil(),
        rootfs_index: 2,
        boot_volume: None,
    };

    /// The customize inputs a test passes alongside a resolved image.
    fn inputs(boot: Option<BootConfig<'static>>) -> CustomizeInputs<'static> {
        CustomizeInputs {
            boot,
            partitions: &PARTITIONS,
            apt_replaced: &[],
            source_date_epoch: 1_790_347_034,
        }
    }
    use boot2deb_core::distro::TimeClient;
    use boot2deb_core::model::{AptSource, InitramfsCompress, SudoPolicy};
    use boot2deb_core::{resolve_recipe, ConfigRoot, Overrides};
    use std::process::Command;

    fn repo_root() -> ConfigRoot {
        ConfigRoot::new(
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .ancestors()
                .nth(2)
                .unwrap()
                .to_path_buf(),
        )
    }

    /// The media-accel build (includes ffmpeg-rk et al. + depthcharge is absent).
    fn rk1() -> ResolvedBuild {
        resolve_recipe(
            &repo_root(),
            "turing-rk1/media-accel-forky",
            &Overrides::default(),
        )
        .unwrap()
    }

    /// A depthcharge board with a distro kernel.
    fn c201() -> ResolvedBuild {
        resolve_recipe(&repo_root(), "asus-c201/forky", &Overrides::default()).unwrap()
    }

    /// A minimal plan document standing in for one [`Debian::resolve`] would return, so
    /// the pinned-install configuration is exercisable with no archive to resolve
    /// against. One archive and one package is enough: what is under test is which
    /// *settings* the installing provisioner contains, not what it would install.
    fn sample_plan(suite: &str, architecture: &str) -> Plan {
        Plan::parse_document(&format!(
            "Format: ferroday-cage-plan 3\n\
             Kind: whole-root\n\
             Suite: {suite}\n\
             Architecture: {architecture}\n\
             \n\
             Archive: 0\n\
             Mirror: https://deb.debian.org/debian\n\
             Suite: {suite}\n\
             Components: main\n\
             Release-SHA256: {zeros}\n\
             Signed-By:\n\
             Signing-Key:\n\
             \n\
             Package: base-files\n\
             Version: 13\n\
             Architecture: {architecture}\n\
             SHA256: {zeros}\n\
             Filename: pool/main/b/base-files/base-files_13_{architecture}.deb\n\
             Archive: 0\n",
            zeros = "0".repeat(64),
        ))
        .expect("the document is well-formed")
    }

    /// Options standing in for a build's, containing only what [`build_debian`] reads:
    /// the archive and its keyring, the excludes/includes, and the paths. The rest is
    /// the struct's own shape.
    fn sample_options<'a>(
        archive: &'a crate::Archive,
        keyring: &'a Path,
        dir: &'a Path,
        identity: &'a boot2deb_core::provenance::SystemIdentity,
    ) -> RootfsOptions<'a> {
        RootfsOptions {
            repo_debs: &[],
            overlay_dirs: &[],
            preinstall_overlay_dirs: &[],
            boot_config: None,
            gpu_firmware: &[],
            image_identity: identity,
            partitions: Partitions {
                rootfs_partuuid: crate::image::PartUuid::Gpt(uuid::Uuid::nil()),
                rootfs_fs_uuid: uuid::Uuid::nil(),
                rootfs_index: 2,
                boot_volume: None,
            },
            out_dir: dir,
            stem: "sample",
            scratch_dir: dir,
            keyring,
            interpreter_id: None,
            manifest_out: dir,
            pinned_plan: None,
            archive,
            extra_packages: &[],
            cache_dir: None,
            refresh: false,
            apt_sources: &[],
            source_date_epoch: 1_790_347_034,
        }
    }

    /// A stand-in system identity: [`build_debian`] never reads it, and the options
    /// struct requires one.
    fn sample_identity() -> boot2deb_core::provenance::SystemIdentity {
        use boot2deb_core::provenance::{IdentityImage, IdentityKernel, SystemIdentity};
        SystemIdentity {
            version: 1,
            image: IdentityImage {
                device: "sample".into(),
                description: "sample".into(),
                arch: "arm64".into(),
                soc: "sample".into(),
                boot_method: "rockchip-rkbin".into(),
                board: None,
                bl31: Some("rkbin".into()),
                distro: "debian".into(),
                suite: "forky".into(),
                features: Vec::new(),
                layout: "combined".into(),
                loader: Some("extlinux".into()),
                hostname: "sample".into(),
            },
            kernel: IdentityKernel {
                id: "sample".into(),
                flavor: "mainline".into(),
                package: None,
                reference: None,
                commit: None,
                patch_series: Vec::new(),
            },
            pressed: None,
        }
    }

    /// The build resolves once and installs what it resolved, which the provisioner
    /// library enforces rather than trusts: a pinned plan already lists every package,
    /// so `include`, `exclude`, and `base_priority` contradict it and are refused at
    /// `build()`. Constructing the installing provisioner successfully is therefore the
    /// assertion that [`build_debian`] omits all three — and moving any of them out of
    /// the `None` arm and into the shared chain fails this test rather than a build ten
    /// minutes in.
    ///
    /// The resolving provisioner is built from the same options in the same test, so the
    /// two modes have to differ *only* in that: a change that broke the resolving
    /// configuration would fail here too.
    #[test]
    fn the_installing_provisioner_drops_the_selectors_its_pinned_plan_replaces() {
        let build = rk1();
        let tmp = tempfile::tempdir().unwrap();
        let (archive, _) = crate::bootstrap::test_archive("forky");
        let keyring = crate::bootstrap::test_keyring();
        let identity = sample_identity();
        let opts = sample_options(&archive, &keyring, tmp.path(), &identity);
        let deb_cache = tmp.path().join("debs");
        let preinstall = tmp.path().join("overlay-pre");
        let local_url = "file:///nonexistent/localrepo";

        // The build resolves excludes, so the resolving mode really does include a
        // selector the pinned mode must drop — without that this test would pass
        // vacuously.
        assert!(
            !image_of(&build).rootfs_exclude.is_empty(),
            "the fixture must exercise the selectors the pinned mode omits"
        );
        build_debian(
            pair_of(&build),
            &opts,
            local_url,
            Vec::new(),
            &deb_cache,
            &preinstall,
            None,
        )
        .expect("the resolving provisioner contains the selectors");

        let plan = sample_plan(&image_of(&build).suite, build.arch.debian_arch());
        build_debian(
            pair_of(&build),
            &opts,
            local_url,
            Vec::new(),
            &deb_cache,
            &preinstall,
            Some(plan),
        )
        .expect("a pinned plan is refused alongside include/exclude/base_priority");
    }

    /// A plan document is what a `reproduce` run is handed, so the read has to accept
    /// what a build writes — round-tripped here through the real renderer rather than
    /// against a hand-written string, which would only prove the fixture parses.
    #[test]
    fn a_published_plan_document_reads_back_as_the_plan_that_wrote_it() {
        let plan = sample_plan("forky", "arm64");
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("sample.plan");
        std::fs::write(&path, plan.to_document().unwrap()).unwrap();

        let step = Step::start(&|_| {}, "test");
        let (read_back, document) = read_pinned_plan(&path, &step).unwrap();
        assert_eq!(read_back, plan, "the replayed plan is the published one");
        assert_eq!(
            document,
            std::fs::read_to_string(&path).unwrap(),
            "the document is preserved verbatim, not re-rendered"
        );
    }

    /// The published document is what a reader of the artifact set opens, so the one
    /// row naming a build-host path has to be the one row that does not ship as
    /// resolved. The external mirror is untouched, because it is a location anyone can
    /// open.
    #[test]
    fn the_published_plan_drops_the_local_pool_path_and_keeps_every_other_mirror() {
        let plan = Plan::parse_document(&format!(
            "Format: ferroday-cage-plan 3\n\
             Kind: whole-root\n\
             Suite: forky\n\
             Architecture: arm64\n\
             \n\
             Archive: 0\n\
             Mirror: https://deb.debian.org/debian\n\
             Suite: forky\n\
             Components: main\n\
             Release-SHA256: {zeros}\n\
             Signed-By:\n\
             Signing-Key:\n\
             \n\
             Archive: 1\n\
             Mirror: file:///home/someone/build/cache/provisioner-pool-4242\n\
             Suite: forky\n\
             Components: main\n\
             Release-SHA256: {zeros}\n\
             Signed-By:\n\
             Signing-Key:\n\
             \n\
             Package: base-files\n\
             Version: 13\n\
             Architecture: arm64\n\
             SHA256: {zeros}\n\
             Filename: pool/main/b/base-files/base-files_13_arm64.deb\n\
             Archive: 1\n",
            zeros = "0".repeat(64),
        ))
        .expect("the document is well-formed");

        let published = published_plan(&plan);
        assert_eq!(
            published.archives[0].mirror,
            "https://deb.debian.org/debian"
        );
        assert_eq!(published.archives[1].mirror, PUBLISHED_POOL_URL);
        let document = published.to_document().unwrap();
        assert!(
            !document.contains("/home/someone"),
            "the build-host path reached the shipped document:\n{document}"
        );

        // The plan the node installs from is untouched, and the package still identifies
        // its archive by the index the repository list is sliced with.
        assert!(plan.archives[1].mirror.contains("provisioner-pool-4242"));
        assert_eq!(published.packages[0].archive, 1);

        // The row still reads as the local pool it is, which is what the provenance
        // projection keys on.
        let rows = archive_records(&published);
        assert!(rows[1].local, "the redacted pool stopped reading as local");
        assert_eq!(rows[1].mirror, None);
        assert!(!rows[0].local);
    }

    /// The provenance rows are the manifest's account of what the packages were selected
    /// from. Three properties decide whether that account is portable: a `file://`
    /// repository is the build host's own, so its path must not reach the record; an
    /// unsigned repository must read as unsigned rather than as unrecorded; and the
    /// certificate and the key that signed under it are recorded as the two separate
    /// facts they are.
    #[test]
    fn the_archive_rows_drop_a_build_host_path_and_keep_an_empty_signer() {
        let plan = Plan::parse_document(&format!(
            "Format: ferroday-cage-plan 3\n\
             Kind: whole-root\n\
             Suite: forky\n\
             Architecture: arm64\n\
             \n\
             Archive: 0\n\
             Mirror: https://deb.debian.org/debian\n\
             Suite: forky\n\
             Components: main non-free-firmware\n\
             Release-SHA256: {zeros}\n\
             Date: Sun, 02 Aug 2026 08:12:34 UTC\n\
             Signed-By: B8B80B5B623EAB6AD8775C45B7C5D7D6350947F8\n\
             Signing-Key: 4CB50190207B4758A3F73A796ED0E7B82643E131\n\
             \n\
             Archive: 1\n\
             Mirror: file:///build-host/cache/provisioner-pool-4242\n\
             Suite: forky\n\
             Components: main\n\
             Release-SHA256: {zeros}\n\
             Signed-By:\n\
             Signing-Key:\n",
            zeros = "0".repeat(64),
        ))
        .unwrap();
        let rows = archive_records(&plan);

        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].index, 0);
        assert!(!rows[0].local);
        assert_eq!(
            rows[0].mirror.as_deref(),
            Some("https://deb.debian.org/debian")
        );
        assert_eq!(rows[0].components, ["main", "non-free-firmware"]);
        // The certificate primary, which is what `blobs/keyrings/*.fingerprints` pins,
        // and the subkey that made the signature — recorded side by side, because a
        // certificate rotating its signing subkey moves the second and not the first.
        assert_eq!(
            rows[0].signed_by,
            ["B8B80B5B623EAB6AD8775C45B7C5D7D6350947F8"]
        );
        assert_eq!(
            rows[0].signing_key,
            ["4CB50190207B4758A3F73A796ED0E7B82643E131"]
        );

        assert_eq!(rows[1].index, 1);
        assert!(
            rows[1].local,
            "a file:// repository is the build host's own"
        );
        assert_eq!(
            rows[1].mirror, None,
            "a per-run path on this machine must not reach the record"
        );
        assert!(
            rows[1].signed_by.is_empty() && rows[1].signing_key.is_empty(),
            "an unsigned repository is recorded as unsigned, in both fields"
        );
    }

    /// The digest recorded is of the file, not of a re-rendering of the plan it
    /// contains — which is what keeps it comparable against a document written by a
    /// library version that had fields this one would re-emit elsewhere.
    #[test]
    fn the_plan_record_digests_the_published_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("sample.plan");
        let document = sample_plan("forky", "arm64").to_document().unwrap();
        std::fs::write(&path, &document).unwrap();

        let record = read_plan_record(&path).unwrap();
        assert_eq!(record.sha256, crate::blobs::sha256_hex(document.as_bytes()));
        assert_eq!(record.archives.len(), 1);
    }

    /// A source name is passed to the `sources.list.d` stem as authored, and one
    /// that is not a portable stem fails the build of the repository rather than
    /// being folded into a legal-looking neighbour. Resolution rejects such a name
    /// first; this is the backstop at the boundary that writes the file.
    #[test]
    fn a_feature_repository_takes_its_name_verbatim_or_fails() {
        // The shipped keyring: the provisioner parses a repository's keyring when it
        // builds one and refuses a keyring holding no key it can verify with, so the
        // name is only reached past a real one.
        let keyring = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .unwrap()
            .join("blobs/keyrings/jellyfin.gpg");
        let source = AptSource {
            name: "jellyfin".into(),
            uri: "https://repo.jellyfin.org/debian".into(),
            suite: "trixie".into(),
            components: vec!["main".into()],
            signed_by: "jellyfin.gpg".into(),
        };
        let build = |source: &AptSource| {
            feature_repositories(&[AptRepo {
                source,
                keyring: keyring.clone(),
            }])
        };
        assert!(build(&source).is_ok());

        for bad in ["my repo/x", "..", "a:b"] {
            let err = build(&AptSource {
                name: bad.into(),
                ..source.clone()
            })
            .expect_err("a name that is not a portable stem must not build a repository");
            assert!(
                err.to_string().contains(bad),
                "the failure names the offending value, got: {err}"
            );
        }
    }

    #[test]
    fn an_apt_source_record_covers_its_identity_and_its_keyring_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let keyring = tmp.path().join("jellyfin.gpg");
        std::fs::write(&keyring, b"KEY-ONE").unwrap();
        let source = AptSource {
            name: "jellyfin".into(),
            uri: "https://repo.jellyfin.org/debian".into(),
            suite: "trixie".into(),
            components: vec!["main".into()],
            signed_by: "jellyfin.gpg".into(),
        };
        let record = |source: &AptSource| {
            apt_source_records(&[AptRepo {
                source,
                keyring: keyring.clone(),
            }])
            .unwrap()
        };
        let base = record(&source);

        // Every field of the source's identity is in the tree's sources entry, so
        // each one moves the record.
        for changed in [
            AptSource {
                name: "jellyfin-unstable".into(),
                ..source.clone()
            },
            AptSource {
                uri: "https://mirror.invalid/jellyfin".into(),
                ..source.clone()
            },
            AptSource {
                suite: "forky".into(),
                ..source.clone()
            },
            AptSource {
                components: vec!["main".into(), "unstable".into()],
                ..source.clone()
            },
        ] {
            assert_ne!(base, record(&changed), "{changed:?} must move the record");
        }

        // And the keyring is folded by content, not by path: a rotated key at the same
        // filename is a different image.
        std::fs::write(&keyring, b"KEY-TWO").unwrap();
        assert_ne!(
            base,
            record(&source),
            "a rotated keyring must move the record"
        );

        // A build whose features contribute no repository folds nothing at all.
        assert!(apt_source_records(&[]).unwrap().is_empty());
    }

    /// A value the customize environment contains, by name.
    fn env_of(pairs: &[(String, String)], key: &str) -> String {
        pairs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
            .unwrap_or_else(|| panic!("{key} is not in the customize environment"))
    }

    /// The shipped bytes must parse as POSIX `sh`, because the only thing between them
    /// and a rootfs is the target's `/bin/sh` — and a syntax error there fails a
    /// multi-hour build at the last step. `sh -n` on the *committed file* rather than on
    /// one build's rendering, which is the whole of what the constant now provides.
    #[test]
    fn the_customize_program_is_valid_posix_shell() {
        let mut child = Command::new("sh")
            .arg("-n")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("sh is available on any unix test host");
        std::io::Write::write_all(child.stdin.as_mut().unwrap(), CUSTOMIZE.as_bytes()).unwrap();
        drop(child.stdin.take());
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "the customize program is not valid shell:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// **No build value is ever syntax.** Every variable the program reads is a `B2D_*`
    /// one the environment supplies, and the environment supplies exactly those — so a
    /// hostname containing a newline, or a board profile spelling a heredoc delimiter,
    /// cannot change what runs.
    ///
    /// Both directions matter: a `B2D_*` the program reads and the environment does not
    /// set is an unbound variable under `set -u`, and one the environment sets and the
    /// program does not read is a value that is silently unused.
    #[test]
    fn every_value_the_program_reads_comes_from_the_environment() {
        let env = customize_env(image_of(&rk1()), &inputs(None));
        let supplied: std::collections::BTreeSet<&str> = env
            .iter()
            .map(|(k, _)| k.as_str())
            .filter(|k| k.starts_with("B2D_"))
            .collect();

        let mut read = std::collections::BTreeSet::new();
        for (idx, _) in CUSTOMIZE.match_indices("$B2D_") {
            let tail = &CUSTOMIZE[idx + 1..];
            let end = tail
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .unwrap_or(tail.len());
            read.insert(&tail[..end]);
        }
        assert!(
            !read.is_empty(),
            "the program reads no B2D_ variable at all"
        );
        assert_eq!(
            read, supplied,
            "the program's variables and the environment's must be the same set"
        );
    }

    /// Every value the customize step receives moves the rootfs key, and so does the hash
    /// of a package. The step is what writes the account's groups, among others, and no
    /// other part of the key sees them.
    ///
    /// Each variable is changed in turn, so one the key left out would be named here.
    #[test]
    fn every_customize_value_and_package_hash_moves_the_rootfs_key() {
        let build = rk1();
        let (archive, _) = crate::bootstrap::test_archive("forky");
        let keyring = crate::bootstrap::test_keyring();
        let identity = sample_identity();
        let tmp = tempfile::tempdir().unwrap();
        let opts = sample_options(&archive, &keyring, tmp.path(), &identity);
        let ib = build.as_image().unwrap();
        let plan = sample_plan("forky", "arm64");
        let absent = tmp.path().join("no-overlay");
        let key = |plan: &Plan, env: &[(String, String)]| {
            rootfs_key(ib, &opts, plan, &absent, &absent, CUSTOMIZE, env).unwrap()
        };
        let env = customize_env(image_of(&build), &inputs(None));
        let base = key(&plan, &env);
        assert_eq!(base, key(&plan, &env), "the same inputs key alike");
        for i in 0..env.len() {
            let mut changed = env.clone();
            changed[i].1.push('x');
            assert_ne!(base, key(&plan, &changed), "{} is not in the key", env[i].0);
        }

        let edited = format!("{CUSTOMIZE}\n");
        assert_ne!(
            base,
            rootfs_key(ib, &opts, &plan, &absent, &absent, &edited, &env).unwrap(),
            "the customize program is not in the key"
        );

        // The account taken out of its groups, which nothing but the environment says.
        let mut ungrouped = build.clone();
        ungrouped.image.as_mut().unwrap().groups.clear();
        assert_ne!(
            base,
            key(&plan, &customize_env(image_of(&ungrouped), &inputs(None)))
        );

        // One version, other bytes: what a repository that republishes serves.
        let document = plan.to_document().unwrap();
        let sha = format!("\nSHA256: {}", "0".repeat(64));
        assert_eq!(document.matches(&sha).count(), 1, "{document}");
        let republished =
            Plan::parse_document(&document.replace(&sha, &format!("\nSHA256: {}", "1".repeat(64))))
                .unwrap();
        assert_ne!(base, key(&republished, &env));
    }

    /// Everything a killed run leaves is gone before the next one writes, including the
    /// provisioner's hidden staging copy, and the directory is the owner's alone.
    #[test]
    fn a_provisioned_dir_starts_empty_and_private() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = provisioned_dir(tmp.path(), "image").unwrap();
        assert!(!dir.exists(), "the provisioner needs an absent destination");
        let parent = dir.parent().unwrap().to_path_buf();
        for left in [
            "image/usr/bin",
            ".image.staging/usr/bin",
            "staging/localrepo",
        ] {
            std::fs::create_dir_all(parent.join(left)).unwrap();
        }
        std::fs::write(parent.join("image.lock"), "").unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(provisioned_dir(tmp.path(), "image").unwrap(), dir);
        assert_eq!(std::fs::read_dir(&parent).unwrap().count(), 0);
        let mode = std::fs::metadata(&parent).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    /// The tools the program runs read the lock's epoch rather than the wall clock:
    /// `mkinitramfs` stamps the initrd with it and `useradd` records it as the new
    /// account's last password change.
    #[test]
    fn the_customize_run_receives_the_lock_epoch() {
        let env = customize_env(image_of(&rk1()), &inputs(None));
        assert_eq!(env_of(&env, "SOURCE_DATE_EPOCH"), "1790347034");
    }

    /// No image ships a per-machine identity generated at build time. SSH host keys
    /// are removed, and the D-Bus machine ID becomes a link to `/etc/machine-id`,
    /// which ships empty. A real file there would be adopted by systemd as the
    /// machine ID of every board flashed from the image.
    #[test]
    fn the_customize_program_ships_no_build_time_machine_identity() {
        assert!(CUSTOMIZE.contains("rm -f /etc/ssh/ssh_host_*"));
        assert!(CUSTOMIZE.contains("ln -sf /etc/machine-id /var/lib/dbus/machine-id"));
    }

    /// The image's apt trusts the keyring the debian-archive-keyring package installs.
    /// The bootstrap's own copy of the keyring boot2deb supplied is dropped: the image's
    /// sources.list does not name it, and no package upgrade would ever rotate it.
    #[test]
    fn the_customize_program_drops_the_bootstraps_keyring_copy() {
        assert!(CUSTOMIZE.contains("rm -f /usr/share/keyrings/fcage-archive-keyring.gpg"));
    }

    /// Cage-native, and the account is created *locked*: the per-image password is
    /// spliced into `/etc/shadow` at image assembly, which is what keeps the provisioned
    /// tree cacheable across images built from one build point.
    #[test]
    fn the_customize_program_is_cage_native_and_leaves_the_account_locked() {
        assert!(
            !CUSTOMIZE.contains("chroot"),
            "cage-native: the rootfs is /"
        );
        assert!(
            !CUSTOMIZE.contains("$rootfs"),
            "cage-native: no host-side rootfs prefix"
        );
        assert!(!CUSTOMIZE.contains("chpasswd"));
        assert!(!CUSTOMIZE.contains("passwd -e"));
        assert!(CUSTOMIZE.contains(r#"useradd -m -s /bin/bash "$B2D_USER""#));
        // The groups are resolved config, so the script uses the variable and never
        // a group: a build that wants `audio` must be able to get it without this
        // constant changing.
        assert!(CUSTOMIZE.contains(r#"usermod -aG "$B2D_GROUPS" "$B2D_USER""#));
        assert!(
            !CUSTOMIZE.contains("video,render"),
            "the group list is config, not a constant in the script"
        );
    }

    /// The dracut branch of [`INITRD_REPORT`] reads `lsinitrd`'s `ls -l` listing down to
    /// the paths `3cpio --list` prints for the same initrd. The fixture is a cut of a
    /// real listing, resolute's dracut over the RK1's 7.3 kernel, keeping its header,
    /// its rules, directories, modules and links verbatim; the expected paths are that
    /// initrd's own `3cpio --list` lines for the same members. Over the whole listing
    /// the two agreed on all 1800 members.
    #[test]
    fn the_dracut_lister_reduces_a_real_lsinitrd_listing_to_its_paths() {
        use std::io::Write;
        const FILTER: &str = r"/^[-dl][-rwxsStT]{9} /{s/^([^ ]+ +){8}//; s/ -> .*$//; p;}";
        assert!(
            INITRD_REPORT.contains(&format!("sed -n -E '{FILTER}'")),
            "the report's dracut branch contains the filter under test"
        );
        if !crate::hosttool::require(&["sed"]) {
            return;
        }
        let filter = |listing: &str| {
            let mut sed = Command::new("sed")
                .args(["-n", "-E", FILTER])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            sed.stdin
                .take()
                .unwrap()
                .write_all(listing.as_bytes())
                .unwrap();
            let out = sed.wait_with_output().unwrap();
            assert!(out.status.success());
            String::from_utf8(out.stdout).unwrap()
        };
        assert_eq!(
            filter(include_str!("testdata/lsinitrd-resolute.txt")),
            include_str!("testdata/lsinitrd-resolute.paths")
        );
        // A device node's size column is a `major, minor` pair. That initrd has none,
        // so this line is written for the purpose, in the listing's own columns.
        assert_eq!(
            filter("crw-r--r--   1 root     root       5,   1 Nov  1  2025 dev/console\n"),
            ""
        );
    }

    /// The initramfs placeholders are removed *before* the hooks run, so the one
    /// initrd the image ships is the one built here — after the overlay and after the
    /// depmod hook, which is the first point it can be built right. The script lists
    /// none of them: the list is the generator's, one path per line.
    #[test]
    fn the_placeholders_are_dropped_before_the_kernel_hooks_run() {
        let removed = CUSTOMIZE
            .find(r#"printf '%s\n' "$B2D_INITRAMFS_STUBS" | while IFS= read -r stub; do"#)
            .expect("the placeholders are removed");
        let hooks = CUSTOMIZE
            .find(r#"run-parts --exit-on-error --arg="$kver" /etc/kernel/postinst.d"#)
            .expect("the hooks run");
        assert!(removed < hooks, "removal precedes the hooks");
        assert!(
            !CUSTOMIZE.contains("/usr/local/sbin/"),
            "the paths are the caller's"
        );
        let mut build = rk1();
        for generator in [
            boot2deb_core::distro::InitramfsGenerator::InitramfsTools,
            boot2deb_core::distro::InitramfsGenerator::Dracut,
        ] {
            build.image.as_mut().unwrap().initramfs_generator = generator;
            let env = customize_env(image_of(&build), &inputs(None));
            assert_eq!(
                env_of(&env, "B2D_INITRAMFS_STUBS")
                    .lines()
                    .collect::<Vec<_>>(),
                crate::rootfs::initramfs_stubs(generator)
            );
            assert_eq!(
                env_of(&env, "B2D_INITRAMFS_STUB_LOG"),
                crate::rootfs::INITRAMFS_STUB_LOG
            );
        }
    }

    /// Every image enables its time client's wait unit, so `time-sync.target` means what
    /// the distribution's maintenance jobs already assume it means. Without it nothing
    /// starts that target, and the `After=time-sync.target` ordering on apt-daily,
    /// logrotate and e2scrub is inert — they run against whatever the clock says at
    /// boot, which on an RTC-less board is stale.
    #[test]
    fn every_image_enables_the_bounded_clock_wait() {
        // The link `systemctl enable` would write, from values the build chose. Enabled
        // from the customize program, which runs *after* the time client's package is
        // installed: a `.wants` symlink staged in an overlay would be in place before
        // that package, where `deb-systemd-helper` may still apply the unit's preset.
        assert!(CUSTOMIZE.contains(
            r#"ln -sf "$unit" "/etc/systemd/system/$B2D_CLOCK_WAIT_WANTED_BY.wants/$B2D_CLOCK_WAIT_UNIT""#
        ));
        assert!(
            CUSTOMIZE.contains(r#"unit="/usr/lib/systemd/system/$B2D_CLOCK_WAIT_UNIT""#)
                && CUSTOMIZE.contains(r#"[ -f "$unit" ]"#),
            "assert the unit exists rather than enabling a name that does not"
        );
        // The staged drop-in is inert if the unit is missing, and cannot run if its
        // program is.
        assert!(CUSTOMIZE.contains(r#"[ -x "$B2D_CLOCK_WAIT_PROGRAM" ]"#));

        // Each unit goes where its own `[Install]` section puts it, read from the
        // packages: systemd-timesyncd's `WantedBy=sysinit.target`, chrony's
        // `WantedBy=multi-user.target`.
        for (client, unit, wanted_by, program) in [
            (
                TimeClient::SystemdTimesyncd,
                "systemd-time-wait-sync.service",
                "sysinit.target",
                "/usr/bin/timeout",
            ),
            (
                TimeClient::Chrony,
                "chrony-wait.service",
                "multi-user.target",
                "/usr/bin/chronyc",
            ),
        ] {
            let mut build = rk1();
            build.image.as_mut().unwrap().time_client = client;
            let env = customize_env(image_of(&build), &inputs(None));
            assert_eq!(env_of(&env, "B2D_CLOCK_WAIT_UNIT"), unit, "{client}");
            assert_eq!(
                env_of(&env, "B2D_CLOCK_WAIT_WANTED_BY"),
                wanted_by,
                "{client}"
            );
            assert_eq!(env_of(&env, "B2D_CLOCK_WAIT_PROGRAM"), program, "{client}");
        }
    }

    /// The account policy is in the image as resolved: the sudoers spec the build
    /// chose, and the keys the config authorized, in order.
    #[test]
    fn the_customize_env_contains_the_resolved_account_policy() {
        const ED25519: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBl5Nn9dY/aLK4WVQ5c4tYlYCkkC1J3Ry+d0nc3TgtDe operator@workstation";
        const RSA: &str = "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAAAEQDBwsPExcbHyMnKy8zNzs/Q laptop";

        // The shipped default: a prompting sudo, and nobody authorized by key. sudo
        // takes the *last* matching rule, so a stray NOPASSWD beside it would not be
        // inert — and there is nowhere for one to be, since the program writes exactly
        // this value once.
        let plain = customize_env(image_of(&rk1()), &inputs(None));
        assert_eq!(env_of(&plain, "B2D_SUDOERS"), "ALL");
        assert_eq!(env_of(&plain, "B2D_AUTHORIZED_KEYS"), "");

        let build = resolve_recipe(
            &repo_root(),
            "turing-rk1/forky",
            &Overrides {
                sudo: Some(SudoPolicy::Nopasswd),
                ssh_authorized_keys: Some(vec![ED25519.to_string(), RSA.to_string()]),
                ..Default::default()
            },
        )
        .unwrap();
        let env = customize_env(image_of(&build), &inputs(None));
        // `nopasswd` writes the no-prompt spec.
        assert_eq!(env_of(&env, "B2D_SUDOERS"), "NOPASSWD: ALL");
        // Both keys, one per line, in the order the config lists them.
        assert_eq!(
            env_of(&env, "B2D_AUTHORIZED_KEYS"),
            format!("{ED25519}\n{RSA}")
        );

        // sshd's StrictModes refuses a key it can reach through a group-writable path,
        // so the directory mode, the file mode, and the ownership are all required —
        // and the `.ssh` directory is made after `useradd -m` has created the home it
        // sits in. Reversed, `install -d` would create a root-owned /home/<user> and
        // `useradd -m` would then decline to populate or chown it.
        assert!(CUSTOMIZE.contains(r#"install -d -m 0700 "/home/$B2D_USER/.ssh""#));
        assert!(CUSTOMIZE.contains(r#"chmod 0600 "/home/$B2D_USER/.ssh/authorized_keys""#));
        // The account's login group, whose name is the target's to decide, read back
        // with `id -gn`. uutils' chown, Ubuntu's, ignores a trailing colon's group.
        assert!(CUSTOMIZE
            .contains(r#"chown -R "$B2D_USER:$(id -gn "$B2D_USER")" "/home/$B2D_USER/.ssh""#));
        assert!(
            !CUSTOMIZE.contains("$B2D_USER:$B2D_USER"),
            "the group name must not be guessed"
        );
        assert!(
            !CUSTOMIZE.contains(r#""$B2D_USER": "#),
            "a trailing colon leaves the group as root under uutils"
        );
        let useradd = CUSTOMIZE
            .find("useradd -m")
            .expect("the account is created");
        let ssh_dir = CUSTOMIZE.find("install -d").expect("the .ssh dir is made");
        assert!(
            useradd < ssh_dir,
            "the home must exist before .ssh goes in it"
        );
    }

    /// The keys, written by the program's own line. What has to hold is that the file
    /// `sshd` reads contains the authored bytes **verbatim** — no expansion, no
    /// word-splitting, nothing executed — whatever a key's comment contains.
    ///
    /// The line is lifted out of the committed program rather than restated here, so
    /// this exercises the bytes that ship. It is the one place the old generated form
    /// could go wrong and this one structurally cannot: the keys arrive in the
    /// environment, and `printf '%s\n' "$X"` has no quoting left to get wrong.
    #[test]
    fn a_hostile_authorized_key_is_written_verbatim_and_never_run() {
        // Every metacharacter that would matter in an unquoted context, plus the
        // delimiter the old generated heredoc used, as a comment word.
        let hostile = "ssh-ed25519 AAAAB3NzaC1yc2EA $(touch /pwned) `id` 'x' \"y\" \
                       $HOME ${PATH} \\ BOOT2DEB_AUTHORIZED_KEYS";
        let plain = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBl5Nn9dY/aLK4WVQ5c4tYlYCkkC1J3Ry+d0nc3TgtDe second@key";

        let write_line = CUSTOMIZE
            .lines()
            .find(|l| l.contains("printf '%s\\n' \"$B2D_AUTHORIZED_KEYS\""))
            .expect("the program writes the keys with printf");

        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home/tester");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        // The same line, with the program's own path expression pointed at the fixture.
        let rooted = write_line.replace(
            r#""/home/$B2D_USER/.ssh/authorized_keys""#,
            &format!(r#""{}/.ssh/authorized_keys""#, home.display()),
        );
        let status = Command::new("sh")
            .arg("-eu")
            .arg("-c")
            .arg(&rooted)
            .env("B2D_AUTHORIZED_KEYS", format!("{hostile}\n{plain}"))
            .env("HOME", "/should-not-appear")
            .status()
            .expect("sh runs");
        assert!(status.success(), "the line runs:\n{rooted}");

        let written = std::fs::read_to_string(home.join(".ssh/authorized_keys")).unwrap();
        assert_eq!(written, format!("{hostile}\n{plain}\n"));
        assert!(
            !tmp.path().join("pwned").exists() && !std::path::Path::new("/pwned").exists(),
            "a command substitution in a comment must not have run"
        );
    }

    /// The depthcharge tail: build the signed kernel partition, prove it is bootable,
    /// and arm the on-device kernel hooks. Every check guards a failure that is silent
    /// on the serial-console-less hardware.
    #[test]
    fn the_depthcharge_tail_verifies_before_it_ships() {
        for expected in [
            "depthchargectl build",
            "vbutil_kernel --verify",
            "systemctl is-enabled depthcharge-tools.service",
        ] {
            assert!(CUSTOMIZE.contains(expected), "the tail runs {expected}");
        }

        let env = customize_env(
            image_of(&c201()),
            &inputs(Some(BootConfig::Depthcharge {
                board: "speedy",
                cmdline: "console=tty1 ro",
                initramfs_compress: InitramfsCompress::Xz,
            })),
        );
        assert_eq!(env_of(&env, "B2D_DEPTHCHARGE_BOARD"), "speedy");
        // Armed — unlike the build-time config in the pre-install overlay, which must
        // not let the hooks hunt the build host's disks.
        assert!(env_of(&env, "B2D_DEPTHCHARGE_CONFIG").contains("enable-system-hooks = True"));

        // A raw-gap board takes the early exit instead: no board, so no tail.
        let raw = customize_env(image_of(&rk1()), &inputs(None));
        assert_eq!(env_of(&raw, "B2D_DEPTHCHARGE_BOARD"), "");
        assert_eq!(env_of(&raw, "B2D_DEPTHCHARGE_CONFIG"), "");
        assert!(
            CUSTOMIZE.contains(r#"[ -n "$B2D_DEPTHCHARGE_BOARD" ] || exit 0"#),
            "an empty board ends the program before the tail"
        );
    }

    /// The localization tail proves the two things resolution could not: a timezone
    /// missing from the target's `tzdata` leaves `/etc/localtime` dangling and the clock
    /// silently wrong, and a `locales` package that generated nothing leaves `LANG`
    /// naming an ungenerated locale.
    #[test]
    fn the_customize_program_asserts_the_l10n_config_took() {
        assert!(CUSTOMIZE.contains(r#"[ -e "/usr/share/zoneinfo/$B2D_TIMEZONE" ]"#));
        assert!(CUSTOMIZE.contains("is not in this suite's tzdata"));
        assert!(CUSTOMIZE.contains("[ -s /usr/lib/locale/locale-archive ]"));

        let env = customize_env(image_of(&rk1()), &inputs(None));
        assert_eq!(env_of(&env, "B2D_TIMEZONE"), "UTC");
        // The flag is set because the RK1 image generates locales; the check is
        // meaningless on an image that generates none, where the archive is absent by
        // design.
        assert_eq!(env_of(&env, "B2D_LOCALES_GENERATED"), "1");
    }
}
