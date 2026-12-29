//! `build`: drive the compile / rootfs / image pipeline from the recipe's lock.
//!
//! Reads only the lock for pinned sources, since re-pinning is `update`'s job. The
//! resolved build supplies the axes. The lock-independent image options, layout and
//! size, are the only build-time overrides. Every stage streams the structured event
//! stream, rendered for a human or as NDJSON under `--json`. Every produced artifact
//! travels on it as an [`Event::Artifact`], so both modes share one stdout contract.

use crate::args::{BuildArgs, StageArg};
use crate::artifacts::{check_packages, installed_by_name, published_packages};
use crate::config::{
    apt_source_keyrings, device_dts_paths, extra_debs_store, fragment_paths, kmod_local_patches,
    overlay_dirs, preflight_config, resolve_patches_source, OverlayStage, PatchesCheckout,
};
use crate::fsutil::absolutize;
use crate::render::{
    emit_artifact, emit_credential, note, print_event_at, print_event_json, Verbosity,
};
use crate::timing::Timeline;
use crate::workdir::lock_for_writing;
use boot2deb_core::hex::short;
use boot2deb_core::inventory::{role, Stage as Published, StageEntry};
use boot2deb_core::lock::{SnapshotMode, SnapshotPin};
use boot2deb_core::model::{
    ExtraDebTarget, Overrides, PasswordSource, ResolvedBoot, ResolvedBuild,
};
use boot2deb_core::press::ArtifactRole;
use boot2deb_core::series::Scope;
use boot2deb_core::{resolve_recipe, BuildPoint, ConfigRoot};
use boot2deb_engine::build::{app, ffmpeg, kernel, kmod, uboot, userspace};
use boot2deb_engine::debstore::DebStore;
use boot2deb_engine::event::{Event, Step};
use boot2deb_engine::image::{self, ImageOutput};
use boot2deb_engine::lockfile::LockFile;
use boot2deb_engine::rootfs;
use boot2deb_engine::sandbox::BuildSandbox;
use boot2deb_engine::secret::CredentialGroup;
use boot2deb_engine::{extradebs, pins};
use std::path::{Path, PathBuf};

/// Run `build <recipe>...`: each point in order, through [`run`].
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
) -> Result<(), Box<dyn std::error::Error>> {
    if let [point] = points {
        return run(root, point, args, None, json, verbosity).map(|_| ());
    }
    let per_point: Vec<&str> = [
        ("--feature", !args.features.is_empty()),
        ("--kernel-src", args.kernel_src.is_some()),
        ("--uboot-src", args.uboot_src.is_some()),
        ("--tfa-src", args.tfa_src.is_some()),
        ("--userspace-src", !args.userspace_srcs.is_empty()),
        ("--ffmpeg-base-src", args.ffmpeg_base_src.is_some()),
        ("--kmod-src", !args.kmod_srcs.is_empty()),
        ("--blobs-dir", args.blobs_dir.is_some()),
        ("--work-dir", args.work_dir.is_some()),
        ("--out-dir", args.out_dir.is_some()),
        ("--rootfs-tar", args.rootfs_tar.is_some()),
    ]
    .into_iter()
    .filter_map(|(flag, given)| given.then_some(flag))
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
) -> Result<RunOutputs, Box<dyn std::error::Error>> {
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
            eprintln!("warning: the failed build's outcome could not be recorded: {rec}");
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
    record: boot2deb_core::buildrecord::BuildRecord,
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
    ) -> Result<Self, Box<dyn std::error::Error>> {
        std::fs::create_dir_all(out_dir)
            .map_err(|e| format!("cannot create {} ({e})", out_dir.display()))?;
        let stage = clap::ValueEnum::to_possible_value(&stage)
            .map(|v| v.get_name().to_string())
            .unwrap_or_default();
        let file = RecordFile {
            path: out_dir.join(boot2deb_core::buildrecord::record_name(stem)),
            record: boot2deb_core::buildrecord::BuildRecord::started(point, &stage, now_rfc3339()),
            _work: work,
        };
        file.write(&file.record)?;
        Ok(file)
    }

    /// End the record: succeeded when `error` is `None`, failed with it otherwise.
    fn end(self, error: Option<String>) -> Result<(), Box<dyn std::error::Error>> {
        let ended = self.record.clone().ended(now_rfc3339(), error);
        self.write(&ended)
    }

    /// Write `record` in place of the file, atomically, so a reader never sees half of
    /// one.
    fn write(
        &self,
        record: &boot2deb_core::buildrecord::BuildRecord,
    ) -> Result<(), Box<dyn std::error::Error>> {
        boot2deb_engine::publish::write(&self.path, record.to_toml().as_bytes())?;
        Ok(())
    }
}

/// The wall clock as RFC 3339 UTC.
fn now_rfc3339() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    boot2deb_core::datetime::format_rfc3339(secs)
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
) -> Result<Option<CredentialGroup>, Box<dyn std::error::Error>> {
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
    userspace: &[boot2deb_core::model::UserspaceTree],
    recipe: &str,
) -> Result<(), Box<dyn std::error::Error>> {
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
    crate::sourceflags::refuse_absent(
        recipe,
        &[
            (
                "--kernel-src",
                args.kernel_src.is_some(),
                resolved.compiles_kernel(),
            ),
            ("--uboot-src", args.uboot_src.is_some(), boot.is_some()),
            ("--blobs-dir", args.blobs_dir.is_some(), boot.is_some()),
            (
                "--tfa-src",
                args.tfa_src.is_some(),
                boot.is_some_and(|b| b.bl31.tfa().is_some()),
            ),
            (
                "--userspace-src",
                !args.userspace_srcs.is_empty(),
                !trees.is_empty(),
            ),
            (
                "--ffmpeg-base-src",
                args.ffmpeg_base_src.is_some(),
                image.is_some_and(|i| i.ffmpeg.is_some()),
            ),
            ("--kmod-src", !args.kmod_srcs.is_empty(), !kmods.is_empty()),
        ],
    )?;
    fn names(sources: &[(String, String)]) -> impl Iterator<Item = &str> {
        sources.iter().map(|(name, _)| name.as_str())
    }
    crate::sourceflags::refuse_unknown(recipe, "--kmod-src", names(&args.kmod_srcs), &kmods)?;
    // An optional tree is only compiled when asked for, and its source flag does not ask.
    if let Some(name) = names(&args.userspace_srcs).find(|name| {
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
        names(&args.userspace_srcs),
        &trees,
    )
}

/// What a finished build writes back beside its recipe's lock.
struct SaveBack<'a> {
    /// `--save-outputs`: the build host's architecture and what it wrote.
    outputs: Option<(&'a str, &'a [boot2deb_core::outputs::Output])>,
    /// `--save-snapshot`: the timestamp to record.
    snapshot: Option<String>,
    /// `--save-manifest`: the solved manifest this run published, and its sha256.
    manifest: Option<(&'a Path, &'a str)>,
}

/// Write `save` into `point`'s committed files, and return a line for each thing saved
/// plus the lock file's new digest when it was rewritten. `built` is the lock this run
/// built from.
///
/// The build took long enough for an `update` to run beside it. So the lock is read again
/// under its [guard](crate::recipelock::guard), only the two fields that are this command's
/// change, and nothing is written when the pins are no longer the ones that were built.
fn save_back(
    root: &ConfigRoot,
    point: &BuildPoint,
    built: &boot2deb_core::lock::Lock,
    save: SaveBack,
) -> Result<(Vec<String>, Option<String>), Box<dyn std::error::Error>> {
    use boot2deb_engine::publish;
    let mut saved = Vec::new();
    let _guard = crate::recipelock::guard(root, point)?;
    let path = root.lock_path(point)?;
    let mut lock = crate::recipelock::read(root, point)?
        .filter(|now| crate::recipelock::same_pins(now, built))
        .ok_or_else(|| {
            format!(
                "{} was changed while this build ran, so its pins are not the ones that \
                 were built. Nothing was saved; build again to save from the new pins",
                path.display()
            )
        })?;
    if let Some((host, outputs)) = save.outputs {
        let path = root.outputs_path(point)?;
        let mut committed = match std::fs::read_to_string(&path) {
            Ok(text) => boot2deb_core::outputs::CommittedOutputs::from_toml_str(
                &text,
                &path.display().to_string(),
            )?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Default::default(),
            Err(e) => return Err(format!("read {}: {e}", path.display()).into()),
        };
        committed.record(host, outputs);
        publish::write(&path, committed.to_toml_string()?.as_bytes())?;
        saved.push(format!(
            "saved outputs : {} ({} for {host})",
            path.display(),
            committed.hosts[host].len(),
        ));
    }
    if save.snapshot.is_none() && save.manifest.is_none() {
        return Ok((saved, None));
    }
    if let Some(timestamp) = save.snapshot {
        saved.push(format!(
            "saved snapshot: {timestamp} (mode off — activate with --snapshot fallback|pin)"
        ));
        // Captured dormant (mode=off): provenance until a later `--snapshot`
        // activates it, so it never silently changes the hot path.
        lock.snapshot = Some(SnapshotPin {
            timestamp,
            mode: SnapshotMode::Off,
        });
    }
    let mut parts = Vec::new();
    if let Some((solved, digest)) = save.manifest {
        let bytes = std::fs::read(solved).map_err(|e| format!("read {}: {e}", solved.display()))?;
        if boot2deb_engine::blobs::sha256_hex(&bytes) != digest {
            return Err(format!(
                "{} was changed after the rootfs stage wrote it, so it is not saved",
                solved.display()
            )
            .into());
        }
        let pin = lock
            .rootfs
            .as_mut()
            .ok_or("the lock pins no rootfs to save a package manifest for")?;
        let committed = root.lock_sibling(point, &pin.manifest)?;
        parts.push(publish::Staged::new(&committed, &bytes)?);
        pin.manifest_sha256 = Some(digest.to_string());
        saved.push(format!(
            "saved manifest: {} (sha256 {})",
            committed.display(),
            short(digest)
        ));
    }
    publish::publish_with(&parts, || pins::write_lock(&path, &lock))?;
    saved.push(format!("updated lock  : {}", path.display()));
    Ok((saved, Some(crate::inventory::lock_digest(root, point)?)))
}

/// Publish the `.deb`s a compile stage produced as `stage`'s inventory entry under the
/// lock whose digest is `lock_sha256`, once every one of them follows the package rules
/// for `arch`.
///
/// All or nothing: one package the rules refuse leaves the stage with no entry, so none
/// of its packages gets into the local repository. Each package sits directly in
/// `out_dir`, where the rootfs stage reads it back by its recorded name and digest.
fn publish_packages(
    out_dir: &Path,
    stem: &str,
    stage: Published,
    lock_sha256: &str,
    debs: &[PathBuf],
    arch: boot2deb_core::model::Arch,
) -> Result<(), Box<dyn std::error::Error>> {
    check_packages(debs, arch)?;
    let mut rows = Vec::with_capacity(debs.len());
    for deb in debs {
        if deb.parent() != Some(out_dir) {
            return Err(format!(
                "{} is not in the output directory {}, where the {} stage stages its \
                 packages",
                deb.display(),
                out_dir.display(),
                stage.as_str()
            )
            .into());
        }
        rows.push(crate::inventory::hashed(deb, role::PACKAGE)?);
    }
    crate::inventory::publish(
        out_dir,
        stem,
        StageEntry {
            stage,
            lock_sha256: lock_sha256.to_string(),
            finished: now_rfc3339(),
            layout: None,
            external_rootfs: false,
            first_boot_password: None,
            inputs: Vec::new(),
            artifacts: rows,
        },
    )
}

