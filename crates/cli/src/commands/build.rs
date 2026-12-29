//! `build`: drive the compile / rootfs / image pipeline from the recipe's lock.
//!
//! Reads only the lock for pinned sources, since re-pinning is `update`'s job. The
//! resolved build supplies the axes. The lock-independent image options, layout and
//! size, are the only build-time overrides. Every stage streams the structured event
//! stream, rendered for a human or as NDJSON under `--json`. Every produced artifact
//! travels on it as an [`Event::Artifact`], so both modes share one stdout contract.

use crate::args::{BuildArgs, StageArg};
use crate::artifacts::EmittedArtifacts;
use crate::builder::ConfigStamp;
use crate::clock::now_rfc3339;
use crate::commands::why_rebuild::PredictOptions;
use crate::config::{extra_debs_store, preflight_config, sources_cache, PinnedBuild, Staleness};
use crate::render::{print_event_at, print_event_json, warn, Verbosity};
use crate::sandboxes::archive_for;
use crate::timing::Timeline;
use crate::workdir::{lock_for_writing, WorkDir};
use boot2deb_core::buildrecord::{record_name, BuildRecord};
use boot2deb_core::lock::Lock;
use boot2deb_core::model::{
    ExtraDebTarget, Overrides, PasswordSource, ResolvedBuild, UserspaceTree,
};
use boot2deb_core::pins::PinKind;
use boot2deb_core::ConfigRoot;
use boot2deb_engine::event::{Event, EventSink, Step};
use boot2deb_engine::extradebs::{self, DebStore};
use boot2deb_engine::lockcheck::check_lock_for_dtb;
use boot2deb_engine::lockfile::LockFile;
use boot2deb_engine::rootfs::RepoDeb;
use boot2deb_engine::sandbox::MovedBase;
use boot2deb_engine::secret::CredentialGroup;
use patches::Patches;
use run::{BuildState, Run, Sources};
use std::path::{Path, PathBuf};

mod assemble;
mod patches;
mod provenance;
mod run;
mod save;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Run `build <recipe>...`: each point in order, through [`run()`].
///
/// One point is an ordinary build. Several share every flag, so a flag that sets one
/// point's own paths or sources is refused with them, as is `--json`, whose stream
/// contains no field saying which point an event belongs to. A failure stops the run
/// unless `keep_going`. Either way each point's outcome is in its build record, and a
/// closing table says what happened to every point, including those not reached.
pub(crate) fn run_many(
    root: &ConfigRoot,
    points: &[String],
    args: BuildArgs,
    keep_going: bool,
    json: bool,
    verbosity: Verbosity,
) -> Result<()> {
    if let [point] = points {
        return run(root, point, args, None, json, verbosity).map(|_| ());
    }
    let sources = &args.sources;
    let per_point: Vec<&str> = [
        ("--feature", !args.features.features.is_empty()),
        ("--kernel-src", sources.kernel.kernel_src.is_some()),
        ("--uboot-src", sources.uboot_src.is_some()),
        ("--tfa-src", args.tfa_src.is_some()),
        ("--userspace-src", !sources.userspace_srcs.is_empty()),
        ("--ffmpeg-base-src", sources.ffmpeg_base_src.is_some()),
        ("--kmod-src", !args.kmod_srcs.is_empty()),
        ("--blobs-dir", args.blobs_dir.is_some()),
        ("--rootfs-tar", args.rootfs_tar.is_some()),
    ]
    .into_iter()
    .filter_map(|(flag, given)| given.then_some(flag))
    .chain(args.dirs.given())
    .collect();
    if !per_point.is_empty() {
        return Err(format!(
            "{} name(s) one build point's own paths or sources, so {} cannot apply to the \
             {} points given — build that point on its own, or spell a feature selection \
             into its reference (`<recipe>+<feature>`)",
            per_point.join(", "),
            if per_point.len() == 1 { "it" } else { "they" },
            points.len()
        )
        .into());
    }
    if json {
        return Err(
            "--json streams one build's events with no field naming the point, so it takes \
             one build point per invocation"
                .into(),
        );
    }
    let mut outcomes: Vec<(String, String, String)> = Vec::with_capacity(points.len());
    let mut failed = 0usize;
    for (i, point) in points.iter().enumerate() {
        if failed > 0 && !keep_going {
            outcomes.push((point.clone(), "not run".into(), String::new()));
            continue;
        }
        println!("==> build {point} ({} of {})", i + 1, points.len());
        let started = std::time::Instant::now();
        let result = run(root, point, args.clone(), None, false, verbosity);
        let took = format!("{}s", started.elapsed().as_secs());
        match result {
            Ok(_) => outcomes.push((point.clone(), "succeeded".into(), took)),
            Err(e) => {
                eprintln!("error: {point}: {e}");
                failed += 1;
                outcomes.push((point.clone(), "failed".into(), took));
            }
        }
    }
    println!();
    let mut table = vec![vec!["point".into(), "outcome".into(), "took".into()]];
    table.extend(outcomes.into_iter().map(|(p, o, t)| vec![p, o, t]));
    crate::render::print_columns(&table);
    if failed == 0 {
        Ok(())
    } else {
        Err(format!("{failed} of {} build(s) failed", points.len()).into())
    }
}

