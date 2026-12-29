//! `update`: resolve upstream refs, pin the rkbin blobs, and write the recipe's `.lock`.
//!
//! The sole path that consults upstream, since `build` reads only the lock. An
//! omitted per-tree ref flag re-pins the config layer's declared ref, so an authored
//! constraint bump propagates. A lock pinned to a bare commit sha is left alone as a
//! deliberate hand-pin ([`boot2deb_core::repin`]). The kernel, whose config declares
//! no ref, inherits the previous lock's. After the lock is written,
//! every pinned source is checked for re-fetch durability and any
//! ephemeral/unadvertised pin is flagged (advisory — it never blocks the write).

mod nuget;

use crate::args::UpdateArgs;
use crate::config::{
    default_patches_checkout, extra_debs_store, git_pins, preflight_config, unclaimed_series,
};
use crate::render::{advise, print_columns, print_event_at, warn, Verbosity};
use boot2deb_core::hex::short;
use boot2deb_core::lock::Lock;
use boot2deb_core::model::{Overrides, ResolvedBuild, SupportStatus};
use boot2deb_core::pins::PinKind;
use boot2deb_core::repin::Refs;
use boot2deb_core::{resolve_recipe, BuildPoint, ConfigRoot};
use boot2deb_engine::event::{Event, Step};
use boot2deb_engine::extradebs::DebStore;
use boot2deb_engine::lockcheck::kernel_config_sha256;
use boot2deb_engine::publish::{self, Staged};
use boot2deb_engine::{extradebs, pins, sources};
use nuget::{AppNuget, NoDotnetApps};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Refuse a ref flag for a source `build` does not have, before anything is resolved.
fn refuse_absent_refs(recipe: &str, args: &UpdateArgs, build: &ResolvedBuild) -> Result<()> {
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
                build.compiles(&PinKind::Kernel),
            ),
            (
                "--uboot-ref",
                args.uboot_ref.is_some(),
                build.compiles(&PinKind::Uboot),
            ),
            (
                "--tfa-ref",
                args.tfa_ref.is_some(),
                build.compiles(&PinKind::Tfa),
            ),
            (
                "--userspace-ref",
                !args.userspace_refs.is_empty(),
                !trees.is_empty(),
            ),
            (
                "--ffmpeg-base-ref",
                args.ffmpeg_base_ref.is_some(),
                build.compiles(&PinKind::FfmpegBase),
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

/// The refs `args` gives, each for the source it is for.
fn ref_flags(args: &UpdateArgs) -> Vec<(PinKind, String)> {
    let one = [
        (PinKind::Kernel, &args.kernel_ref),
        (PinKind::Uboot, &args.uboot_ref),
        (PinKind::Tfa, &args.tfa_ref),
        (PinKind::FfmpegBase, &args.ffmpeg_base_ref),
        (PinKind::FfmpegRockchip, &args.ffmpeg_rockchip_ref),
    ];
    let one = one
        .into_iter()
        .filter_map(|(kind, given)| Some((kind, given.clone()?)));
    let trees = args.userspace_refs.iter();
    let trees = trees.map(|(name, given)| (PinKind::Userspace(name.clone()), given.clone()));
    one.chain(trees).collect()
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
        let revision = pin.revision.map(|r| format!("revision {r}"));
        let patches = pin.patches.as_ref().map(|applied| {
            let (series, digest) = (applied.series.join(", "), short(&applied.sha256));
            format!("patches {series} ({digest})")
        });
        let note = revision.into_iter().chain(patches).collect::<Vec<_>>();
        let note = note.join(", ");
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
        rows.push(row("rootfs".into(), &release, "", String::new()));
    }
    rows
}

/// The name of `point`'s lock file without its extension (`forky+jellyfin`), which the
/// files beside the lock are named after too. The device is the folder they are in, so it
/// is no part of their names.
fn leaf(point: &BuildPoint) -> String {
    let reference = point.reference();
    match reference.rsplit_once('/') {
        Some((_, leaf)) => leaf.to_string(),
        None => reference,
    }
}