/// One build point's pipeline. `record` is set once the build is accepted, which is
/// what lets [`run`] end it however this returns.
fn run_point(
    root: &ConfigRoot,
    recipe: &str,
    args: BuildArgs,
    replay: Option<Replay>,
    json: bool,
    verbosity: Verbosity,
    record: &mut Option<RecordFile>,
) -> Result<RunOutputs, Box<dyn std::error::Error>> {
    // `build` reads only the lock for pinned sources; the resolved build
    // supplies the axes. Only the lock-independent image options (layout, size) are
    // overridable here — the lock pins no image geometry. The source-pinning axes
    // (kernel/suite/features/boot-method) would mismatch the lock, so re-pinning
    // those is `update`'s job, not a build-time override.
    // A `--feature` selection is a *variant* of the recipe, which `update` must
    // already have pinned: `build` reads a lock, it never resolves one. Every derived
    // path — lock, work dir, image identity, provenance — keys off the reference, so a
    // variant build cannot land on the recipe's artifacts.
    let point = crate::config::build_point(recipe, args.features.clone())?;
    let reference = point.reference();
    let recipe = reference.as_str();
    // Every artifact this build publishes is named for the point rather than the
    // board, so several recipes can share one `--out-dir` without folding each
    // other's rootfs or bootloader into an image.
    let stem = point.artifact_stem();
    root.lock(&point)
        .map_err(|err| -> Box<dyn std::error::Error> {
            // A variant whose lock was never written is the one likely mistake here, and
            // the generic "lock not found" would leave the operator guessing that `update`
            // takes the same flags. Name the line to run.
            if point.is_variant() && root.lock_path(&point).is_ok_and(|p| !p.exists()) {
                format!(
                    "no lock for '{recipe}' — this feature selection has not been pinned yet. \
                 Run:\n    boot2deb update {} {}",
                    point.recipe(),
                    point
                        .features()
                        .iter()
                        .map(|f| format!("--feature {f}"))
                        .collect::<Vec<_>>()
                        .join(" ")
                )
                .into()
            } else {
                err.into()
            }
        })?;
    // The arguments, checked against the point before anything is written. A refusal here
    // leaves no work dir, and an operator's own directory unmarked.
    let overrides = Overrides {
        layout: args.layout,
        image_size: args.image_size.clone(),
        ..Overrides::default()
    };
    let resolved = resolve_recipe(root, recipe, &overrides)?;
    let compress = crate::args::image_compression(&args.compress)?;
    // The userspace trees this run compiles: the SoC's whole set, less the optional ones
    // `--userspace` did not name. Resolved once, so the userspace stage's layer, the
    // ffmpeg key and the provenance all read the same answer.
    let userspace = crate::config::enabled_userspace(
        resolved
            .image
            .as_ref()
            .map(|i| i.userspace.as_slice())
            .unwrap_or(&[]),
        &args.userspace,
    )?;
    check_args(&args, &resolved, &userspace, recipe)?;
    // Who besides the builder reads the credential document: a group the builder cannot
    // give a file would otherwise fail after the image is assembled.
    let credentials_group = credentials_group(&args, &resolved, recipe)?;
    // Accepted: the point exists and has a lock. From here every way this run ends is
    // recorded beside the artifacts, a refusal below included, so a check of the
    // directory never mistakes the previous build's image for this one's.
    let work_dir = crate::workdir::work_dir_for(root, recipe, args.work_dir.clone());
    // Stamped as boot2deb-owned before anything writes into it, since `clean` removes
    // only stamped work dirs, and locked against every other command that uses it.
    let work_lock = match replay {
        Some(Replay { lock: _held, .. }) => None,
        None => Some(lock_for_writing(&work_dir, json)?),
    };
    let pinned_plan = replay.map(|r| r.plan);
    // Read again under the lock: the wait can be as long as another build, and the lock
    // file can have been re-pinned in it.
    let lock = root.lock(&point)?;
    let out_dir = absolutize(
        args.out_dir
            .clone()
            .unwrap_or_else(|| work_dir.join("artifacts")),
    );
    *record = Some(RecordFile::start(
        &out_dir, &stem, recipe, args.stage, work_lock,
    )?);
    // The generation every artifact this run publishes belongs to, read once at
    // admission: the artifact inventory binds each stage's files to it, and a consumer
    // takes them only under the same lock ([`boot2deb_core::inventory`]).
    let lock_sha256 = crate::inventory::lock_digest(root, &point)?;
    // Checked before any work, because it is the one preflight whose failure is
    // otherwise invisible until the end: a stale binary compiles a perfectly good image
    // and then stamps it with a commit that is not what ran. A few `git` reads now, or a
    // wrong provenance record discovered after the compiles are paid for.
    let freshness = crate::builder::freshness(root);
    if freshness.is_stale() && !args.allow_stale_builder {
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
    // Everything the verdict has to say that is not a refusal: a builder compiled from
    // an already-dirty tree, or a mismatch the operator chose to accept. Warned rather
    // than gated, on the same footing as `--allow-manifest-drift` below — the record
    // stays honest either way, and the operator is told what it will say.
    if let Some(line) = freshness.note() {
        eprintln!("warning: {line}");
    }
    // Read once, here, so the manifest records the tree as it was when the build was
    // accepted rather than as it is tens of minutes later — an edit mid-build must not
    // retroactively change what the image claims it was built from.
    let config_stamp = crate::builder::config_stamp(root);
    if let Some(line) = config_stamp.as_ref().and_then(|stamp| stamp.note()) {
        eprintln!("warning: {line}");
    }
    // Fail fast if the config drifted since `update`: the lock's resolved-derived axes
    // (kernel id, patch series, suite, extra_debs) must still match a fresh resolve,
    // or the build would mix new resolved axes with stale pins.
    crate::config::check_lock(root, &lock, &resolved)?;
    // Validate the cheap local config invariants (image geometry, kernel-fragment
    // and apt-keyring existence) up front, so a bad layout or a missing file fails
    // before any stage runs rather than deep in the pipeline.
    preflight_config(root, &resolved)?;
    // Snapshot activation: the effective mode is `--snapshot`, else the
    // lock's captured mode, else off. Resolve the archive here so a fallback/pin
    // request with no captured snapshot fails before any stage runs.
    let snapshot_mode = args
        .snapshot
        .or(lock.snapshot.as_ref().map(|s| s.mode))
        .unwrap_or(SnapshotMode::Off);
    let archive =
        boot2deb_engine::Archive::resolve(&resolved.distro, lock.snapshot.as_ref(), snapshot_mode)?;

    // Manifest-as-input: if the lock pins a solved-manifest sha256, the
    // committed manifest beside the lock must exist and hash to it, so the pin and
    // the committed artifact never disagree. Skipped when `--save-manifest` re-pins.
    if let (false, Some(rootfs)) = (args.save_manifest, &lock.rootfs) {
        if let Some(pinned) = &rootfs.manifest_sha256 {
            let committed = root.lock_sibling(&point, &rootfs.manifest)?;
            boot2deb_engine::publish::settle(&committed, pinned)?;
            if !committed.exists() {
                return Err(format!(
                    "lock pins a manifest sha256 but the committed manifest {} is missing \
                     — commit it (build --save-manifest) or drop the pin",
                    committed.display()
                )
                .into());
            }
            let have = boot2deb_engine::manifest::digest(&committed)?;
            if &have != pinned {
                return Err(format!(
                    "committed manifest {} (sha256 {}) does not match the lock pin {} \
                     — re-run with --save-manifest to re-pin",
                    committed.display(),
                    short(&have),
                    short(pinned)
                )
                .into());
            }
        }
    }

    // The content-addressed caches — provisioner downloads and finished rootfs trees —
    // live under the work dir, so they persist across `--stage` invocations and are
    // shared by every build using this work dir.
    let cache_dir = work_dir.join("cache");
    // Downloaded `.deb`s, shared by the build sandbox's base and the image's rootfs.
    // Both provision the same suite and architecture, so their package sets overlap
    // heavily and each cached entry is content-addressed and digest-verified before
    // reuse — one cache is a smaller download, not a collision.
    let deb_cache = cache_dir.join("provisioner-debs");
    // Sweep stale `.partial` staging temps a hard-killed prior run may have left in the
    // artifact dir before the compile stages publish into it. No-op when the
    // dir does not exist yet.
    boot2deb_engine::gc::sweep_stale_outputs(&out_dir);
    let blob_cache = crate::config::blob_cache(root);
    let blobs = match &args.blobs_dir {
        Some(dir) => uboot::BlobSource::Dir(dir),
        None => uboot::BlobSource::Fetch(&blob_cache),
    };
    // Which compile nodes this build even has. Both are properties of the resolved
    // build, not of the stage flags: a distro-package kernel is installed from the
    // mirror rather than compiled, and a board whose firmware is its own (depthcharge)
    // builds no bootloader at all. Every stage below is gated on these, so an
    // inapplicable stage is skipped in a full build and named as an error when asked
    // for explicitly.
    let compiles_kernel = resolved.compiles_kernel();
    let builds_uboot = resolved.rkbin_boot().is_some();
    // The build and its image half as a pair, absent for a u-boot deliverable. Every
    // stage below the bootloader reads through it, so "this build has no rootfs" is one
    // `None` rather than a dozen fields that happen to be neutral.
    let image = resolved.as_image();
    // The board's out-of-tree modules, empty for a deliverable with no kernel to build
    // one against.
    let device_kmods = image
        .map(|ib| ib.image.device_kmods.as_slice())
        .unwrap_or(&[]);
    let kernel_src = match (
        &args.kernel_src,
        image.and_then(|ib| ib.image.kernel.compiled()),
    ) {
        (Some(s), _) => s.clone(),
        (None, Some(k)) => pins::kernel_source_url(&k.source)?,
        // Not fetched: a distro kernel has no source tree.
        (None, None) => String::new(),
    };
    let uboot_src = args.uboot_src.clone().unwrap_or_else(|| {
        resolved
            .rkbin_boot()
            .map(|b| b.uboot_source.clone())
            .unwrap_or_default()
    });
    // Read only by a build point whose BL31 is TF-A; empty otherwise, like the
    // u-boot source on a board that builds no u-boot.
    let tfa_src = args.tfa_src.clone().unwrap_or_else(|| {
        resolved
            .rkbin_boot()
            .and_then(|b| b.bl31.tfa())
            .map(|t| t.git.clone())
            .unwrap_or_default()
    });
    // The userspace/ffmpeg clone sources default to the resolved SoC-layer URLs, but
    // only exist for a media-accel build; a base build has no such sources and skips
    // those stages, so these are computed inside the stage blocks below.

    let pf = boot2deb_engine::preflight(resolved.arch);
    // Every stage past here assumes Linux, and the answer is already in hand.
    pf.ensure_can_build()?;
    // Every root a build provisions that is not the target's is provisioned for the
    // *host's* Debian architecture, so its commands run natively: the cross root
    // compiles there, and the packaging root archives payloads that may be a hundred
    // megabytes. Refused up front rather than at the first stage that needs one: a host
    // this cannot name has no architecture to provision a root at, and every deliverable
    // both compiles and packages.
    let host_deb_arch = crate::sandboxes::host_deb_arch(&pf)?;
    // The Tier-2 artifact store, unless disabled: a durable content-addressed
    // cache of the compile nodes' output `.deb`s under <root>/cache/artifacts, keyed
    // by each node's output signature.
    let artifact_store: Option<PathBuf> =
        (!args.no_artifact_cache).then(|| crate::config::artifact_cache(root));
    let toolchain = crate::sandboxes::host_toolchain(&resolved, &pf);
    // The host-arch roots' archive, which is not always the build's own.
    let host_archive = crate::sandboxes::host_archive(&resolved, &archive)?;
    // The identities every node's key folds, from the constructor a prediction uses.
    let build_env = crate::sandboxes::build_env(
        &resolved,
        Some(host_deb_arch),
        &archive,
        &host_archive,
        &toolchain,
        args.jobs,
    );
    // Started before the first step, so its total covers the work outside every step.
    let timeline = Timeline::new();
    // Every artifact the stages announce, for the provenance manifest's `[[outputs]]`.
    let emitted = crate::artifacts::EmittedArtifacts::default();
    // The one stdout contract for a build: human rendering, or NDJSON under
    // --json — artifact locations travel as Event::Artifact either way.
    // A closure rather than a `fn` pointer: the human renderer has to capture the
    // verbosity, and `--json` deliberately ignores it (the NDJSON stream is the
    // record of the build, and a filtered record is a wrong one).
    //
    // The timeline sees every event on both paths, since what it accumulates is a
    // property of the build rather than of how it is being rendered.
    let sink = |e: Event| {
        timeline.record(&e);
        emitted.record(&e);
        if json {
            print_event_json(&e)
        } else {
            print_event_at(verbosity, &e)
        }
    };
    note(
        json,
        verbosity,
        &sink,
        "build",
        format!(
            "building {recipe} (arch {}, {} build, work {})",
            resolved.arch,
            if pf.cross_toolchain {
                "cross"
            } else {
                "native"
            },
            work_dir.display()
        ),
    );

    // Debian archive keyring for both bootstraps — the cross sandbox and the rootfs.
    let keyring = crate::sandboxes::keyring(
        root,
        &resolved.distro,
        args.keyring.clone(),
        args.unsafe_overlay_keyring,
    )?;

    // The three roots this build compiles, cross-compiles and archives in. Which of them
    // a run actually provisions is decided by the stages it runs: each is bootstrapped
    // lazily, on the first `ensure_ready`, so a build whose artifacts all restore from
    // the cache stands up none of them.
    //
    // The target-arch one is the userspace and ffmpeg stages' — those `.deb`s are
    // packaged for the target suite and their runtime `Depends` come from
    // `dpkg-shlibdeps` reading the libraries present at build time, which is only correct
    // at the target's architecture. It is `None` for a build that resolves no image
    // suite, which is also a build whose stages never ask for it.
    let crate::sandboxes::Roots {
        target: sandbox,
        cross,
        packaging,
    } = crate::sandboxes::roots(
        &resolved,
        &crate::sandboxes::RootInputs {
            work_dir: &work_dir,
            host_deb_arch,
            // The build's own mirror list, not the default: under `--snapshot pin` the
            // compiler that produces the target `.deb`s, and the `dpkg` that archives
            // them, must come from the same point-in-time archive their runtime does.
            archive: &archive,
            keyring: keyring.clone(),
            host_archive: &host_archive,
            host_keyring: crate::sandboxes::host_keyring(root, &resolved, &keyring)?,
            deb_cache: deb_cache.clone(),
        },
    );

    // Resolve the patches source only when there is a series to apply: the lock pins
    // one (its kernel has a patch series) *and* this run includes a stage that
    // applies it (kernel/u-boot/userspace/ffmpeg — the userspace stage applies the MPP
    // CMA fix). A rootfs/image-only build, or any build of a no-patch kernel, never
    // reads or fetches the `patches` repo.
    //
    // The source is an explicit --patches-path co-dev checkout, else the default
    // ../patches if present, else an auto-fetch at the pinned commit.
    // The kmod stage has its own quilt for the *driver* tree, but it builds that
    // module against the *kernel* tree — which `ensure_module_tree` may have to build
    // from source (a stale or absent tree), and that needs the board's kernel patch
    // series like any kernel build. So kmod resolves the kernel patches too.
    let stage_applies_patches = matches!(
        args.stage,
        StageArg::All
            | StageArg::Kernel
            | StageArg::Dtb
            | StageArg::Kmod
            | StageArg::Uboot
            | StageArg::Userspace
            | StageArg::Ffmpeg
            | StageArg::App
    );
    // The kernel and u-boot patch axes read the same `patches` repo checkout (both pins
    // sit at the same commit), so resolve it once from whichever pin this build has.
    let checkout_pin = lock.patches.as_ref().or(lock.uboot_patches.as_ref());
    let checkout = match (checkout_pin, stage_applies_patches) {
        (Some(pin), true) => Some(resolve_patches_source(
            args.patches_path.as_deref(),
            args.patches_url.as_deref(),
            pin,
            root,
            &sink,
        )?),
        _ => None,
    };
    // Only a compiled kernel can name a patch series, so a lock that pins kernel
    // patches pins a kernel too. Check it rather than assume it: the kernel's version is
    // what the series' per-entry ranges are filtered against, and defaulting it would
    // silently select the wrong series.
    if lock.patches.is_some() && lock.kernel.is_none() {
        return Err(format!(
            "the lock for '{recipe}' pins a patch series but no kernel to apply it to \
             — re-run `boot2deb update`"
        )
        .into());
    }
    // Declared-intent prerequisite, before any stage runs. The compile nodes' gates ask
    // the same question, but only once the tree is cloned — a minute of network for an
    // answer already sitting on disk in the series manifests. `update` flags this at
    // pin time; this catches a lock that arrived some other way, or one whose series
    // envelope moved under it since.
    if let (Some((patches_root, _)), Some(pin), Some(kernel)) =
        (&checkout, &lock.patches, &lock.kernel)
    {
        let outside = crate::config::series_outside_envelope(
            patches_root.path(),
            &pin.series,
            Scope::Kernel,
            &kernel.reference,
        )?;
        if let Some((name, declared)) = outside.first() {
            return Err(format!(
                "kernel {} is outside series '{name}' (declared {declared}) — this build would \
                 apply a series that makes no claim about this kernel. Measure it without \
                 re-pinning:\n  boot2deb verify-patches {recipe} --kernel {} \
                 --kernel-path <checkout> --keep-going\nthen widen applies_to_kernel in the \
                 series if it comes back clean, or retire the patches it names.",
                kernel.reference, kernel.reference
            )
            .into());
        }
    }
    // The same prerequisite on the u-boot axis, asked about the u-boot tag: the two
    // axes move independently, so a series' `applies_to_uboot` is a claim about the
    // u-boot version and nothing else. There is no `--kernel`-style candidate path
    // here, so the remedy is to widen the claim or retire the patches.
    if let (Some((patches_root, _)), Some(pin), Some(uboot)) =
        (&checkout, &lock.uboot_patches, &lock.uboot)
    {
        let outside = crate::config::series_outside_envelope(
            patches_root.path(),
            &pin.series,
            Scope::Uboot,
            &uboot.reference,
        )?;
        if let Some((name, declared)) = outside.first() {
            return Err(format!(
                "u-boot {} is outside series '{name}' (declared {declared}) — this build would \
                 apply a series that makes no claim about this u-boot. Widen applies_to_uboot \
                 in the series, or retire the patches it names.",
                uboot.reference
            )
            .into());
        }
    }
    // Bind the resolved checkout to each axis's pin, so no stage can be handed a
    // series without a checkout to read it from (or vice versa). The kernel-scope
    // series is narrowed by the kernel version; the u-boot-scope series by the u-boot
    // version (u-boot is its own axis).
    let kernel_patches = checkout
        .as_ref()
        .zip(lock.patches.as_ref())
        .zip(lock.kernel.as_ref())
        .map(
            |(((root, dev), pin), kernel)| boot2deb_engine::build::PatchSource {
                root: root.path(),
                pin,
                dev: *dev,
                version: &kernel.reference,
            },
        );
    let uboot_patches = checkout
        .as_ref()
        .zip(lock.uboot_patches.as_ref())
        .zip(lock.uboot.as_ref())
        .map(
            |(((root, dev), pin), uboot)| boot2deb_engine::build::PatchSource {
                root: root.path(),
                pin,
                dev: *dev,
                version: &uboot.reference,
            },
        );

    // Asking for a stage this build does not have is a user error worth naming, not a
    // silent skip — otherwise `--stage kernel` on a board that installs Debian's
    // kernel would exit 0 having done nothing. Each node states its own predicate and
    // its own message, so the pair cannot drift apart.
    let has_kmods = !device_kmods.is_empty();
    let media_accel = !userspace.is_empty();
    let apps = image.map(|ib| ib.image.apps.as_slice()).unwrap_or(&[]);
    // Each app's patch series is its own pin, read from the `patches` repo at that
    // pin's commit. One checkout per commit, for the same stages the kernel's checkout is
    // resolved for: an app whose pin is at the commit already resolved above reads that
    // one, since a run must not take one cached checkout's lock twice.
    let app_patch_pin = |name: &str| {
        lock.apps
            .iter()
            .find(|p| p.name == name)
            .and_then(|p| p.patches.as_ref())
    };
    let mut app_checkouts: Vec<(&str, (PatchesCheckout, bool))> = Vec::new();
    for pin in apps.iter().filter_map(|a| app_patch_pin(&a.name)) {
        if !stage_applies_patches
            || (checkout.is_some() && checkout_pin.is_some_and(|p| p.commit == pin.commit))
            || app_checkouts.iter().any(|(at, _)| *at == pin.commit)
        {
            continue;
        }
        let resolved = resolve_patches_source(
            args.patches_path.as_deref(),
            args.patches_url.as_deref(),
            pin,
            root,
            &sink,
        )?;
        app_checkouts.push((&pin.commit, resolved));
    }
    let app_checkout = |pin: &boot2deb_core::lock::PatchesPin| {
        app_checkouts
            .iter()
            .find(|(at, _)| *at == pin.commit)
            .map(|(_, c)| c)
            .or(checkout.as_ref())
    };

    // Kernel-tree inputs, shared by the kernel/dtb stages and the kmod stage (which
    // builds its modules against the same `<work>/linux` tree). Resolved once when the
    // build compiles a kernel; a distro kernel resolves none of this and runs none of
    // these stages. The fragment/dts Vecs are bound first so the borrowed
    // `KernelOptions` outlives every stage that reads it.
    let kernel_inputs = if compiles_kernel {
        Some((
            fragment_paths(root, &resolved)?,
            device_dts_paths(root, &resolved)?,
        ))
    } else {
        None
    };
    let kernel_opts = kernel_inputs
        .as_ref()
        .map(|(fragments, device_dts)| kernel::KernelOptions {
            source: &kernel_src,
            patches: kernel_patches,
            fragments,
            device_dts,
            work_dir: &work_dir,
            cross: &cross,
            out_dir: &out_dir,
            store: artifact_store.as_deref(),
        });
    // The device's boot2deb-side compat patches (e.g. the SDIO-7.1 shim), resolved from
    // config-root-relative to absolute along the config search path. Bound here so the
    // kmod stage's borrowed `KmodOptions` outlives it.
    let kmod_local = if has_kmods {
        kmod_local_patches(root, &resolved)?
    } else {
        Vec::new()
    };

    // The build graph, in order. Every node is here — including the ones this build does
    // not have, which contain `applies: false` and the sentence that says why.
    let stages: Vec<Stage> = vec![
        // The kernel stage and the DTB fast path share every filesystem input; both
        // prepare the same `<work>/linux` tree, which is why they are one node.
        Stage {
            selectors: &[StageArg::Kernel, StageArg::Dtb],
            packages: Some(Published::Kernel),
            applies: compiles_kernel,
            inapplicable: format!(
                "recipe '{recipe}' uses kernel '{}', which is a distro package installed from \
                 the Debian mirror — there is no kernel tree to compile, so the requested \
                 stage has nothing to build",
                image
                    .map(|ib| ib.image.kernel.id())
                    .unwrap_or("(none — u-boot-only recipe)")
            ),
            run: Box::new(|_state: &mut BuildState| {
                let opts = kernel_opts
                    .as_ref()
                    .expect("`applies` is `compiles_kernel`, which resolves kernel options");
                if matches!(args.stage, StageArg::Dtb) {
                    let dtb = kernel::build_dtb(&resolved, &lock, opts, &build_env, &sink)?;
                    emit_artifact(&sink, "dtb", "dtb", &dtb);
                    return Ok(());
                }
                crate::inventory::begin(&out_dir, &stem, Published::Kernel)?;
                let artifacts = kernel::build_kernel(&resolved, &lock, opts, &build_env, &sink)?;
                emit_artifact(&sink, "kernel", "image_deb", &artifacts.image_deb);
                emit_artifact(&sink, "kernel", "headers_deb", &artifacts.headers_deb);
                publish_packages(
                    &out_dir,
                    &stem,
                    Published::Kernel,
                    &lock_sha256,
                    &[artifacts.image_deb, artifacts.headers_deb],
                    resolved.arch,
                )
            }),
        },
        // The kmod stage builds each board `device_kmods` module out-of-tree against the
        // kernel tree and stages a `<name>-modules-<kver>` `.deb`. It runs only when the
        // build compiles a kernel and the board declares kmods; a distro-kernel board is
        // already rejected for any `device_kmods` at resolve. Its `.deb`s are published
        // in the inventory, so the rootfs stage installs them from the local repo like
        // the kernel deb.
        Stage {
            selectors: &[StageArg::Kmod],
            packages: Some(Published::Kmod),
            applies: compiles_kernel && has_kmods,
            inapplicable: format!(
                "recipe '{recipe}' declares no out-of-tree kernel modules — the requested \
                 kmod stage has nothing to build"
            ),
            run: Box::new(|_state: &mut BuildState| {
                crate::inventory::begin(&out_dir, &stem, Published::Kmod)?;
                // `has_kmods` implies an image: only a build with a kernel to compile
                // against declares one, and only an image resolves a kernel.
                let ib = image.expect("a build with kmods resolves an image");
                let kernel = kernel_opts
                    .as_ref()
                    .expect("`applies` is `compiles_kernel`, which resolves kernel options");
                let opts = kmod::KmodOptions {
                    kernel,
                    sources: &args.kmod_srcs,
                    local_patches: &kmod_local,
                    work_dir: &work_dir,
                    out_dir: &out_dir,
                    packaging: &packaging,
                    store: artifact_store.as_deref(),
                };
                let artifacts = kmod::build_kmods(ib, &lock, &opts, &build_env, &sink)?;
                for deb in &artifacts.debs {
                    emit_artifact(&sink, "kmod", "deb", deb);
                }
                publish_packages(
                    &out_dir,
                    &stem,
                    Published::Kmod,
                    &lock_sha256,
                    &artifacts.debs,
                    resolved.arch,
                )
            }),
        },
        Stage {
            selectors: &[StageArg::Uboot],
            packages: Some(Published::Uboot),
            applies: builds_uboot,
            inapplicable: format!(
                "recipe '{recipe}' boots via '{}', whose firmware is the board's own — no \
                 bootloader is built, so the requested stage has nothing to build",
                resolved.boot_method
            ),
            run: Box::new(|_state: &mut BuildState| {
                // Nothing this stage published before is current until it finishes.
                crate::inventory::begin(&out_dir, &stem, Published::Uboot)?;
                // A TF-A BL31 is built inside this stage, as the input u-boot packs, and
                // only when u-boot itself is not restored from the artifact cache.
                let opts = uboot::UbootOptions {
                    source: &uboot_src,
                    patches: uboot_patches,
                    tfa_source: &tfa_src,
                    blobs,
                    work_dir: &work_dir,
                    cross: &cross,
                    out_dir: &out_dir,
                    packaging: &packaging,
                    stem: &stem,
                    store: artifact_store.as_deref(),
                };
                let artifacts = uboot::build_uboot(&resolved, &lock, &opts, &build_env, &sink)?;
                emit_artifact(&sink, "uboot", "idbloader", &artifacts.idbloader);
                emit_artifact(&sink, "uboot", "uboot_itb", &artifacts.uboot_itb);
                emit_artifact(&sink, "uboot", "deb", &artifacts.deb);
                // The maskrom USB boot images, when this board's u-boot builds them: the
                // CODE471/CODE472 payloads for running this u-boot from RAM over USB.
                // pyrographer streams the raw usb471/usb472 pair; `maskrom_loader` is the
                // two packed into the single RKBOOT file `rkdeveloptool db` consumes
                // directly.
                if let Some(m) = &artifacts.maskrom {
                    emit_artifact(&sink, "uboot", "usb471", &m.usb471);
                    emit_artifact(&sink, "uboot", "usb472", &m.usb472);
                    emit_artifact(&sink, "uboot", "maskrom_loader", &m.loader);
                }
                check_packages(std::slice::from_ref(&artifacts.deb), resolved.arch)?;
                let mut published = vec![
                    crate::inventory::hashed(&artifacts.idbloader, role::IDBLOADER)?,
                    crate::inventory::hashed(&artifacts.uboot_itb, role::UBOOT_ITB)?,
                    crate::inventory::hashed(&artifacts.deb, role::PACKAGE)?,
                ];
                if let Some(m) = &artifacts.maskrom {
                    published.push(crate::inventory::hashed(&m.usb471, role::USB471)?);
                    published.push(crate::inventory::hashed(&m.usb472, role::USB472)?);
                    published.push(crate::inventory::hashed(&m.loader, role::MASKROM_LOADER)?);
                }
                // A uboot-only build also emits a standalone, directly-flashable
                // bootloader image (`<stem>-boot.img`) — the eMMC/SPI medium for a split
                // install whose OS lives on another disk. Emitted for an explicit
                // `--stage uboot`, and for a u-boot-only recipe's full build (which has
                // no image stage to fold u-boot into). An image build's `--stage all`
                // skips it: the image stage folds u-boot into the combined image, or
                // emits `-boot.img` for `split`.
                if matches!(args.stage, StageArg::Uboot) || !resolved.produces_image() {
                    let boot_img = image::build_bootloader_image(
                        &resolved,
                        &stem,
                        &artifacts.idbloader,
                        &artifacts.uboot_itb,
                        &out_dir,
                        &sink,
                    )?;
                    emit_artifact(&sink, "bootloader-image", "boot_img", &boot_img);
                    // The standalone medium is a raw disk image, so it is its own disk.
                    let (bytes, sha256) = boot2deb_engine::blobs::sha256_file(&boot_img)?;
                    published.push(crate::inventory::hashed_disk(
                        &boot_img,
                        ArtifactRole::Boot.key(),
                        boot2deb_core::inventory::DiskDigest { bytes, sha256 },
                    )?);
                }
                crate::inventory::publish(
                    &out_dir,
                    &stem,
                    StageEntry {
                        stage: Published::Uboot,
                        lock_sha256: lock_sha256.clone(),
                        finished: now_rfc3339(),
                        layout: None,
                        external_rootfs: false,
                        first_boot_password: None,
                        inputs: Vec::new(),
                        artifacts: published,
                    },
                )?;
                Ok(())
            }),
        },
        // The userspace and ffmpeg nodes run only for a media-accel build — the one whose
        // resolved image contains the SoC's transcode sources.
        Stage {
            selectors: &[StageArg::Userspace],
            packages: Some(Published::Userspace),
            applies: media_accel,
            inapplicable: MEDIA_ACCEL_ABSENT.replace("{recipe}", recipe),
            run: Box::new(|_state: &mut BuildState| {
                crate::inventory::begin(&out_dir, &stem, Published::Userspace)?;
                let opts = userspace::UserspaceOptions {
                    trees: &userspace,
                    sources: &args.userspace_srcs,
                    work_dir: &work_dir,
                    out_dir: &out_dir,
                    patches: kernel_patches,
                    store: artifact_store.as_deref(),
                };
                let artifacts = userspace::build_userspace(
                    &lock,
                    &opts,
                    resolved.arch.debian_arch(),
                    &build_env,
                    sandbox
                        .as_deref()
                        .expect("a media-accel build resolves a suite and a sandbox"),
                    &sink,
                )?;
                for deb in &artifacts.debs {
                    emit_artifact(&sink, "userspace", "deb", deb);
                }
                publish_packages(
                    &out_dir,
                    &stem,
                    Published::Userspace,
                    &lock_sha256,
                    &artifacts.debs,
                    resolved.arch,
                )
            }),
        },
        Stage {
            selectors: &[StageArg::Ffmpeg],
            packages: Some(Published::Ffmpeg),
            applies: media_accel,
            inapplicable: MEDIA_ACCEL_ABSENT.replace("{recipe}", recipe),
            run: Box::new(|_state: &mut BuildState| {
                crate::inventory::begin(&out_dir, &stem, Published::Ffmpeg)?;
                let ib = image.expect("`applies` is media_accel, which resolves an image");
                let ff = ib
                    .image
                    .ffmpeg
                    .as_ref()
                    .expect("`applies` is media_accel, which resolves ffmpeg sources");
                let ffmpeg_base_src = args
                    .ffmpeg_base_src
                    .clone()
                    .unwrap_or_else(|| ff.base.git.clone());
                // The libraries ffmpeg links that Debian does not include arrive as
                // pinned bytes rather than as a compiled tree, so they are materialized
                // here — verified against the lock's hashes — and handed to the stage
                // for its build pool. Materialized in the stage that consumes them,
                // not once for the build: the rootfs takes a different share of the
                // same set, and a stage that runs alone must still get its own.
                let ffmpeg_extra_debs =
                    materialize_extra_debs(&lock, root, ExtraDebTarget::Ffmpeg, &sink)?;
                // ffmpeg build-depends on the userspace .debs: the ones the userspace
                // stage published for this lock, so it never compiles against another
                // lock's libraries (run that stage first, or with --stage all).
                let userspace_debs: Vec<PathBuf> = published_packages(
                    &out_dir,
                    &stem,
                    recipe,
                    &lock_sha256,
                    &[Published::Userspace],
                )?
                .into_iter()
                .map(|p| p.path)
                .collect();
                let opts = ffmpeg::FfmpegOptions {
                    base_src: &ffmpeg_base_src,
                    patches: kernel_patches,
                    userspace_debs: &userspace_debs,
                    // The license flavor is resolved from the selected features, not
                    // chosen here: there is no `--nonfree` flag, because which FFmpeg an
                    // image contains is a property of the build point and belongs in the
                    // recipe or its variant reference, where it is recorded, rather than
                    // in a shell history.
                    nonfree: ib.image.ffmpeg_nonfree,
                    trees: &userspace,
                    work_dir: &work_dir,
                    out_dir: &out_dir,
                    store: artifact_store.as_deref(),
                    libs: &ib.image.ffmpeg_libs,
                    extra_debs: &ffmpeg_extra_debs,
                };
                let artifacts = ffmpeg::build_ffmpeg(
                    &lock,
                    &opts,
                    resolved.arch.debian_arch(),
                    &build_env,
                    sandbox
                        .as_deref()
                        .expect("a media-accel build resolves a suite and a sandbox"),
                    &sink,
                )?;
                emit_artifact(&sink, "ffmpeg", "deb", &artifacts.deb);
                publish_packages(
                    &out_dir,
                    &stem,
                    Published::Ffmpeg,
                    &lock_sha256,
                    &[artifacts.deb],
                    resolved.arch,
                )
            }),
        },
        // Each application a selected feature compiles from source, in the host-arch
        // cross root. After the media-accel nodes, since an app is a consumer of the
        // image's stack rather than a part of it, and before the rootfs that installs it.
        Stage {
            selectors: &[StageArg::App],
            packages: Some(Published::App),
            applies: !apps.is_empty(),
            inapplicable: format!(
                "recipe '{recipe}' selects no feature that compiles an application from \
                 source, so there is no app stage to run"
            ),
            run: Box::new(|_state: &mut BuildState| {
                crate::inventory::begin(&out_dir, &stem, Published::App)?;
                let dotnet =
                    boot2deb_engine::dotnet::DotnetCache::open(&crate::config::cache_dir(root))?;
                // One entry for every application, published once the last is built, so
                // a run that fails part way leaves none of them current.
                let mut debs = Vec::with_capacity(apps.len());
                for a in apps {
                    let (pin, pins) = app::dotnet_pins(&lock, &a.name)?;
                    // The sidecar beside the lock, checked against the digest the lock
                    // pins before anything is fetched from it, then published beside the
                    // image under its stem, where an SBOM of the image reads it.
                    let sidecar = root.lock_sibling(&point, &pins.nuget.manifest)?;
                    let nuget = boot2deb_engine::dotnet::read_pinned_manifest(
                        &a.name,
                        &sidecar,
                        &pins.nuget.manifest_sha256,
                    )?;
                    boot2deb_engine::dotnet::write_manifest(
                        &out_dir.join(boot2deb_core::nuget::sidecar_name(&stem, &a.name)),
                        &nuget,
                    )?;
                    let patches = pin.patches.as_ref().and_then(|p| {
                        let (root, dev) = app_checkout(p)?;
                        Some(boot2deb_engine::build::PatchSource {
                            root: root.path(),
                            pin: p,
                            dev: *dev,
                            version: &pin.reference,
                        })
                    });
                    let artifacts = app::build_app(
                        &lock,
                        &app::AppOptions {
                            app: a,
                            patches,
                            nuget: &nuget,
                            dotnet: &dotnet,
                            host_arch: host_deb_arch,
                            work_dir: &work_dir,
                            out_dir: &out_dir,
                            store: artifact_store.as_deref(),
                        },
                        resolved.arch,
                        &build_env,
                        &cross,
                        &sink,
                    )?;
                    emit_artifact(&sink, "app", "deb", &artifacts.deb);
                    debs.push(artifacts.deb);
                }
                publish_packages(
                    &out_dir,
                    &stem,
                    Published::App,
                    &lock_sha256,
                    &debs,
                    resolved.arch,
                )
            }),
        },
        Stage {
            selectors: &[StageArg::Rootfs],
            packages: None,
            applies: image.is_some(),
            inapplicable: UBOOT_ONLY_ABSENT.replace("{recipe}", recipe),
            run: Box::new(|state: &mut BuildState| {
                let ib = image.expect("`applies` is image.is_some()");
                rootfs_stage(RootfsStage {
                    ib,
                    state,
                    root,
                    recipe,
                    stem: &stem,
                    lock: &lock,
                    lock_sha256: &lock_sha256,
                    args: &args,
                    resolved: &resolved,
                    out_dir: &out_dir,
                    work_dir: &work_dir,
                    cache_dir: &cache_dir,
                    blob_cache: &blob_cache,
                    archive: &archive,
                    keyring: &keyring,
                    toolchain: &toolchain,
                    pinned_plan,
                    json,
                    verbosity,
                    sink: &sink,
                })
            }),
        },
        Stage {
            selectors: &[StageArg::Image],
            packages: None,
            applies: image.is_some(),
            inapplicable: UBOOT_ONLY_ABSENT.replace("{recipe}", recipe),
            run: Box::new(|state: &mut BuildState| {
                let ib = image.expect("`applies` is image.is_some()");
                image_stage(ImageStage {
                    ib,
                    state,
                    recipe,
                    stem: &stem,
                    lock_sha256: &lock_sha256,
                    credentials_group: credentials_group.as_ref(),
                    args: &args,
                    resolved: &resolved,
                    out_dir: &out_dir,
                    work_dir: &work_dir,
                    compress: &compress,
                    jobs: build_env.jobs,
                    json,
                    verbosity,
                    sink: &sink,
                })
            }),
        },
    ];

    // Which compile stages the rootfs's local repository is made from: the nodes this
    // build has that publish packages, read off the graph itself so the list and the
    // nodes' `applies` cannot disagree. Decided before any node runs, so a standalone
    // `--stage rootfs` asks for the same stages a full build runs.
    let mut state = BuildState {
        package_stages: stages
            .iter()
            .filter(|stage| stage.applies)
            .filter_map(|stage| stage.packages)
            .collect(),
        ..BuildState::default()
    };
    for stage in stages {
        let named = stage.selectors.contains(&args.stage);
        if !named && args.stage != StageArg::All {
            continue;
        }
        if !stage.applies {
            // Named and absent is a user error; absent under `--stage all` is simply a
            // node this build does not have.
            if named {
                return Err(stage.inapplicable.into());
            }
            continue;
        }
        (stage.run)(&mut state)?;
    }
    // The provenance manifest and, on request, the SBOM beside it: the record of what
    // this run produced and what produced it. Its own function because it reads a
    // dozen of the run's locals and none of the stages' — and because a build that
    // stopped before the image node writes none of it, which is a decision worth
    // making in one place.
    let recorded = match image {
        Some(ib) => write_provenance(Provenance {
            ib,
            state: &state,
            stem: &stem,
            lock: &lock,
            lock_sha256: &lock_sha256,
            recipe,
            args: &args,
            resolved: &resolved,
            out_dir: &out_dir,
            pf: &pf,
            toolchain: &toolchain,
            host_deb_arch,
            jobs: build_env.jobs(),
            config_stamp: &config_stamp,
            sandbox: sandbox.as_deref(),
            cross: &cross,
            packaging: &packaging,
            json,
            verbosity,
            sink: &sink,
            timeline: &timeline,
            emitted: &emitted,
        })?,
        None => None,
    };
    let written = match (&recorded, pinned_plan) {
        (Some(outputs), _) => RunOutputs {
            outputs: outputs.clone(),
            provenance: true,
        },
        (None, Some(_)) => RunOutputs {
            outputs: emitted.rows(&state.per_image)?,
            provenance: false,
        },
        (None, None) => RunOutputs::default(),
    };
    // Only the record above reads the stages' outputs as a whole; what is left is the
    // two lock updates and the closing summary, each of which sets its own field.
    let BuildState {
        rootfs_manifest,
        flashables,
        solved_manifest_digest,
        ..
    } = state;

    // The `--save-*` flags write what this build found back beside the recipe. Every
    // stage they need ran, which `check_args` saw to.
    if args.save_outputs || args.save_snapshot || args.save_manifest {
        let outputs = args
            .save_outputs
            .then(|| {
                recorded.as_deref().ok_or(
                    "--save-outputs records the outputs the provenance manifest lists, and \
                     this build wrote none",
                )
            })
            .transpose()?;
        let snapshot = args
            .save_snapshot
            .then(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|now| boot2deb_engine::snapshot::format_timestamp(now.as_secs()))
                    .map_err(|e| format!("system clock is before the Unix epoch: {e}"))
            })
            .transpose()?;
        let manifest = args
            .save_manifest
            .then(|| {
                rootfs_manifest
                    .as_deref()
                    .zip(solved_manifest_digest.as_deref())
                    .ok_or("--save-manifest needs the rootfs stage, and it left no manifest")
            })
            .transpose()?;
        let (saved, rewritten) = save_back(
            root,
            &point,
            &lock,
            SaveBack {
                outputs: outputs.map(|rows| (pf.host.arch, rows)),
                snapshot,
                manifest,
            },
        )?;
        // The new lock pins what this run built, so the artifacts this run published are
        // the new lock's: move their inventory entries to its digest. Entries an earlier
        // run wrote under another lock stay that lock's.
        if let Some(rewritten) = rewritten {
            let mut inventory = crate::inventory::load(&out_dir, &stem)?;
            inventory.restamp(&lock_sha256, &rewritten);
            crate::inventory::save(&out_dir, &stem, &inventory)?;
        }
        for line in saved {
            note(json, verbosity, &sink, "build", line);
        }
    }

    // Where the time went, what this build point does not do, then what to do with
    // what was built. All three summarize the stream above them, so they come after it
    // rather than in it, and the hint comes last because it is the actionable one.
    // None prints under `--json` (a table is not JSON, and the durations are already
    // on that stream as structured events) or under `--quiet`, which asks for the
    // artifacts alone.
    if !json && verbosity != Verbosity::Quiet {
        timeline.print();
        // The caveats matter most here: this is the only place an operator meets them
        // without going looking, and a freshly built image is exactly when knowing
        // what it will not do is worth something.
        if !resolved.caveats.is_empty() {
            println!("\ncaveats for {recipe}:");
            for c in &resolved.caveats {
                println!("  - {c}");
            }
        }
        let hint = crate::nextstep::hint(&flashables);
        if !hint.is_empty() {
            // Before the flash commands, because it comes before flashing: a
            // QEMU boot catches a broken userland while the fix is still a
            // rebuild rather than a reflash-and-serial-console session. Offered only
            // where `try` can boot the image.
            if boot2deb_engine::tryboot::can_boot(&resolved.distro, resolved.arch) {
                println!("\nnext: boot it under QEMU first: boot2deb try {recipe}");
            }
            println!();
            for line in hint {
                println!("{line}");
            }
        }
    }
    Ok(written)
}