/// Run `build <recipe>`.
///
/// `pinned_plan` is [`reproduce`](super::reproduce)'s one addition: a published plan
/// document the rootfs replays instead of resolving. Every other input is the same, so
/// the two commands share one pipeline rather than one of them being a second
/// implementation of it. `None` is an ordinary build. With it comes the lock `reproduce`
/// already has on the work dir, so this takes none of its own.
///
/// Once the point's lock has been read and its arguments fit it, the build is *accepted*,
/// and its outcome is recorded beside its artifacts ([`boot2deb_core::buildrecord`]):
/// `running` at admission, then `succeeded` or `failed` with the error it ended on. An
/// invocation refused before that, for a point with no lock or for flags the point cannot
/// take, creates and marks no directory.
pub(crate) fn run(
    root: &ConfigRoot,
    recipe: &str,
    args: BuildArgs,
    pinned_plan: Option<Replay>,
    json: bool,
    verbosity: Verbosity,
) -> Result<RunOutputs> {
    let mut record: Option<RecordFile> = None;
    let result = run_point(
        root,
        recipe,
        args,
        pinned_plan,
        json,
        verbosity,
        &mut record,
    );
    let Some(record) = record else {
        return result;
    };
    let ended = record.end(result.as_ref().err().map(|e| e.to_string()));
    match (result, ended) {
        (Ok(_), Err(e)) => Err(format!(
            "the build succeeded but its outcome could not be recorded, so nothing can \
             vouch for its artifacts: {e}"
        )
        .into()),
        (Err(e), Err(rec)) => {
            warn(format_args!(
                "the failed build's outcome could not be recorded: {rec}"
            ));
            Err(e)
        }
        (result, Ok(())) => result,
    }
}

/// What one run wrote, for the caller that judges it against another build.
#[derive(Debug, Default)]
pub(crate) struct RunOutputs {
    /// Every artifact this run emitted. Empty for an ordinary build that wrote no
    /// provenance manifest: hashing them is work only a replay has a reader for.
    pub(crate) outputs: Vec<boot2deb_core::outputs::Output>,
    /// Whether this run wrote the provenance manifest that is now in the output
    /// directory. One that a run did not write describes an earlier run.
    pub(crate) provenance: bool,
}

/// What [`reproduce`](super::reproduce) adds to a build.
#[derive(Clone, Copy)]
pub(crate) struct Replay<'a> {
    /// The published plan document the rootfs installs.
    pub(crate) plan: &'a Path,
    /// The caller's lock on the work dir, from [`lock_for_writing`]. The caller keeps it
    /// until it has read what this build wrote.
    pub(crate) lock: &'a LockFile,
}

/// The build record of one accepted build, and where it is written.
struct RecordFile {
    /// `<out_dir>/<stem>.build.toml`.
    path: PathBuf,
    /// The record as written at admission.
    record: BuildRecord,
    /// The lock on the work dir, released once the record has ended. `None` when the
    /// caller has it.
    _work: Option<LockFile>,
}