/// Run `update <recipe>`.
///
/// `point` can be a *variant* of the recipe. Every path here comes from the point, so a
/// variant's lock and solved manifest are beside the recipe's own and never replace them.
pub(crate) fn run(
    root: &ConfigRoot,
    point: &BuildPoint,
    args: UpdateArgs,
    verbosity: Verbosity,
) -> Result<()> {
    let reference = point.reference();
    let recipe = reference.as_str();
    let build = resolve_recipe(root, recipe, &Overrides::default())?;
    // Validate the local config invariants (image geometry, kernel-fragment and
    // apt-keyring existence) before resolving/committing the lock, so a bad
    // `rootfs_offset` or a typo'd fragment fails here rather than being pinned into
    // the lock and failing at the next build.
    let assets = preflight_config(root, &build)?;
    refuse_absent_refs(recipe, &args, &build)?;
    // A variant's *first* update inherits the recipe's lock instead of starting bare.
    // A feature selection is the only thing that differs from the recipe, so every
    // source axis should start where the recipe already pinned it — otherwise the
    // variant would demand a `--kernel-ref` the operator never chose and could easily
    // answer differently, silently building the "same" image against another kernel.
    let own = crate::recipelock::read(root, point)?;
    let prev = match &own {
        None if point.is_variant() => crate::recipelock::read(root, &point.authored())?,
        own => own.clone(),
    };
    let refs = Refs::choose(recipe, &build, &ref_flags(&args), prev.as_ref())?;
    // The `patches` checkout whose HEAD pins the series: the explicit flag, else the
    // config root's sibling — anchored to `--root` so the same tree is read whichever
    // directory `update` runs from.
    let patches_path = args
        .patches_path
        .unwrap_or_else(|| default_patches_checkout(root));
    let app_nuget = AppNuget::for_build(root, point, &build, verbosity)?;
    let nuget: &dyn pins::NugetResolver = match &app_nuget {
        Some(resolver) => resolver,
        None => &NoDotnetApps,
    };
    let kernel_config = kernel_config_sha256(&build, &assets)?;
    // The previous lock's sources are the ones the new lock will pin, unless the config
    // has moved one. Listed at once, and read again for the durability warnings below.
    let expected = prev.iter().flat_map(git_pins);
    let remotes = sources::RemoteRefs::expecting(
        expected.filter_map(|pin| pin.git().map(|(url, _)| url.to_string())),
    );
    let opts = pins::UpdateOptions {
        refs: &refs,
        previous: prev.as_ref(),
        remotes: &remotes,
        patches_path: &patches_path,
        source_date_epoch: crate::clock::now_secs()?,
        kernel_config_sha256: kernel_config.as_deref(),
        kmod_local_patches: &assets.kmod_local_patches,
        nuget,
    };
    let lock = pins::resolve_lock(&build, &opts)?;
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
    let sidecars = app_nuget.map(AppNuget::into_staged).unwrap_or_default();
    write(root, point, own.as_ref(), &lock, &sidecars)?;
    // Every pin that moved because a config constraint did, and not because the caller
    // asked for it.
    for bump in &refs.bumps {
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

    advise_durability(recipe, &lock, &remotes);
    // Pinning a new version of a patched source is the first step of adopting it, and the
    // claim is widened once the patches are known to apply. So this is said and not refused. It
    // reads only the manifests on disk, and a build would otherwise say it much later.
    if lock.patches.is_some() {
        for series in unclaimed_series(&patches_path, &lock)? {
            advise(format!(
                "{series} — a build will refuse it. {}",
                series.remedy(recipe)
            ));
        }
    }
    advise_claim(root, point, prev.as_ref(), &lock)
}

/// Put `lock` in place of `point`'s, with the files beside it that it pins by digest.
/// `own` is the lock as it was when this run started, which everything in the new one was
/// decided from.
fn write(
    root: &ConfigRoot,
    point: &BuildPoint,
    own: Option<&Lock>,
    lock: &Lock,
    sidecars: &[Staged],
) -> Result<()> {
    let path = root.lock_path(point)?;
    let _guard = crate::recipelock::guard(root, point, false)?;
    if crate::recipelock::read(root, point)?.as_ref() != own {
        return Err(format!(
            "{} was changed while this update ran, and writing now would undo that \
             change — run the update again",
            path.display()
        )
        .into());
    }
    publish::publish_with(sidecars, || pins::write_lock(&path, lock))?;
    println!("wrote {}", path.display());
    Ok(())
}

/// Say which sources of `lock` are not pinned to a durable release tag: the tip of a
/// branch, or a commit that no ref has, which may exist only in a local checkout.
///
/// Read from the listing that resolved each pin, with no ancestry fetch. `verify-sources`
/// has the full probe. It never blocks the write, since who pins such a source decides
/// that.
fn advise_durability(recipe: &str, lock: &Lock, remotes: &sources::RemoteRefs) {
    let mut flagged = false;
    for pin in git_pins(lock) {
        let Some((url, commit)) = pin.git().filter(|_| pin.kind != PinKind::Rkbin) else {
            continue;
        };
        let axis = &pin.kind;
        match remotes.pin_warning(url, &pin.reference, commit) {
            sources::PinWarning::Durable => {}
            sources::PinWarning::Ephemeral(branch) => {
                flagged = true;
                warn(format!(
                    "{axis} pins the tip of branch '{branch}' — a force-push, a rebase or a \
                     delete can orphan it; pin a release tag for durability"
                ));
            }
            sources::PinWarning::Unadvertised => {
                flagged = true;
                advise(format!(
                    "{axis} commit {} is advertised by no tag or branch on {url} — if it exists \
                     only in a local checkout this pin is NOT reproducible from upstream",
                    short(commit),
                ));
            }
            sources::PinWarning::Skipped(reason) => {
                advise(format!("could not check {axis} pin durability: {reason}"));
            }
        }
    }
    if flagged {
        advise(format!(
            "a durable pin is a release tag, which can always be fetched again; \
             `boot2deb verify-sources {recipe}` has the full reachability report"
        ));
    }
}

/// Say what a re-pin from `prev` to `lock` did to the recipe's `[support]` claim, and to
/// the support matrix that is generated from the pins.
///
/// A `validated` claim says that an image from *these* pins booted, so moving any of them
/// retires that evidence. This is the only moment that both locks exist to compare. The
/// lock is written already, and re-validating is the operator's decision.
///
/// The claim is the recipe's and no variant has it, so a variant is left out. On its
/// first update `prev` is the recipe's own lock, which is another build.
fn advise_claim(
    root: &ConfigRoot,
    point: &BuildPoint,
    prev: Option<&Lock>,
    lock: &Lock,
) -> Result<()> {
    if point.is_variant() {
        return Ok(());
    }
    let recipe = point.recipe();
    let (Some(prev), Some(claim)) = (prev, root.recipe(recipe)?.support) else {
        return Ok(());
    };
    let moved = boot2deb_core::support::pin_changes(prev, lock);
    // An update that moved nothing changes neither the claim nor the matrix. A `patches`
    // commit that changes no patch applied here keeps the claim, and the matrix shows it.
    if moved.is_empty() && prev.patches == lock.patches {
        return Ok(());
    }
    if claim.status == SupportStatus::Validated && !moved.is_empty() {
        warn(format!(
            "recipe '{recipe}' claims support = \"validated\" as of {}, but this update moved \
             its pins:\n    {}\n  that claim now describes a combination nothing has booted — \
             re-validate on hardware and update the date, or set status = \"expected\" until \
             you do",
            claim.date,
            moved.join("\n    ")
        ));
    }
    advise(
        "this re-pin can change the generated support matrix — regenerate it:\n    \
         boot2deb support-matrix --markdown > docs/src/reference/support-matrix.md",
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What [`refuse_absent_refs`] says to an `update` command line, against the shipped
    /// config.
    fn checked(recipe: &str, flags: &[&str]) -> std::result::Result<(), String> {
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
            "app:jellyfin".into(),
            "v12.4".into(),
            "jc".into(),
            "revision 1, patches jellyfin (a5a5a5a5a5a5)".into(),
        ]));
        assert!(rows
            .iter()
            .any(|r| r[0] == "kernel" && r[3].starts_with("revision 1, patches ")));

        let recipe = "asus-c201/forky";
        let rows = summary_rows(
            &root.lock(&BuildPoint::parse(recipe).unwrap()).unwrap(),
            &build(recipe),
        );
        assert!(rows[0][3].contains("distro package"), "{rows:?}");
        assert!(rows.iter().any(|r| r[0] == "u-boot" && r[1] == "none"));
    }
}