/// Everything the provenance record reads. A struct for the reason [`RootfsStage`] is
/// one: it is a long list of the run's locals, most of them `&Path`-shaped.
struct Provenance<'a> {
    /// The build and its image half.
    ib: boot2deb_core::ImageBuild<'a>,
    /// What the stages left — the manifest, the plan, the credential's presence, the
    /// filesystem contract and the image's size all come from here.
    state: &'a BuildState,
    /// The artifact stem every produced file is named for.
    stem: &'a str,
    /// The recipe's lock.
    lock: &'a boot2deb_core::lock::Lock,
    /// The lock file's digest, which the rootfs stage's inventory entry must contain for
    /// its manifest and plan to describe this image.
    lock_sha256: &'a str,
    /// The build point's reference, for the remedy an error names.
    recipe: &'a str,
    /// The command's own arguments.
    args: &'a BuildArgs,
    /// The resolved build.
    resolved: &'a ResolvedBuild,
    /// Where produced artifacts land.
    out_dir: &'a std::path::Path,
    /// The host preflight: its architecture and whether the build cross-compiles.
    pf: &'a boot2deb_engine::Preflight,
    /// The probed host toolchain, for the `qemu-user` binary behind an emulated build.
    toolchain: &'a boot2deb_engine::toolchain::HostToolchain,
    /// The host's Debian architecture.
    host_deb_arch: &'a str,
    /// The resolved parallelism this build ran at.
    jobs: usize,
    /// The config tree's commit and dirtiness, probed at startup.
    config_stamp: &'a Option<crate::builder::ConfigStamp>,
    /// The target-arch build sandbox, if this build stood one up.
    sandbox: Option<&'a dyn BuildSandbox>,
    /// The host-arch cross root.
    cross: &'a boot2deb_engine::sandbox::RootlessSandbox,
    /// The host-arch packaging root.
    packaging: &'a boot2deb_engine::sandbox::PackagingSandbox,
    /// `--json`.
    json: bool,
    /// `--quiet`/`--verbose`.
    verbosity: Verbosity,
    /// The event sink every stage streams to.
    sink: &'a dyn boot2deb_engine::event::EventSink,
    /// What the build's steps did, for the manifest's `[[restored_nodes]]` list — the
    /// one record of which parts of the image this run compiled rather than restored.
    timeline: &'a crate::timing::Timeline,
    /// Every artifact the build announced, for the manifest's `[[outputs]]`.
    emitted: &'a crate::artifacts::EmittedArtifacts,
}