impl RecordFile {
    /// Record the admission of `point`'s build of `stage` into `out_dir`, creating it.
    /// `work` is the build's lock on the work dir, which is kept until the record ends.
    fn start(
        out_dir: &std::path::Path,
        stem: &str,
        point: &str,
        stage: StageArg,
        work: Option<LockFile>,
    ) -> Result<Self> {
        std::fs::create_dir_all(out_dir)
            .map_err(|e| format!("cannot create {} ({e})", out_dir.display()))?;
        let stage = clap::ValueEnum::to_possible_value(&stage)
            .map(|v| v.get_name().to_string())
            .unwrap_or_default();
        let file = RecordFile {
            path: out_dir.join(record_name(stem)),
            record: BuildRecord::started(point, &stage, now_rfc3339()?),
            _work: work,
        };
        file.write(&file.record)?;
        Ok(file)
    }

    /// End the record: succeeded when `error` is `None`, failed with it otherwise.
    fn end(self, error: Option<String>) -> Result<()> {
        let ended = self.record.clone().ended(now_rfc3339()?, error);
        self.write(&ended)
    }

    /// Write `record` in place of the file, atomically, so a reader never sees half of
    /// one.
    fn write(&self, record: &BuildRecord) -> Result<()> {
        boot2deb_engine::publish::write(&self.path, record.to_toml()?.as_bytes())?;
        Ok(())
    }
}

/// The group `--credentials-group` gives, resolved and checked against the builder's own
/// groups, or `None` without the flag.
///
/// Refused where the run writes no credential document: a point that builds no image,
/// one whose first-boot password is a supplied hash, or a `--stage` that does not run
/// the image stage.
///
/// # Errors
///
/// The flag cannot apply to this run, or the group is unknown or not the builder's
/// ([`CredentialGroup::resolve`]).
fn credentials_group(
    args: &BuildArgs,
    resolved: &ResolvedBuild,
    recipe: &str,
) -> Result<Option<CredentialGroup>> {
    let Some(group) = &args.credentials_group else {
        return Ok(None);
    };
    let unwritten = match resolved.image.as_ref() {
        None => Some(format!("recipe '{recipe}' builds no image")),
        Some(image)
            if !matches!(
                image.first_boot_password.source,
                PasswordSource::Generated { .. }
            ) =>
        {
            Some(format!(
                "recipe '{recipe}' supplies its first-boot password hash, so no document \
                 holds a password"
            ))
        }
        Some(_) if !matches!(args.stage, StageArg::All | StageArg::Image) => {
            Some("the --stage given does not run the image stage".to_string())
        }
        Some(_) => None,
    };
    if let Some(why) = unwritten {
        return Err(format!(
            "--credentials-group names who reads the credential document the image stage \
             writes, and {why}"
        )
        .into());
    }
    Ok(Some(CredentialGroup::resolve(group)?))
}

/// Refuse the flags that `resolved` or the chosen stage gives nothing to act on, each with
/// what would make it work. The one place `build` decides that, before any stage runs or
/// any directory is made, so no contradiction waits for the end of a long compile.
/// `userspace` is the set of trees this run compiles.
fn check_args(
    args: &BuildArgs,
    resolved: &ResolvedBuild,
    userspace: &[UserspaceTree],
    recipe: &str,
) -> Result<()> {
    let has_image = resolved.image.is_some();
    let all = args.stage == StageArg::All;
    let makes_rootfs = has_image && (all || args.stage == StageArg::Rootfs);
    let makes_image = has_image && (all || args.stage == StageArg::Image);
    let rules = [
        (
            args.rootfs_tar.is_some() && args.stage != StageArg::Image,
            "--rootfs-tar replaces the root filesystem the image stage reads, so the \
             image would not be the one this run's other stages describe — pass it with \
             `--stage image`",
        ),
        (
            args.save_manifest && !makes_rootfs,
            "--save-manifest commits the package manifest the rootfs stage solves — run \
             it with `--stage all` or `--stage rootfs`, on a recipe that builds an image",
        ),
        (
            args.save_snapshot && !(all || makes_rootfs),
            "--save-snapshot records the time of an archive this run installed from — \
             run it with `--stage all` or `--stage rootfs`",
        ),
        (
            args.save_outputs && !(all && has_image),
            "--save-outputs records every output of a whole image build — run it without \
             --stage, on a recipe that builds an image",
        ),
        (
            !args.sbom.is_empty() && !makes_image,
            "--sbom describes the image a run assembles — run it with `--stage all` or \
             `--stage image`, on a recipe that builds an image",
        ),
        (
            !args.sbom.is_empty() && args.rootfs_tar.is_some(),
            "--sbom lists the packages of a root filesystem this project built, and \
             nothing records those of a --rootfs-tar — pass one or the other",
        ),
    ];
    if let Some((_, why)) = rules.iter().find(|(refused, _)| *refused) {
        return Err((*why).into());
    }

    let boot = resolved.rkbin_boot();
    let image = resolved.image.as_ref();
    let kmods: Vec<&str> = image
        .iter()
        .flat_map(|i| &i.device_kmods)
        .map(|k| k.name.as_str())
        .collect();
    let trees: Vec<&str> = userspace.iter().map(|t| t.name.as_str()).collect();
    let mut flags = args.sources.flags(resolved, !trees.is_empty()).to_vec();
    flags.extend([
        ("--blobs-dir", args.blobs_dir.is_some(), boot.is_some()),
        (
            "--tfa-src",
            args.tfa_src.is_some(),
            resolved.compiles(&PinKind::Tfa),
        ),
        ("--kmod-src", !args.kmod_srcs.is_empty(), !kmods.is_empty()),
    ]);
    crate::sourceflags::refuse_absent(recipe, &flags)?;
    fn names(sources: &[(String, String)]) -> impl Iterator<Item = &str> {
        sources.iter().map(|(name, _)| name.as_str())
    }
    crate::sourceflags::refuse_unknown(recipe, "--kmod-src", names(&args.kmod_srcs), &kmods)?;
    // An optional tree is only compiled when asked for, and its source flag does not ask.
    if let Some(name) = names(&args.sources.userspace_srcs).find(|name| {
        !trees.contains(name)
            && image.is_some_and(|i| i.userspace.iter().any(|t| t.optional && &t.name == name))
    }) {
        return Err(format!(
            "--userspace-src names '{name}', an optional tree this run does not build — \
             add `--userspace {name}`"
        )
        .into());
    }
    crate::sourceflags::refuse_unknown(
        recipe,
        "--userspace-src",
        names(&args.sources.userspace_srcs),
        &trees,
    )
}