/// Write the provenance manifest for the image this run assembled, and the SBOM beside
/// it when `--sbom` asked for one.
///
/// Writes nothing when the run stopped before the image node: the manifest's own
/// contract is that every field describes something that exists, and four of them —
/// the solved manifest, the image's credential, the filesystem contract, the image's
/// size — only exist once that node has run. Naming them together in one pattern is
/// what makes "a partial build writes no provenance" structural rather than a comment.
///
/// Returns the `[[outputs]]` rows the manifest recorded, or `None` when it wrote none.
fn write_provenance(
    r: Provenance,
) -> Result<Option<Vec<boot2deb_core::outputs::Output>>, Box<dyn std::error::Error>> {
    // The solved manifest and plan describing the rootfs inside the image this run
    // assembled: from this run's own rootfs stage, else from the rootfs stage's inventory
    // entry the image stage took its tar from, since one rootfs run publishes all three.
    // Taken through the entry for the reason the tar is: a file named like one may be
    // another generation's. An explicit `--rootfs-tar` is a tree from outside this
    // directory, whose manifest is not knowable here.
    let (image_manifest, image_plan) = match (&r.state.rootfs_manifest, &r.state.rootfs_plan) {
        (Some(manifest), Some(plan)) => (Some(manifest.clone()), Some(plan.clone())),
        _ if r.args.rootfs_tar.is_some() || r.state.password.is_none() => (None, None),
        _ => {
            let inventory = crate::inventory::load(r.out_dir, r.stem)?;
            let entry = crate::inventory::current(
                &inventory,
                Published::Rootfs,
                r.lock_sha256,
                r.out_dir,
                r.recipe,
            )?;
            let take = |name: &str| -> Result<Option<PathBuf>, Box<dyn std::error::Error>> {
                entry
                    .file(name)
                    .map(|row| crate::inventory::verified(r.out_dir, row))
                    .transpose()
            };
            (take(role::SOLVED_MANIFEST)?, take(role::PLAN)?)
        }
    };

    // The provenance manifest describes the image beside it, so it is emitted by every
    // run that assembles one — including an image-only run, whose image is a new one
    // (its own spliced password at least) and would otherwise stand under the previous
    // run's document. It joins the lock's pins, the resolved build point, the
    // solved-manifest digest, the blob hashes, the toolchain identity, and the account's
    // access record into one "exactly what went into this image" document for
    // support/security. It contains no secret.
    let prov_path = r.out_dir.join(format!("{}.provenance.toml", r.stem));
    if r.state.password.is_some() && image_manifest.is_none() {
        // An image was built and no manifest describes it. Any document here belongs to
        // an earlier image; removing it beats leaving one that reads as authoritative.
        if prov_path.exists() {
            std::fs::remove_file(&prov_path)
                .map_err(|e| format!("remove stale provenance {}: {e}", prov_path.display()))?;
            note(
                r.json,
                r.verbosity,
                r.sink,
                "image",
                format!(
                    "removed {} — it described an earlier image, and this run has no \
                     solved manifest to write a new one from",
                    prov_path.display()
                ),
            );
        }
    }
    // All four come from the image stage, so the manifest is writable exactly when that
    // stage ran. Naming them together makes that structural rather than a comment: a
    // build stopping before the image writes no provenance, because the record it would
    // describe does not exist.
    if let (Some(manifest_path), Some(_), Some(filesystem), Some(image_bytes)) = (
        &image_manifest,
        &r.state.password,
        &r.state.rootfs_filesystem,
        r.state.image_bytes,
    ) {
        let manifest_bytes = std::fs::read(manifest_path)
            .map_err(|e| format!("read solved manifest {}: {e}", manifest_path.display()))?;
        let manifest_sha256 = boot2deb_engine::blobs::sha256_hex(&manifest_bytes);
        let package_count = String::from_utf8_lossy(&manifest_bytes)
            .lines()
            .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
            .count();
        // The plan document beside it, read back off the published file so the digest
        // recorded is of what a reader will open. One rootfs run writes both, so a
        // manifest without a plan means the directory was edited between the two runs —
        // an error rather than a silently thinner record, since the archive state is
        // exactly what this section exists to record.
        let plan_path = image_plan.as_deref().ok_or_else(|| {
            format!(
                "no plan document beside the solved manifest {} — the rootfs stage \
                 publishes {}.plan with it; re-run `--stage rootfs`",
                manifest_path.display(),
                r.stem
            )
        })?;
        let plan_record = boot2deb_engine::rootfs::read_plan_record(plan_path)?;
        let plan_name = format!("{}.plan", r.stem);
        // The three provisioned roots that produced this build's `.deb`s — the
        // target-arch base that compiled the media-accel ones, the host-arch cross root
        // that compiled the kernel, u-boot and modules, and the host-arch root whose
        // `dpkg` archived the staged trees. Each keeps its manifest in the work dir
        // beside the tree it describes; publish a copy beside the image so the record
        // travels with what it describes rather than staying behind in a scratch tree
        // `clean` removes.
        //
        // Any can be absent, and each for its own reason: no target-arch sandbox is
        // stood up by a build that compiles no media-accel `.deb`s, no cross root by one
        // that compiles no kernel, u-boot or module, and no packaging root by one whose
        // archived artifacts all came back from the artifact cache. A `None` here is
        // therefore "nothing of this kind was produced", never "not recorded".
        //
        // Each root is recorded for the run and not for the directory. A work dir can
        // hold a published tree an earlier command stood up, and a record listing a root
        // this build never entered would claim a provenance it does not have — so
        // `base_manifest` reports only a base this run's own `ensure_ready` published.
        let build_sandbox = match (
            Some(&r.ib.image.suite),
            r.sandbox.and_then(|s| s.base_manifest()),
        ) {
            // Paired, not defaulted: the sandbox is bootstrapped *for* the resolved
            // suite, so a base without one is not a state this can reach.
            (Some(suite), Some(base_manifest)) => Some(publish_root_manifest(
                r.out_dir,
                &format!("{}.sandbox.pkgs", r.stem),
                "sandbox-manifest",
                suite,
                r.resolved.arch.debian_arch(),
                &base_manifest,
                r.sink,
            )?),
            _ => None,
        };
        let cross_sandbox = match r.cross.base_manifest() {
            // Recorded at the *host's* architecture, beside a `[build_sandbox]` recording
            // the target's — which is the whole distinction between the two compile roots
            // and the one a reader most needs the record to make.
            Some(base_manifest) => Some(publish_root_manifest(
                r.out_dir,
                &format!("{}.cross.pkgs", r.stem),
                "cross-manifest",
                &r.resolved.packaging_suite,
                r.host_deb_arch,
                &base_manifest,
                r.sink,
            )?),
            None => None,
        };
        let packaging_root = match r.packaging.base_manifest() {
            Some(base_manifest) => Some(publish_root_manifest(
                r.out_dir,
                &format!("{}.packaging.pkgs", r.stem),
                "packaging-manifest",
                &r.resolved.packaging_suite,
                r.host_deb_arch,
                &base_manifest,
                r.sink,
            )?),
            None => None,
        };
        // Taken after the root manifests above were published, and before this document
        // and the bills of materials are, which describe the outputs rather than being
        // among them.
        let outputs = r.emitted.rows(&r.state.per_image)?;
        let facts = boot2deb_core::provenance::BuildFacts {
            outputs: &outputs,
            cross_sandbox,
            packaging_root,
            restored_nodes: &r.timeline.restored_nodes(),
            host_arch: r.pf.host.arch,
            cross: r.pf.cross_toolchain,
            manifest_sha256: &manifest_sha256,
            package_count,
            image_bytes,
            // Named by the leaf the rootfs stage publishes it under, so the manifest
            // refers to a sibling rather than to a path on this machine.
            plan: &plan_name,
            plan_sha256: &plan_record.sha256,
            archives: &plan_record.archives,
            user: &r.ib.image.user,
            // Stamped by build.rs from the boot2deb checkout; the commit is empty when
            // built outside a git tree (e.g. a source tarball), leaving only the version.
            builder_version: env!("CARGO_PKG_VERSION"),
            builder_commit: crate::builder::commit(),
            builder_dirty: crate::builder::dirty(),
            // Read from the engine, which is the crate that links it. A defect in
            // containment or provisioning is the library's, and its version is not
            // derivable from the two coordinates above.
            cage_version: boot2deb_engine::CAGE_VERSION,
            // The other half of "what produced this image": the config tree the layers,
            // recipe and lock were read from. Probed here rather than stamped, because
            // unlike the binary it is a run-time input — the same boot2deb resolves
            // whatever `--root` names, and which tree that was is not knowable until it
            // is named. Absent when the root is not a checkout, which a generated or
            // unpacked config tree legitimately is not.
            config_commit: r.config_stamp.as_ref().map(|stamp| stamp.commit.as_str()),
            config_dirty: r.config_stamp.as_ref().is_some_and(|stamp| stamp.dirty()),
            // Reported by the image stage that formatted it, so the manifest states the
            // contract the rootfs actually has and the geometry that actually came
            // out — neither of them a value re-derived here from a declaration.
            filesystem: filesystem.clone(),
            // Reported by the image stage that ran them: the external cross-check is
            // present only where the host has e2fsprogs, so verification depth is
            // host-determined and belongs in the record.
            rootfs_verified_with: &r.state.rootfs_verified_with,
            // The one host binary behind the arch selection above. The compilers are
            // not here: each is a package of a provisioned root, and the root records
            // it sha256-pinned in its own manifest below.
            qemu: r.toolchain.qemu(),
            jobs: r.jobs,
            // Resolved from the sandbox's own profile, likewise: the environment and
            // mounts every build command ran under, which no source pin covers and
            // which the sandbox library is free to change between releases.
            sandbox: boot2deb_engine::sandbox::resolved_inputs()?,
            // The package set behind that profile: the environment above says what a
            // compile ran in, this says what it compiled against.
            build_sandbox,
        };
        let prov = boot2deb_core::provenance::assemble(r.ib, r.lock, &facts);
        // The provenance is written to this recipe's own out_dir, named for the leaf
        // (slash-free), matching the committed manifest's leaf-based filename.
        boot2deb_engine::publish::write(&prov_path, prov.to_toml_string()?.as_bytes())?;
        emit_artifact(r.sink, "image", "provenance", &prov_path);

        // `--sbom`: the bill of materials, rendered from the two documents just
        // written rather than from the values still in memory, so it describes exactly
        // what shipped. Off unless asked for — an image build never silently gains a
        // file — and the same documents are producible later from the manifest above
        // by `boot2deb sbom`, which is what someone handed an image will use.
        for path in crate::commands::sbom::write_beside(
            &prov,
            r.stem,
            r.out_dir,
            manifest_path,
            &r.args.sbom,
        )? {
            emit_artifact(r.sink, "image", "sbom", &path);
        }
        return Ok(Some(prov.outputs));
    }

    Ok(None)
}