/// One build point's pipeline. `record` is set once the build is accepted, which is
/// what lets [`run()`] end it however this returns.
///
/// The lock is read twice, and the second read is the one that is built. The first decides
/// whether the build is accepted. The second is after the wait for the work directory,
/// which can be as long as another build, and is the one held to the config
/// ([`Staleness::Enforce`]).
fn run_point(
    root: &ConfigRoot,
    recipe: &str,
    args: BuildArgs,
    replay: Option<Replay>,
    json: bool,
    verbosity: Verbosity,
    record: &mut Option<RecordFile>,
) -> Result<RunOutputs> {
    // The two overrides change the image alone. A lock pins no geometry, so neither puts
    // the build at odds with it. Every other axis is `update`'s.
    let overrides = Overrides {
        layout: args.layout,
        image_size: args.image_size.clone(),
        ..Overrides::default()
    };
    let point = args.features.point(recipe)?;
    let mut pinned = PinnedBuild::load(root, point, &overrides, Staleness::Skip)?;
    // The arguments are checked before anything is written. A refusal here leaves no work
    // dir, and an operator's own directory unmarked.
    let compress = crate::args::image_compression(&args.compress)?;
    let userspace = pinned.userspace(&args.userspace.userspace)?;
    check_args(&args, &pinned.build, &userspace, &pinned.reference)?;
    let credentials_group = credentials_group(&args, &pinned.build, &pinned.reference)?;

    // Accepted. From here every way this run ends is recorded beside the artifacts, so a
    // check of the directory never takes the previous build's image for this one's.
    let work_dir = WorkDir::of(root, &pinned.reference, args.dirs.work.work_dir.clone());
    let work_lock = match &replay {
        // The caller has it, for longer than this run.
        Some(Replay { lock: _held, .. }) => None,
        None => Some(lock_for_writing(&work_dir, json)?),
    };
    let out_dir = work_dir.out_dir(args.dirs.out_dir.clone());
    pinned.reread_lock(root)?;
    *record = Some(RecordFile::start(
        &out_dir,
        &pinned.stem,
        &pinned.reference,
        args.stage,
        work_lock,
    )?);
    let config_stamp = check_builder(root, args.allow_stale_builder)?;
    let assets = preflight_config(root, &pinned.build)?;
    if args.stage == StageArg::Dtb {
        // That stage compiles a source that is being edited and publishes no package, so it
        // need not match what the lock records of the kernel's configuration.
        check_lock_for_dtb(&pinned.lock, &pinned.build)?;
    } else {
        pinned.check(&assets)?;
    }
    // Before any stage runs, so a snapshot mode with no snapshot to use stops here.
    let archive = archive_for(&pinned.build, Some(&pinned.lock), args.snapshot.snapshot)?;
    if !args.save_manifest {
        check_committed_manifest(root, &pinned)?;
    }
    // What a killed run left half-written in the output directory.
    boot2deb_engine::gc::sweep_stale_outputs(&out_dir);

    let prepared = crate::sandboxes::prepare(
        root,
        &pinned.build,
        &work_dir,
        archive,
        &args.keyring,
        MovedBase::SetUp,
    )?;
    let toolchain = crate::sandboxes::host_toolchain(&pinned.build, &prepared.preflight);
    let mut env = crate::sandboxes::build_env(
        &pinned.build,
        Some(prepared.host_deb_arch),
        &prepared.archive,
        &prepared.host_archive,
        &toolchain,
        args.jobs,
    );
    env.source_cache = Some(sources_cache(root));
    let store =
        (!args.artifact_cache.no_artifact_cache).then(|| crate::config::artifact_cache(root));
    let sources = Sources::of(&args, &pinned.build)?;

    // Started before the first step, so its total covers the work outside every step.
    let timeline = Timeline::new();
    let emitted = EmittedArtifacts::default();
    // The timeline and the artifact list record the build however it is rendered. Under
    // `--json` the stream is the record of the build, so the verbosity does not filter it.
    let sink = |e: Event| {
        timeline.record(&e);
        emitted.record(&e);
        if json {
            print_event_json(&e)
        } else {
            print_event_at(verbosity, &e)
        }
    };
    let patches = Patches::resolve(root, &pinned, args.stage, &args.patches, &sink)?;
    let run = Run {
        root,
        args: &args,
        pinned: &pinned,
        assets: &assets,
        userspace: &userspace,
        compress: &compress,
        credentials_group: credentials_group.as_ref(),
        work_dir: &work_dir,
        out_dir: &out_dir,
        prepared: &prepared,
        toolchain: &toolchain,
        env: &env,
        store: store.as_deref(),
        sources: &sources,
        patches: &patches,
        replayed_plan: replay.map(|r| r.plan),
        config_stamp: config_stamp.as_ref(),
        json,
        verbosity,
        sink: &sink,
    };
    run.note(
        "build",
        format!(
            "building {} (arch {}, {} build, work {})",
            pinned.reference,
            pinned.build.arch,
            if prepared.preflight.cross_toolchain {
                "cross"
            } else {
                "native"
            },
            work_dir.display()
        ),
    );
    crate::prefetch::run(
        root,
        &pinned,
        &args,
        &PredictOptions {
            work_dir: &work_dir,
            userspace: &userspace,
            patches_path: args.patches.patches_path.as_deref(),
            artifact_store: store.clone(),
        },
        &env,
        &sink,
    )?;
    let state = run.stages()?;
    let recorded = run.write_provenance(&state, &timeline, &emitted)?;
    run.save(&state, recorded.as_deref())?;
    // Both are for a person: `--json` has the durations as events, and `--quiet` asks for
    // the artifacts alone.
    if !json && verbosity != Verbosity::Quiet {
        timeline.print();
        print_closing(&pinned, &state);
    }
    Ok(match (recorded, replay) {
        (Some(outputs), _) => RunOutputs {
            outputs,
            provenance: true,
        },
        (None, Some(_)) => RunOutputs {
            outputs: emitted.rows(state.image.as_ref().map_or(&[], |i| i.per_image.as_slice()))?,
            provenance: false,
        },
        (None, None) => RunOutputs::default(),
    })
}