/// What one stage leaves for the stages after it, and for the provenance record at the
/// end — the whole of the state that crosses a stage boundary.
///
/// A struct rather than a dozen `let mut` bindings threaded down the function: every
/// field is written by exactly one stage and read by a later one, and naming that as a
/// type is what lets the stages be a *list* rather than a sequence of blocks. A field is
/// `None`/empty for a run that stopped before the stage that sets it, which is what
/// makes a partial build's provenance absent rather than wrong.
#[derive(Default)]
struct BuildState {
    /// The compile stages this build has whose packages the rootfs's local repository
    /// is made from, in build order. Set before any node runs, from the graph.
    package_stages: Vec<Published>,
    /// The solved manifest, captured when this run builds the rootfs; joins the image
    /// stage's outputs to emit the provenance manifest at the end.
    rootfs_manifest: Option<PathBuf>,
    /// The plan document that stage published beside it — the install set plus the
    /// archive state it resolved against, which the provenance manifest records and a
    /// later `reproduce` replays.
    rootfs_plan: Option<PathBuf>,
    /// The freshly-solved manifest's sha256, set by the rootfs stage — verified against
    /// the committed pin and recorded into the lock by `--save-manifest`.
    solved_manifest_digest: Option<String>,
    /// The first-boot password the image stage spliced into the image this run
    /// assembled, as a record: source, expiry, a supplied hash's fingerprint. Its
    /// presence is what says this run assembled an image.
    password: Option<boot2deb_core::model::PasswordRecord>,
    /// Which checks the image stage ran over the finished rootfs filesystem — reported
    /// by that stage rather than re-probed here, since one of them depends on a host
    /// tool being present. Recorded in the provenance manifest.
    rootfs_verified_with: Vec<String>,
    /// The on-disk contract that stage formatted the rootfs to, likewise reported rather
    /// than re-derived: its geometry follows from the image's size, so nothing outside
    /// the format itself knows it. `None` until the image stage runs — which is also when
    /// the provenance manifest becomes writable at all.
    rootfs_filesystem: Option<boot2deb_core::provenance::FilesystemProvenance>,
    /// The whole-disk size that stage laid out. Reported by it rather than re-parsed
    /// from the recipe, because a fitted `image_size` is a rule and not a number —
    /// the format decides how large the rootfs is and the disk is sized around it.
    image_bytes: Option<u64>,
    /// What this run left to write, for the closing hint: the image files themselves,
    /// paired with the medium each goes to. Empty for every run that stops short of the
    /// image node, which is what makes the hint absent rather than wrong there.
    flashables: Vec<crate::nextstep::Flashable>,
    /// The artifacts that contain the per-image first-boot password: an image holding the
    /// rootfs partition, each compressed copy of one, and the rootfs file manifest. Set by
    /// the image stage, which is the only one that knows which of its files those are.
    per_image: Vec<PathBuf>,
}

/// One node's own work: everything it does, over the state the nodes before it left.
///
/// A named type because the inline form is unreadable, and because it states the node
/// contract in one place: a node reads the run's locals it captured, writes what the
/// nodes after it need into [`BuildState`], and reports a failure as this command's
/// error type.
type StageRun<'a> = Box<dyn FnOnce(&mut BuildState) -> Result<(), Box<dyn std::error::Error>> + 'a>;

/// One build node: what `--stage` calls it, whether this build has it, what to say when
/// it is asked for and does not, and how to run it.
///
/// **The list of these is the build graph**, in order. One value per node rather than an
/// `if matches!(args.stage, …) && <predicate>` block paired with a separate
/// `if matches!(…) && !<predicate> { return Err(…) }` guard elsewhere: with both halves
/// in one place the pairing cannot drift, and "skipped" and "refused" are decided by the
/// same line of the driver rather than by two conditions written apart from each other.
struct Stage<'a> {
    /// The `--stage` values that select this node. More than one where a node serves
    /// two: `--stage dtb` is the kernel node stopping after the device tree.
    selectors: &'static [StageArg],
    /// The inventory stage this node publishes packages under for the rootfs's local
    /// repository, or `None` for a node that publishes none.
    packages: Option<Published>,
    /// Whether this build has this node at all.
    applies: bool,
    /// What to say when `--stage` names this node and it does not apply. Held even when
    /// it does, because building it is cheap and conditioning it would put the pairing
    /// back where it was.
    inapplicable: String,
    /// The node.
    run: StageRun<'a>,
}

/// What `--stage userspace|ffmpeg` gets on a recipe that builds no transcode stack.
/// `{recipe}` is substituted; the two nodes share it because they share the condition.
const MEDIA_ACCEL_ABSENT: &str =
    "recipe '{recipe}' builds no media-accel stack (no selected feature requires it), so \
     the requested userspace/ffmpeg stage has nothing to build — add a media-accel \
     feature to the recipe or omit --stage";

/// What `--stage rootfs|image` gets on a `deliverable = "uboot"` recipe, which resolves
/// neither.
const UBOOT_ONLY_ABSENT: &str =
    "recipe '{recipe}' builds only a bootloader (deliverable = uboot), so it resolves no \
     rootfs or image — build it with `--stage uboot` (or omit --stage)";

/// Everything the rootfs node reads that is not already in the [`ImageBuild`](boot2deb_core::ImageBuild) or the
/// [`BuildState`].
///
/// A struct because the node needs eleven of the run's locals and a positional list of
/// them would be unreadable and unsafe in equal measure — most are `&Path`.
struct RootfsStage<'a> {
    /// The build and its image half.
    ib: boot2deb_core::ImageBuild<'a>,
    /// What this node writes for the nodes after it.
    state: &'a mut BuildState,
    /// The config root, for the overlay trees and the apt keyrings.
    root: &'a ConfigRoot,
    /// The build point's reference, for error messages.
    recipe: &'a str,
    /// The artifact stem every produced file is named for.
    stem: &'a str,
    /// The recipe's lock.
    lock: &'a boot2deb_core::lock::Lock,
    /// The lock file's digest, which the stage's inventory entry is bound to.
    lock_sha256: &'a str,
    /// The command's own arguments.
    args: &'a BuildArgs,
    /// The resolved build.
    resolved: &'a ResolvedBuild,
    /// Where produced artifacts land.
    out_dir: &'a std::path::Path,
    /// The build's scratch tree.
    work_dir: &'a std::path::Path,
    /// The durable download cache.
    cache_dir: &'a std::path::Path,
    /// The commit-addressed firmware blob cache the GPU firmware is fetched into.
    blob_cache: &'a std::path::Path,
    /// The build's archive: every pocket of its suite at its resolved mirrors.
    archive: &'a boot2deb_engine::Archive,
    /// The distribution's archive keyring.
    keyring: &'a std::path::Path,
    /// The probed host toolchain, for the interpreter identity.
    toolchain: &'a boot2deb_engine::toolchain::HostToolchain,
    /// `reproduce`'s published plan, replayed instead of resolved.
    pinned_plan: Option<&'a std::path::Path>,
    /// `--json`.
    json: bool,
    /// `--quiet`/`--verbose`.
    verbosity: Verbosity,
    /// The event sink every stage streams to.
    sink: &'a dyn boot2deb_engine::event::EventSink,
}