/// Check that this program is the one its checkout would compile, and read the state of the
/// config tree, for the provenance manifest.
///
/// Read once, when the build is accepted: an edit during the build must not change what the
/// image says it was made from. Each doubt that is not a refusal is a warning.
///
/// # Errors
///
/// A stale program, unless `allow_stale` accepts it. It would build a good image and record
/// a commit that did not produce it.
fn check_builder(root: &ConfigRoot, allow_stale: bool) -> Result<Option<ConfigStamp>> {
    let freshness = crate::builder::freshness(root);
    if freshness.is_stale() && !allow_stale {
        return Err(format!(
            "{}\n\nBuilding now would stamp this image with a builder commit that is not \
             what produced it. Rebuild and re-run, or pass --allow-stale-builder to \
             accept the mismatch in the provenance record.",
            freshness
                .note()
                .expect("a stale verdict always contains its explanation"),
        )
        .into());
    }
    if let Some(line) = freshness.note() {
        warn(line);
    }
    let config = crate::builder::config_stamp(root);
    if let Some(line) = config.as_ref().and_then(ConfigStamp::note) {
        warn(line);
    }
    Ok(config)
}

/// Check that the package manifest committed beside the lock is the one it pins, where it
/// pins one, so the pin and the file never disagree about what a build installs.
///
/// # Errors
///
/// A pinned manifest that is missing or has other bytes.
fn check_committed_manifest(root: &ConfigRoot, pinned: &PinnedBuild) -> Result<()> {
    let Some(rootfs) = &pinned.lock.rootfs else {
        return Ok(());
    };
    let Some(pin) = &rootfs.manifest_sha256 else {
        return Ok(());
    };
    let committed = root.manifest_path(&pinned.point)?;
    // Finish a write that a killed `--save-manifest` left between its two files.
    boot2deb_engine::publish::settle(&committed, pin)?;
    if !committed.exists() {
        return Err(format!(
            "lock pins a manifest sha256 but the committed manifest {} is missing \
             — commit it (build --save-manifest) or drop the pin",
            committed.display()
        )
        .into());
    }
    boot2deb_engine::manifest::read_verified(&committed, pin)
        .map_err(|e| format!("{e}\nPin the committed file with --save-manifest"))?;
    Ok(())
}

/// What a person needs once the build is done: what the point does not do, then what to do
/// with what was built.
fn print_closing(pinned: &PinnedBuild, state: &BuildState) {
    let recipe = &pinned.reference;
    let build = &pinned.build;
    // This is the only place an operator meets the caveats without looking for them.
    if !build.caveats.is_empty() {
        println!("\ncaveats for {recipe}:");
        for caveat in &build.caveats {
            println!("  - {caveat}");
        }
    }
    let flashables = state.image.as_ref().map(|image| &image.flashables);
    let hint = flashables.map_or_else(Vec::new, |f| crate::nextstep::hint(f));
    if hint.is_empty() {
        return;
    }
    // Before the flash commands: a boot under QEMU finds a broken userland while the fix is
    // still a rebuild.
    if boot2deb_engine::tryboot::can_boot(&build.distro, build.arch) {
        println!("\nnext: boot it under QEMU first: boot2deb try {recipe}");
    }
    println!();
    for line in hint {
        println!("{line}");
    }
}