/// Everything the image node reads that is not already in the [`ImageBuild`](boot2deb_core::ImageBuild) or the
/// [`BuildState`]. A struct for the reason [`RootfsStage`] is one.
struct ImageStage<'a> {
    /// The build and its image half.
    ib: boot2deb_core::ImageBuild<'a>,
    /// What this node writes for the record at the end.
    state: &'a mut BuildState,
    /// The build point's reference, for error messages.
    recipe: &'a str,
    /// The artifact stem every produced file is named for.
    stem: &'a str,
    /// The lock file's digest: the rootfs and u-boot artifacts the stage consumes must
    /// be this lock's, and its own inventory entry is bound to it.
    lock_sha256: &'a str,
    /// The group the credential document is also readable by, from
    /// `--credentials-group`.
    credentials_group: Option<&'a CredentialGroup>,
    /// The command's own arguments.
    args: &'a BuildArgs,
    /// The resolved build.
    resolved: &'a ResolvedBuild,
    /// Where produced artifacts land.
    out_dir: &'a std::path::Path,
    /// The build's scratch tree.
    work_dir: &'a std::path::Path,
    /// The containers to compress the finished image into, in preference order.
    compress: &'a [image::ImageCompression],
    /// The worker bound `--jobs` set, honored by the `.xz` encoder.
    jobs: Option<usize>,
    /// `--json`.
    json: bool,
    /// `--quiet`/`--verbose`.
    verbosity: Verbosity,
    /// The event sink every stage streams to.
    sink: &'a dyn boot2deb_engine::event::EventSink,
}

/// Bootstrap the device rootfs: stand up a local apt repo from the built `.deb`s in
/// `out_dir`, install the merged package set, apply the layered overlay, and emit the
/// tarball the image stage formats into ext4.
///
/// Its own function rather than a block in [`run`] because it is the longest node and
/// the only one that reads most of the build's locals; taking them as a struct is what
/// keeps the stage list above readable as a list.
fn rootfs_stage(s: RootfsStage) -> Result<(), Box<dyn std::error::Error>> {
    // The rootfs stage runs only for an image build, which pins a rootfs.
    let rootfs_pin = s
        .lock
        .rootfs
        .as_ref()
        .expect("an image build pins a rootfs");
    // Nothing this stage published before is current until it finishes, and it finishes
    // only once its solve has passed the pinned manifest.
    crate::inventory::begin(s.out_dir, s.stem, Published::Rootfs)?;
    // Bootstrap the device rootfs: stand up a local apt repo from the
    // built .debs in out_dir, install the merged package set, apply the layered
    // overlay, and emit the tarball the image stage formats into ext4.
    let preinstall_overlay_dirs = overlay_dirs(s.root, s.resolved, OverlayStage::PreInstall);
    let overlay_dirs = overlay_dirs(s.root, s.resolved, OverlayStage::Customize);
    // The boot-method config the rootfs generates for itself. Only depthcharge has
    // any: its boot payload is a signed kernel built *inside* the rootfs, so the
    // rootfs has to know which board profile to sign for and what cmdline to bake in.
    let boot_config = s
        .resolved
        .depthcharge_boot()
        .map(|b| rootfs::BootConfig::Depthcharge {
            board: &b.board,
            cmdline: &b.cmdline,
            initramfs_compress: b.initramfs_compress,
        });
    // The rootfs PARTUUID is an *input* here, not an output of the image node: under
    // depthcharge the signed kernel's root= is derived from this rootfs's own
    // /etc/fstab, so the partition has to be named before the filesystem exists.
    let identity = image_identity(s.recipe, s.resolved);
    // The local apt repo is seeded from what the compile stages published in the
    // inventory under this lock, each file checked against its recorded digest, never
    // from a scan of out_dir: a stray, or a package an earlier build of another version
    // left there, never becomes trusted apt input. Each stage's entry contains only its
    // last run's packages, so the by-name installs below have one version to install.
    //
    // A build that compiles nothing asks for no stage. Its local repo is empty (or
    // contains only `extra_debs`), and every package, kernel included, comes from the
    // mirror.
    let packages = published_packages(
        s.out_dir,
        s.stem,
        s.recipe,
        s.lock_sha256,
        &s.state.package_stages,
    )?;
    let mut repo_debs: Vec<PathBuf> = packages.iter().map(|p| p.path.clone()).collect();
    // Materialize the pre-built extra_debs into the content store and
    // add them to the local apt repo's deb set — the way a feature's packages
    // reach the solve, but for bytes pulled from outside the mirror. They then
    // fold into the rootfs cache key by content (via `file_fingerprints`), so a
    // changed extra_deb re-bootstraps. The local repo is the trust boundary for
    // these unsigned debs; a package set entry (or another package's
    // dependency) is what actually installs them.
    repo_debs.extend(materialize_extra_debs(
        s.lock,
        s.root,
        ExtraDebTarget::Image,
        s.sink,
    )?);
    // The kernel image and the out-of-tree modules are build artifacts whose package
    // names embed the kernel release, which the static config cannot know, so they are
    // installed by the names their published `.deb`s have, on top of the resolved set.
    let extra_packages = installed_by_name(&packages)?;
    // Published under the point's stem, not the lock's `manifest` name: that name
    // is a bare leaf, correct beside the lock in its device folder and ambiguous in
    // a flat output directory two boards' `forky` recipes can share. The committed
    // copy `--save-manifest` writes keeps the lock's name.
    let manifest_out = s
        .out_dir
        .join(boot2deb_core::manifest::manifest_name(s.stem));
    // Resolve each feature apt source's signing keyring to the vendored host
    // path the bootstrap verifies the repo against. Existence was already gated at
    // preflight; this stage-time resolution is the backstop for a keyring
    // removed since.
    let apt_repos = apt_source_keyrings(s.root, &s.ib.image.apt_sources)?;
    // The image's account of itself, staged into the rootfs at
    // `/etc/boot2deb/image.toml`. Assembled here rather than beside the provenance
    // manifest below because it has to exist *before* the rootfs is bootstrapped —
    // it ships inside the tree the bootstrap produces.
    let system_identity = boot2deb_core::provenance::system_identity(s.ib, s.lock);
    // The interpreter that will run the tree's maintainer scripts, from the
    // toolchain probed above — `None` on a native build, where nothing is
    // interpreted. Bound here so the borrow outlives `opts`.
    let interpreter_id = s.toolchain.qemu_identity();
    // An rpi-firmware board's GPU firmware, at the lock's commit, verified, for the
    // rootfs to hold at the boot volume's root. Nothing for any other boot method.
    let gpu_firmware = match s.resolved.boot.rpi_firmware() {
        None => Vec::new(),
        Some(_) => {
            let step = Step::start(s.sink, "gpu-firmware");
            let files = boot2deb_engine::blobrepo::gpu_firmware(
                s.resolved,
                s.lock,
                s.blob_cache,
                &s.work_dir.join("gpu-firmware"),
                &step,
            )?;
            step.finish();
            files
        }
    };
    let opts = rootfs::RootfsOptions {
        repo_debs: &repo_debs,
        overlay_dirs: &overlay_dirs,
        preinstall_overlay_dirs: &preinstall_overlay_dirs,
        boot_config,
        gpu_firmware: &gpu_firmware,
        image_identity: &system_identity,
        partitions: boot2deb_engine::image::partitions(s.ib, &identity)?,
        out_dir: s.out_dir,
        stem: s.stem,
        // The build's own scratch tree: the provisioned userland is multi-GB and
        // has xattrs, so it must not land on whatever `TMPDIR` names.
        scratch_dir: s.work_dir,
        keyring: s.keyring,
        interpreter_id: interpreter_id.as_deref(),
        manifest_out: &manifest_out,
        pinned_plan: s.pinned_plan,
        archive: s.archive,
        extra_packages: &extra_packages,
        cache_dir: Some(s.cache_dir),
        refresh: s.args.refresh_rootfs,
        apt_sources: &apt_repos,
        // The lock's rootfs epoch: every time the rootfs stage stamps derives from it,
        // whichever other stages this run compiled or restored.
        source_date_epoch: rootfs_pin.source_date_epoch,
    };
    let artifacts = rootfs::build_rootfs(s.ib, &opts, s.sink)?;
    // Manifest-as-input verification: unless `--save-manifest` re-pins,
    // a fresh solve must reproduce the committed pin — a drift means the live
    // mirror moved off the pinned package set. Hard error unless the drift is
    // explicitly allowed.
    let solved_digest = boot2deb_engine::manifest::digest(&artifacts.manifest)?;
    if !s.args.save_manifest {
        if let Some(pinned) = &rootfs_pin.manifest_sha256 {
            match boot2deb_engine::manifest::verify_reproduced(pinned, &solved_digest) {
                Ok(()) => note(
                    s.json,
                    s.verbosity,
                    s.sink,
                    "rootfs",
                    "manifest OK  : reproduces the committed pin".into(),
                ),
                Err(e) if s.args.allow_manifest_drift => eprintln!("warning: {e}"),
                Err(e) => return Err(e.into()),
            }
        }
    }
    // Announced and recorded only now, past the check: a solve the pinned manifest
    // rejects leaves its files on disk, and nothing names them as this lock's rootfs.
    emit_artifact(s.sink, "rootfs", "tar", &artifacts.tar);
    emit_artifact(s.sink, "rootfs", "manifest", &artifacts.manifest);
    emit_artifact(s.sink, "rootfs", "plan", &artifacts.plan);
    crate::inventory::publish(
        s.out_dir,
        s.stem,
        StageEntry {
            stage: Published::Rootfs,
            lock_sha256: s.lock_sha256.to_string(),
            finished: now_rfc3339(),
            layout: None,
            external_rootfs: false,
            first_boot_password: None,
            // The packages its local repository held, as it took them, so the rootfs
            // records the exact bytes it was built from and `verify-image` can check them
            // against the rules again.
            inputs: packages.into_iter().map(|p| p.row).collect(),
            artifacts: vec![
                crate::inventory::hashed(&artifacts.tar, role::ROOTFS_TAR)?,
                crate::inventory::hashed(&artifacts.manifest, role::SOLVED_MANIFEST)?,
                crate::inventory::hashed(&artifacts.plan, role::PLAN)?,
            ],
        },
    )?;
    s.state.solved_manifest_digest = Some(solved_digest);
    // The account is locked in the tarball; the unique per-image first-boot
    // password is assigned at image assembly, not here.
    s.state.rootfs_manifest = Some(artifacts.manifest);
    s.state.rootfs_plan = Some(artifacts.plan);
    Ok(())
}

/// Assemble the finished image from the rootfs tarball plus the boot method's payload,
/// compress it into the requested containers, and report what the format realized.
///
/// Its own function for the reason [`rootfs_stage`] is.
fn image_stage(s: ImageStage) -> Result<(), Box<dyn std::error::Error>> {
    // Nothing this stage published before is current until it finishes.
    crate::inventory::begin(s.out_dir, s.stem, Published::Image)?;
    let inventory = crate::inventory::load(s.out_dir, s.stem)?;
    // What the image is assembled from, as it was consumed, for the stage's entry: the
    // recorded payload digests are what a check of the finished image's boot region
    // compares its bytes with.
    let mut inputs = Vec::new();
    // The rootfs tree: an explicit `--rootfs-tar`, taken as given and marked external;
    // otherwise the rootfs stage's tar, published under this lock and still holding the
    // bytes it recorded. A file merely named like one is never taken: after a re-pin or
    // a rootfs run whose solve was rejected, it is a readable tree of another generation.
    let rootfs_tar = match &s.args.rootfs_tar {
        Some(tar) => {
            if !tar.is_file() {
                return Err(format!("--rootfs-tar {} is not a file", tar.display()).into());
            }
            inputs.push(crate::inventory::hashed(tar, role::ROOTFS_TAR)?);
            tar.clone()
        }
        None => {
            let entry = crate::inventory::current(
                &inventory,
                Published::Rootfs,
                s.lock_sha256,
                s.out_dir,
                s.recipe,
            )?;
            let row = entry
                .file(role::ROOTFS_TAR)
                .ok_or("the rootfs stage's inventory entry lists no tarball — rebuild it")?;
            let tar = crate::inventory::verified(s.out_dir, row)?;
            inputs.push(row.clone());
            tar
        }
    };
    // Structural gate, beyond the digest: the tar is complete and readable through its
    // appended `./etc/shadow` member, so an external tree that was cut short fails here
    // rather than formatting into a broken image.
    rootfs::validate_tar(&rootfs_tar)?;
    // The boot payload, per method. A raw-gap bootloader is the u-boot stage's, taken
    // through its inventory entry under the same rule as the tar; a depthcharge board's
    // signed kernel needs nothing here, because it is already inside the rootfs tarball
    // (`depthchargectl` built it there, so the same tool re-signs it on the running
    // board). An rpi-firmware board's GPU firmware is in the tarball too, under the boot
    // volume's mount point, where the rootfs stage staged it.
    let payloads = match &s.resolved.boot {
        ResolvedBoot::RockchipRkbin(_) => {
            let entry = crate::inventory::current(
                &inventory,
                Published::Uboot,
                s.lock_sha256,
                s.out_dir,
                s.recipe,
            )?;
            let mut paths = Vec::new();
            for name in [role::IDBLOADER, role::UBOOT_ITB] {
                let row = entry.file(name).ok_or_else(|| {
                    format!("the u-boot stage's inventory entry lists no {name} — rebuild it")
                })?;
                paths.push(crate::inventory::verified(s.out_dir, row)?);
                inputs.push(row.clone());
            }
            Some((paths.remove(0), paths.remove(0)))
        }
        ResolvedBoot::Depthcharge(_) | ResolvedBoot::RpiFirmware(_) => None,
    };
    // Matched on the resolved boot method, not on a boolean, so adding a third
    // method is a compile error here rather than a silent route into the wrong arm.
    let boot = match (&s.resolved.boot, &payloads) {
        (ResolvedBoot::RockchipRkbin(_), Some((idbloader, uboot_itb))) => {
            image::BootPayload::RockchipRkbin {
                idbloader,
                uboot_itb,
            }
        }
        (ResolvedBoot::RockchipRkbin(_), None) => unreachable!("payloads resolved above"),
        (ResolvedBoot::Depthcharge(_), _) => image::BootPayload::Depthcharge,
        (ResolvedBoot::RpiFirmware(_), _) => image::BootPayload::RpiFirmware,
    };
    let opts = image::ImageOptions {
        rootfs_tar: &rootfs_tar,
        boot,
        out_dir: s.out_dir,
        stem: s.stem,
        work_dir: s.work_dir,
        rootfs_label: &s.args.rootfs_label,
        identity: image_identity(s.recipe, s.resolved),
        compress: s.compress,
        keep_raw: s.args.keep_raw,
        jobs: s.jobs,
    };
    let artifacts = image::build_image(s.ib, &opts, s.sink)?;
    // The raw paths are deleted after compression unless --keep-raw, so only
    // print them when they still exist on disk.
    if !artifacts.raw_removed {
        match &artifacts.output {
            ImageOutput::Combined { image } => emit_artifact(s.sink, "image", "image", image),
            ImageOutput::Split { bootloader, rootfs } => {
                emit_artifact(s.sink, "image", "boot_img", bootloader);
                emit_artifact(s.sink, "image", "rootfs_img", rootfs);
            }
        }
    }
    for c in &artifacts.compressed {
        emit_artifact(s.sink, "image", "compressed", &c.path);
    }
    emit_artifact(s.sink, "image", "files-manifest", &artifacts.files_manifest);
    // What contains the password spliced into this image: the rootfs-bearing raw image,
    // every container compressed from it, and the listing that hashes `/etc/shadow`. A
    // split layout's boot image contains no rootfs, and neither do its containers.
    let rootfs_image = match &artifacts.output {
        ImageOutput::Combined { image } => image.clone(),
        ImageOutput::Split { rootfs, .. } => rootfs.clone(),
    };
    s.state.per_image = std::iter::once(rootfs_image.clone())
        .chain(
            artifacts
                .compressed
                .iter()
                .filter(|c| c.source == rootfs_image)
                .map(|c| c.path.clone()),
        )
        .chain(std::iter::once(artifacts.files_manifest.clone()))
        .collect();
    s.state.flashables = crate::nextstep::flashables(&artifacts.output, &artifacts.compressed);

    // The first-boot password. A generated one, unique per build, goes to one private
    // file beside the image and nowhere else, since this stream, the provenance manifest
    // and the inventory are records made to be shared. The event gives the file, not the
    // secret. A supplied one has no file, since the operator has the password. A
    // document an earlier generated build left under the same name would sit beside an
    // image it does not open, so it goes before the stage publishes.
    let password = s.ib.image.first_boot_password.record();
    let credential = s
        .out_dir
        .join(boot2deb_core::credential::credential_name(s.stem));
    let written = match &artifacts.password {
        Some(plain) => {
            let image_name = rootfs_image
                .file_name()
                .and_then(|n| n.to_str())
                .expect("the image node names its images");
            boot2deb_engine::secret::write_private(
                &credential,
                boot2deb_core::credential::FirstBootCredential::new(
                    image_name,
                    &s.ib.image.user,
                    plain,
                    password.expires,
                )
                .to_toml()
                .as_bytes(),
                s.credentials_group,
            )?;
            Some(credential.as_path())
        }
        None => {
            if crate::fsutil::remove_if_present(&credential)? {
                note(
                    s.json,
                    s.verbosity,
                    s.sink,
                    "image",
                    format!(
                        "removed {}: an earlier build's password, which this image, built \
                         with a supplied one, does not have",
                        credential.display()
                    ),
                );
            }
            None
        }
    };
    emit_credential(s.sink, "image", &s.ib.image.user, &password, written);

    // The stage's inventory entry, written last: the images by role, each container with
    // the disk it contains, and the listing.
    let roles: Vec<(&std::path::Path, ArtifactRole)> = match &artifacts.output {
        ImageOutput::Combined { image } => vec![(image.as_path(), ArtifactRole::Combined)],
        ImageOutput::Split { bootloader, rootfs } => vec![
            (bootloader.as_path(), ArtifactRole::Boot),
            (rootfs.as_path(), ArtifactRole::Rootfs),
        ],
    };
    let mut published = Vec::new();
    for (raw, role) in roles {
        let disk = artifacts
            .disks
            .iter()
            .find(|(path, _)| path == raw)
            .map(|(_, d)| d.clone())
            .expect("the image node records every raw image's disk");
        if !artifacts.raw_removed {
            published.push(crate::inventory::hashed_disk(
                raw,
                role.key(),
                disk.clone(),
            )?);
        }
        for c in artifacts.compressed.iter().filter(|c| c.source == raw) {
            published.push(crate::inventory::hashed_disk(
                &c.path,
                role.key(),
                disk.clone(),
            )?);
        }
    }
    published.push(crate::inventory::hashed(
        &artifacts.files_manifest,
        role::FILES_MANIFEST,
    )?);
    crate::inventory::publish(
        s.out_dir,
        s.stem,
        StageEntry {
            stage: Published::Image,
            lock_sha256: s.lock_sha256.to_string(),
            finished: now_rfc3339(),
            layout: Some(s.resolved.layout),
            external_rootfs: s.args.rootfs_tar.is_some(),
            first_boot_password: Some(password.clone()),
            inputs,
            artifacts: published,
        },
    )?;

    s.state.password = Some(password);
    s.state.rootfs_verified_with = artifacts.rootfs_verified_with;
    s.state.rootfs_filesystem = Some(artifacts.rootfs_filesystem);
    s.state.image_bytes = Some(artifacts.image_bytes);
    Ok(())
}

/// The image's deterministic on-disk identifiers, seeded by the **recipe reference**
/// and the device.
///
/// The seed has to be stable across rebuilds (so the image reproduces) and distinct
/// per build point (so two images never claim the same PARTUUID). The recipe reference
/// is exactly that, and — unlike the kernel commit — every build has one: a
/// distro-package kernel pins no commit at all, and even where one exists, a kernel
/// bump is no reason for a board's disk identifiers to change.
///
/// Distinctness is not cosmetic here. Under depthcharge the rootfs PARTUUID is baked
/// into the kernel's signed command line, so two recipes that shared one would
/// produce two cards a kernel cannot tell apart.
fn image_identity(recipe: &str, build: &ResolvedBuild) -> image::ImageIdentity {
    image::ImageIdentity::derive(recipe, &build.device)
}

/// Publish a provisioned root's package manifest beside the image and describe it for
/// the provenance document.
///
/// Copies `base_manifest` — which lives in the work dir, beside the tree it describes —
/// into `out_dir` as `name`, emits it as an artifact of kind `kind`, and returns the
/// record naming it, its sha256 and its package count.
///
/// One implementation for both roots, because a divergence would show up as two
/// sections of one document disagreeing about what a `[…_sandbox]` block means, which
/// is the kind of drift a reader has no way to detect.
fn publish_root_manifest(
    out_dir: &std::path::Path,
    name: &str,
    kind: &str,
    suite: &str,
    architecture: &str,
    base_manifest: &std::path::Path,
    sink: &dyn boot2deb_engine::event::EventSink,
) -> Result<boot2deb_core::provenance::ProvisionedRootProvenance, Box<dyn std::error::Error>> {
    let published = out_dir.join(name);
    let bytes = std::fs::read(base_manifest)
        .map_err(|e| format!("read the base manifest {}: {e}", base_manifest.display()))?;
    boot2deb_engine::publish::write(&published, &bytes)?;
    emit_artifact(sink, "image", kind, &published);
    Ok(boot2deb_core::provenance::ProvisionedRootProvenance {
        suite: suite.to_string(),
        architecture: architecture.to_string(),
        manifest: name.to_string(),
        manifest_sha256: boot2deb_engine::blobs::sha256_hex(&bytes),
        // Comments and blank lines are the manifest's own framing, not packages.
        package_count: String::from_utf8_lossy(&bytes)
            .lines()
            .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
            .count(),
    })
}

/// Materialize the locked `extra_debs` that `target` wants, verified against their
/// pinned hashes, and return their paths in the store.
///
/// One function for both consumers — the ffmpeg stage's build pool and the image's
/// local apt repo — so the two cannot disagree about which entry belongs where.
/// A set with nothing for this target stages no step at all: an empty `extra-debs`
/// step in a build that pins none would read as work that was skipped.
fn materialize_extra_debs(
    lock: &boot2deb_core::lock::Lock,
    root: &ConfigRoot,
    target: ExtraDebTarget,
    sink: &dyn boot2deb_engine::event::EventSink,
) -> Result<Vec<PathBuf>, Box<dyn std::error::Error>> {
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
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::{Cli, Command};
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
    fn checked(recipe: &str, flags: &[&str]) -> Result<(), String> {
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
        let userspace = crate::config::enabled_userspace(trees, &args.userspace).unwrap();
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
    fn saving_a_builds_findings_keeps_what_changed_beside_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = ConfigRoot::new(tmp.path());
        let shipped = crate::testsupport::repo_root();
        let point = BuildPoint::parse("turing-rk1/forky").unwrap();
        let path = tmp.path().join("recipes/turing-rk1/forky.lock");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let built = shipped.lock(&point).unwrap();
        // Another build captured a snapshot while this one ran.
        let mut now = built.clone();
        now.snapshot = Some(SnapshotPin {
            timestamp: "20260101T000000Z".into(),
            mode: SnapshotMode::Off,
        });
        pins::write_lock(&path, &now).unwrap();
        let solved = tmp.path().join("solved.pkgs");
        std::fs::write(&solved, "a 1\n").unwrap();
        let digest = boot2deb_engine::blobs::sha256_hex(b"a 1\n");
        let save = |sha: &str| {
            save_back(
                &root,
                &point,
                &built,
                SaveBack {
                    outputs: None,
                    snapshot: None,
                    manifest: Some((&solved, sha)),
                },
            )
        };
        let (_, rewritten) = save(&digest).unwrap();
        assert_eq!(
            rewritten.unwrap(),
            crate::inventory::lock_digest(&root, &point).unwrap()
        );
        let saved = root.lock(&point).unwrap();
        let rootfs = saved.rootfs.as_ref().unwrap();
        assert_eq!(rootfs.manifest_sha256.as_deref(), Some(digest.as_str()));
        assert_eq!(saved.snapshot, now.snapshot);
        let committed = root.lock_sibling(&point, &rootfs.manifest).unwrap();
        assert_eq!(std::fs::read(&committed).unwrap(), b"a 1\n");

        // An update moved a pin: nothing is written.
        let mut moved = saved.clone();
        moved.kernel.as_mut().unwrap().commit = "f".repeat(40);
        pins::write_lock(&path, &moved).unwrap();
        std::fs::write(&committed, "theirs").unwrap();
        let err = save(&digest).unwrap_err().to_string();
        assert!(err.contains("was changed while this build ran"), "{err}");
        assert_eq!(root.lock(&point).unwrap(), moved);
        assert_eq!(std::fs::read(&committed).unwrap(), b"theirs");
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
        args.work_dir = Some(tmp.path().join("w"));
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