/// Materialize the locked `extra_debs` that `target` wants, verified against their
/// pinned hashes, and return their paths in the store.
///
/// One function for both consumers — the ffmpeg stage's build pool and the image's
/// local apt repo — so the two cannot disagree about which entry belongs where.
/// A set with nothing for this target stages no step at all: an empty `extra-debs`
/// step in a build that pins none would read as work that was skipped.
pub(crate) fn materialize_extra_debs(
    lock: &Lock,
    root: &ConfigRoot,
    target: ExtraDebTarget,
    sink: &dyn EventSink,
) -> Result<Vec<RepoDeb>> {
    let wanted: Vec<_> = lock
        .extra_debs
        .iter()
        .filter(|d| d.wanted_at(target))
        .cloned()
        .collect();
    if wanted.is_empty() {
        return Ok(Vec::new());
    }
    let step = Step::start(sink, "extra-debs");
    let store = DebStore::open(&extra_debs_store(root))?;
    let paths = extradebs::materialize(root, &wanted, &store, &step)?;
    step.finish();
    Ok(paths
        .into_iter()
        .zip(wanted)
        .map(|(path, pin)| RepoDeb {
            path,
            sha256: pin.sha256,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::{Cli, Command};
    use boot2deb_core::resolve_recipe;
    use clap::Parser;

    /// Parse a `build` command line into its points and flags.
    fn build_args(argv: &[&str]) -> (Vec<String>, BuildArgs, bool) {
        let cli =
            Cli::try_parse_from(std::iter::once("boot2deb").chain(argv.iter().copied())).unwrap();
        match cli.command {
            Command::Build {
                recipes,
                keep_going,
                args,
            } => (recipes, args, keep_going),
            _ => unreachable!("a build command line parses as build"),
        }
    }

    /// What [`check_args`] says to a `build` command line, against the shipped config.
    fn checked(recipe: &str, flags: &[&str]) -> std::result::Result<(), String> {
        let argv: Vec<&str> = ["build", recipe].iter().chain(flags).copied().collect();
        let (_, args, _) = build_args(&argv);
        let resolved = resolve_recipe(
            &crate::testsupport::repo_root(),
            recipe,
            &Overrides::default(),
        )
        .unwrap();
        let trees = resolved
            .image
            .as_ref()
            .map(|i| i.userspace.as_slice())
            .unwrap_or(&[]);
        let userspace = crate::config::enabled_userspace(trees, &args.userspace.userspace).unwrap();
        check_args(&args, &resolved, &userspace, recipe).map_err(|e| e.to_string())
    }

    #[test]
    fn a_flag_the_stage_or_the_point_cannot_use_is_refused() {
        let rk1 = "turing-rk1/media-accel-forky";
        for ok in [
            &["--stage", "image", "--rootfs-tar", "r.tar"][..],
            &["--stage", "rootfs", "--save-manifest", "--save-snapshot"],
            &["--save-manifest", "--save-snapshot", "--save-outputs"],
            &["--stage", "image", "--sbom", "spdx"],
            &["--kernel-src", "../linux", "--userspace-src", "mpp=../mpp"],
            &["--userspace", "libmali", "--userspace-src", "libmali=../m"],
        ] {
            assert_eq!(checked(rk1, ok), Ok(()), "{ok:?}");
        }
        for (recipe, flags, says) in [
            (rk1, &["--rootfs-tar", "r.tar"][..], "--rootfs-tar "),
            (
                rk1,
                &["--stage", "image", "--save-manifest"],
                "--save-manifest ",
            ),
            (
                rk1,
                &["--stage", "kernel", "--save-snapshot"],
                "--save-snapshot ",
            ),
            (
                rk1,
                &["--stage", "image", "--save-outputs"],
                "--save-outputs ",
            ),
            (rk1, &["--stage", "rootfs", "--sbom", "spdx"], "--sbom "),
            (
                rk1,
                &["--stage", "image", "--rootfs-tar", "r", "--sbom", "spdx"],
                "--sbom ",
            ),
            (rk1, &["--tfa-src", "../tfa"], "--tfa-src "),
            (
                rk1,
                &["--userspace-src", "mmp=../mpp"],
                "--userspace-src names 'mmp'",
            ),
            (
                rk1,
                &["--userspace-src", "libmali=../m"],
                "add `--userspace libmali`",
            ),
            (
                "rk3576-generic/loader",
                &["--save-manifest"],
                "--save-manifest ",
            ),
            (
                "rk3576-generic/loader",
                &["--kernel-src", "../l"],
                "--kernel-src ",
            ),
        ] {
            let err = checked(recipe, flags).unwrap_err();
            assert!(err.contains(says), "{flags:?}: {err}");
        }
    }

    #[test]
    fn a_refused_command_line_leaves_the_work_dir_unmarked() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        let (_, args, _) = build_args(&[
            "build",
            "turing-rk1/forky",
            "--work-dir",
            work.to_str().unwrap(),
            "--rootfs-tar",
            "r.tar",
        ]);
        run(
            &crate::testsupport::repo_root(),
            "turing-rk1/forky",
            args,
            None,
            false,
            Verbosity::Normal,
        )
        .unwrap_err();
        assert!(!work.exists());
    }

    #[test]
    fn a_flag_naming_one_points_paths_is_refused_with_several_points() {
        // Refused before any point is accepted, so nothing is built and no record is
        // written: the root here is the shipped tree and must stay untouched.
        let (points, args, keep_going) = build_args(&[
            "build",
            "turing-rk1/forky",
            "h96-max-m9/forky",
            "--work-dir",
            "/nonexistent/w",
            "--kernel-src",
            "../linux",
        ]);
        let err = run_many(
            &crate::testsupport::repo_root(),
            &points,
            args,
            keep_going,
            false,
            Verbosity::Normal,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("--kernel-src, --work-dir") && err.contains("2 points"),
            "{err}"
        );
    }

    #[test]
    fn json_takes_one_point_per_invocation() {
        let (points, args, keep_going) =
            build_args(&["build", "turing-rk1/forky", "h96-max-m9/forky"]);
        let err = run_many(
            &crate::testsupport::repo_root(),
            &points,
            args,
            keep_going,
            true,
            Verbosity::Normal,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("one build point per invocation"), "{err}");
    }

    #[test]
    fn a_point_with_no_lock_is_refused_before_admission() {
        // No lock, no build: the artifact directory a record would name is never
        // created, so a typo cannot leave a `build/<typo>/` tree behind.
        let tmp = tempfile::tempdir().unwrap();
        let (points, mut args, keep_going) = build_args(&["build", "turing-rk1/no-such-leaf"]);
        args.dirs.work.work_dir = Some(tmp.path().join("w"));
        assert!(run_many(
            &crate::testsupport::repo_root(),
            &points,
            args,
            keep_going,
            false,
            Verbosity::Normal,
        )
        .is_err());
        assert!(!tmp.path().join("w").exists());
    }

    /// `--credentials-group` resolves to a group the builder is in, and is refused
    /// wherever the run writes no credential document.
    #[test]
    fn a_credentials_group_applies_only_where_a_document_is_written() {
        let root = crate::testsupport::repo_root();
        // The process's own effective group, which `/proc/self` is owned by.
        let egid = {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata("/proc/self").unwrap().gid().to_string()
        };
        let image = resolve_recipe(&root, "turing-rk1/forky", &Overrides::default()).unwrap();
        let refusal = |argv: &[&str], resolved: &ResolvedBuild, recipe: &str| {
            let (_, args, _) = build_args(argv);
            credentials_group(&args, resolved, recipe)
                .unwrap_err()
                .to_string()
        };

        let (_, args, _) = build_args(&["build", "turing-rk1/forky"]);
        assert_eq!(
            credentials_group(&args, &image, "turing-rk1/forky").unwrap(),
            None
        );
        for argv in [
            &["build", "turing-rk1/forky", "--credentials-group", &egid][..],
            &[
                "build",
                "turing-rk1/forky",
                "--stage",
                "image",
                "--credentials-group",
                &egid,
            ],
        ] {
            let (_, args, _) = build_args(argv);
            let group = credentials_group(&args, &image, "turing-rk1/forky")
                .unwrap()
                .expect("the flag resolves a group");
            assert_eq!(group.gid().to_string(), egid);
        }

        let err = refusal(
            &[
                "build",
                "turing-rk1/forky",
                "--stage",
                "kernel",
                "--credentials-group",
                &egid,
            ],
            &image,
            "turing-rk1/forky",
        );
        assert!(err.contains("does not run the image stage"), "{err}");

        let uboot = resolve_recipe(&root, "turing-rk1/util", &Overrides::default()).unwrap();
        let err = refusal(
            &["build", "turing-rk1/util", "--credentials-group", &egid],
            &uboot,
            "turing-rk1/util",
        );
        assert!(err.contains("builds no image"), "{err}");

        let mut supplied = image.clone();
        supplied.image.as_mut().unwrap().first_boot_password.source = PasswordSource::Supplied {
            hash: boot2deb_core::crypthash::CryptHash::parse(
                "$y$j9T$gvKlIol.znHQIkCtXFT1S0$.30Z0ypfuSvsVWCFep4UYIalkRvfBr.AlJ7HbK6P8a3",
            )
            .unwrap(),
        };
        let err = refusal(
            &["build", "turing-rk1/forky", "--credentials-group", &egid],
            &supplied,
            "turing-rk1/forky",
        );
        assert!(
            err.contains("supplies its first-boot password hash"),
            "{err}"
        );

        let err = refusal(
            &[
                "build",
                "turing-rk1/forky",
                "--credentials-group",
                "boot2deb-test-no-such-group",
            ],
            &image,
            "turing-rk1/forky",
        );
        assert!(err.contains("no group"), "{err}");
    }
}
