//! `verify-packages`: does the archive contain what the recipe asks for?
//!
//! A recipe's package list is config like any other. It is the one part of it the
//! config tree cannot check on its own. Whether `forky` ships
//! `firmware-misc-nonfree` is a fact about an archive, rather than about a TOML
//! file.
//!
//! Left unchecked it is found at resolve time, after every compile node has already
//! run. It is also found badly. A top-level include naming nothing fails the *whole*
//! resolve, so the failure says the set was unsatisfiable and never which packages were
//! the problem.
//!
//! This asks the question directly, per recipe, before anything is built. It runs the
//! read half of a resolve: release, indexes, stop. One pass therefore checks every
//! package at once, and nothing is downloaded, unpacked, or executed.
//!
//! Read-only and network-only: no build, no sandbox, no hardware. A missing package
//! exits non-zero, so CI can gate a board's recipes on it.

use crate::args::VerifyPackagesArgs;
use crate::config::{apt_repos, preflight_config, PinnedBuild, Staleness};
use crate::render::{advise, print_json, verdict};
use crate::sandboxes;
use boot2deb_core::model::{Overrides, ResolvedBuild, ResolvedImage};
use boot2deb_core::resolve::UnreachableSuite;
use boot2deb_core::{resolve_recipe, BuildPoint, ConfigRoot};
use boot2deb_engine::archive::{
    AvailabilityReport, ClosureReport, Conflict, PackageSetReport, Refusal,
};
use boot2deb_engine::Archive;
use serde_json::json;
use std::collections::BTreeSet;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Run `verify-packages <recipe>`.
///
/// A recipe with no lock is asked about too, against the live archive: a new board's
/// package list is wrong or right before anything pins its sources. A lock that the config
/// has moved away from is refused, because its captured snapshot can be another suite's.
pub(crate) fn run(
    root: &ConfigRoot,
    point: BuildPoint,
    args: VerifyPackagesArgs,
    json_out: bool,
) -> Result<()> {
    let reference = point.reference();
    let recipe = reference.as_str();
    let (build, lock) = if root.lock_path(&point)?.exists() {
        let pinned = PinnedBuild::load(root, point, &Overrides::default(), Staleness::Enforce)?;
        (pinned.build, Some(pinned.lock))
    } else {
        (resolve_recipe(root, recipe, &Overrides::default())?, None)
    };
    // A package set is an image's; a u-boot deliverable installs nothing from an
    // archive, so there is nothing here to hold one to.
    let ib = build.as_image().ok_or_else(|| {
        format!(
            "recipe '{recipe}' has deliverable = \"uboot\": it resolves no suite and no \
             rootfs package set, so there is nothing to verify against an archive"
        )
    })?;
    let image = ib.image;

    // Names this build *produces* rather than installs. A media-accel provider feature
    // declares `requires_media_accel`, which is exactly the statement that its packages
    // come from the SoC's source trees and reach the rootfs through the build's own
    // local pool — a pool that does not exist until a build runs, so the archives are
    // rightly silent about them. Set aside rather than queried, so a real miss is not
    // buried among three names that were never going to be there.
    let built_here = locally_built(root, &build)?;
    let query: Vec<String> = image
        .rootfs_packages
        .iter()
        .filter(|name| !built_here.contains(*name))
        .cloned()
        .collect();

    // The archives a build would resolve against. Verifying against a different archive
    // than the build resolves from would not be a verification.
    let archive = sandboxes::archive_for(&build, lock.as_ref(), args.snapshot.snapshot)?;
    let keyring = sandboxes::keyring(root, &build.distro, &args.keyring)?;
    let apt_repos = apt_repos(image, &preflight_config(root, &build)?);

    if !json_out {
        println!(
            "asking {} {} for {} package name(s) named by {recipe} (indexes only, no download)\n",
            build.arch,
            image.suite,
            query.len(),
        );
    }
    // Both questions in one call: whether every name is there, and then whether what they
    // depend on can be installed. The second is not asked when a name is missing.
    let PackageSetReport {
        availability: report,
        closure,
    } = boot2deb_engine::archive::check(ib, &archive, &keyring, &apt_repos, &query)?;

    // Every name this build puts in its own local pool rather than taking from an
    // archive. The resolve above cannot see any of it — the pool does not exist until a
    // build runs — so a refusal naming one of these is the check's blind spot rather
    // than a real gap, and is reported as such instead of failing the recipe.
    let mut supplied_locally = built_here.clone();
    supplied_locally.extend(extra_deb_names(image));
    let (explained, unexplained): (Vec<_>, Vec<_>) = closure
        .iter()
        .flat_map(|c| &c.refusals)
        .partition(|refusal| satisfiable_by(&refusal.requirement, &supplied_locally));
    let findings = Findings {
        recipe,
        build: &build,
        image,
        built_here: &built_here,
        asked: query.len(),
        report: &report,
        closure: closure.as_ref(),
        explained,
        unexplained,
        conflicts: closure.iter().flat_map(|c| &c.conflicts).collect(),
        unreachable: boot2deb_core::resolve::unreachable_suites(root).unwrap_or_default(),
    };
    if json_out {
        findings.print_json(&archive)?;
    } else {
        findings.print();
    }
    findings.verdict()
}

/// What the archives said about one recipe's package set.
struct Findings<'a> {
    recipe: &'a str,
    build: &'a ResolvedBuild,
    image: &'a ResolvedImage,
    /// The names the build produces itself, which no archive was asked for.
    built_here: &'a BTreeSet<String>,
    /// How many names the archives were asked for.
    asked: usize,
    report: &'a AvailabilityReport,
    /// `None` when a name is missing, since no closure was resolved then.
    closure: Option<&'a ClosureReport>,
    /// The refused dependencies that this build supplies itself.
    explained: Vec<&'a Refusal>,
    /// The refused dependencies that nothing supplies, which fail the recipe.
    unexplained: Vec<&'a Refusal>,
    /// Two archive packages that clash. Neither is missing, so nothing this build supplies
    /// itself can answer one, and every conflict fails the recipe.
    conflicts: Vec<&'a Conflict>,
    /// The conditional package entries naming a suite this tree never builds. Reported here
    /// because this is the command about whether a recipe's package set is right, and it
    /// is the one failure enumerating suites can hide: the entry simply never applies, so
    /// the package goes missing with nothing said. Advice rather than a verdict — a tree
    /// may legitimately contain a layer ahead of the recipe that will use it — so it does
    /// not change the exit code.
    unreachable: Vec<UnreachableSuite>,
}

impl Findings<'_> {
    /// Whether every name is there and everything they depend on can be installed.
    fn closes(&self) -> bool {
        self.report.is_complete()
            && self.closure.is_some()
            && self.unexplained.is_empty()
            && self.conflicts.is_empty()
    }

    /// The `--json` document. `archive` is what was asked.
    fn print_json(&self, archive: &Archive) -> Result<()> {
        let Self {
            recipe,
            build,
            image,
            built_here,
            report,
            closure,
            explained,
            unexplained,
            conflicts,
            unreachable,
            ..
        } = self;
        print_json(&json!({
            "recipe": recipe,
            "distro": &build.distro.name,
            "suite": &image.suite,
            "architecture": build.arch.debian_arch(),
            "pockets": archive.pockets.iter().map(|p| json!({
                "suite": p.suite, "mirrors": p.mirrors(),
            })).collect::<Vec<_>>(),
            "present": report.present,
            "provided": report.provided.iter().map(|(name, providers)| json!({
                "name": name, "providers": providers,
            })).collect::<Vec<_>>(),
            "missing": report.missing,
            "built_here": built_here,
            "unreachable_suites": unreachable.iter().map(|u| json!({
                "layer": u.layer, "package": u.package, "suite": u.suite,
            })).collect::<Vec<_>>(),
            // Absent, not empty, when the name check failed: no closure was
            // resolved, which is a different statement than one that refused nothing.
            "closure": closure.map(|c| json!({
                // Null where the resolution did not finish, so a consumer can tell
                // "closed at nothing" from "never closed".
                "installed": c.installed,
                // Split the way the verdict splits: `refusals` is what the recipe
                // has to correct, `supplied_locally` is what this check cannot see.
                "refusals": unexplained.iter().map(|r| json!({
                    "requirement": r.requirement,
                    "required_by": r.required_by,
                    "reason": r.reason,
                })).collect::<Vec<_>>(),
                "supplied_locally": explained.iter().map(|r| json!({
                    "requirement": r.requirement,
                    "required_by": r.required_by,
                })).collect::<Vec<_>>(),
                "conflicts": conflicts.iter().map(|c| json!({
                    "stated_by": c.stated_by,
                    "relation": c.relation,
                    "against": c.against,
                })).collect::<Vec<_>>(),
            })),
            "result": verdict(self.closes()),
        }))
    }

    /// The findings, one line each, then what they add up to.
    fn print(&self) {
        let Self {
            recipe,
            build,
            image,
            built_here,
            report,
            closure,
            explained,
            unexplained,
            conflicts,
            unreachable,
            ..
        } = self;
        for (name, providers) in &report.provided {
            println!(
                "provided : {name} — also satisfiable by {}",
                providers.join(", ")
            );
        }
        for name in *built_here {
            println!("built    : {name} (this build produces it; not asked of the archive)");
        }
        for name in &report.missing {
            println!("MISSING  : {name}");
        }
        for u in unreachable {
            println!(
                "note     : {} in {} names suite '{}', which no recipe in this tree builds \
                 — check the spelling",
                u.package, u.layer, u.suite,
            );
        }
        for refusal in explained {
            println!(
                "local    : {} requires {} — supplied by this build, not by an archive",
                refusal.required_by, refusal.requirement,
            );
        }
        for refusal in unexplained {
            println!(
                "UNSATISFIED: {} requires {}, and {}",
                refusal.required_by, refusal.requirement, refusal.reason,
            );
        }
        for conflict in conflicts {
            println!(
                "CONFLICT : {} states {}, which names {}",
                conflict.stated_by, conflict.relation, conflict.against,
            );
        }
        println!();
        if self.closes() {
            print!(
                "OK: every package {recipe} names is available ({} from the archives, {} of them \
                 with alternative providers, {} built by this build)",
                report.present.len(),
                report.provided.len(),
                built_here.len(),
            );
            // A size only where the resolution actually finished. Where a locally
            // supplied dependency stopped it, there is no closure to have counted — and
            // saying so beats a number that would read as a set closing at nothing.
            match closure.and_then(|c| c.installed) {
                Some(installed) => println!(", and the set closes at {installed} package(s)."),
                None => println!(
                    ". The closure was not counted: it stops at the {} requirement(s) above that \
                     this build supplies itself, which a resolve cannot see yet.",
                    explained.len(),
                ),
            }
        } else if !unexplained.is_empty() {
            println!(
                "every name {recipe} lists is in {} {}, but {} of their dependencies cannot be \
                 satisfied from it. A package whose dependency is missing still installs — dpkg \
                 configures with --force-depends — and leaves an image that cannot configure \
                 packages at all, including unrelated ones.",
                build.arch,
                image.suite,
                unexplained.len(),
            );
        } else if !conflicts.is_empty() {
            println!(
                "every name {recipe} lists is in {} {}, but {} pair(s) of the packages it would \
                 install cannot be installed together. Drop one package of each pair, or the \
                 package that pulls it in.",
                build.arch,
                image.suite,
                conflicts.len(),
            );
        } else {
            println!(
                "{} of {} package name(s) are not in {} {}.",
                report.missing.len(),
                self.asked,
                build.arch,
                image.suite,
            );
            if !image.extra_debs.is_empty() {
                advise(format!(
                    "this recipe also pulls {} pre-built .deb(s) from outside the mirror. \
                     A name one of those supplies reaches the rootfs through the build's local \
                     pool and is listed above as missing, because the archives genuinely do not \
                     contain it.",
                    image.extra_debs.len()
                ));
            }
        }
    }

    /// The error of a set that cannot be installed.
    fn verdict(&self) -> Result<()> {
        let Self {
            recipe,
            build,
            image,
            report,
            unexplained,
            conflicts,
            ..
        } = self;
        if !report.is_complete() {
            return Err(format!(
                "{} package name(s) named by {recipe} are not available in {} {}: {}",
                report.missing.len(),
                build.arch,
                image.suite,
                report.missing.join(", "),
            )
            .into());
        }
        if unexplained.is_empty() && !conflicts.is_empty() {
            return Err(format!(
                "{} pair(s) of {recipe}'s package set conflict in {} {}: {}",
                conflicts.len(),
                build.arch,
                image.suite,
                conflicts
                    .iter()
                    .map(|c| format!("{} and {}", c.stated_by, c.against))
                    .collect::<Vec<_>>()
                    .join(", "),
            )
            .into());
        }
        if unexplained.is_empty() && conflicts.is_empty() {
            return Ok(());
        }
        Err(format!(
            "{} dependency requirement(s) of {recipe}'s package set cannot be satisfied in {} {}: {}",
            unexplained.len(),
            build.arch,
            image.suite,
            unexplained
                .iter()
                .map(|r| r.requirement.as_str())
                .collect::<Vec<_>>()
                .join(", "),
        )
        .into())
    }
}

/// The package names this build compiles rather than installs: those contributed by a
/// selected feature declaring `requires_media_accel`, and each app's deb.
///
/// That flag is the config tree's own statement that a feature's `.deb`s come from the
/// SoC's `[userspace]`/`[ffmpeg]` source trees instead of the Debian mirror, so it is
/// the one place this can be read from rather than guessed. An app declares its deb by
/// name. A build that selects neither returns an empty set and every name it lists is
/// asked of the archives.
fn locally_built(root: &ConfigRoot, build: &ResolvedBuild) -> Result<BTreeSet<String>> {
    let mut built = BTreeSet::new();
    // Filtered to the suite being built, like the merged set itself: a conditional entry
    // that does not apply here contributes no package, so naming it as "built by this
    // build" would set aside something the build never installs.
    let suite = build
        .image
        .as_ref()
        .map(|i| i.suite.as_str())
        .unwrap_or_default();
    let distro = build.distro.name.as_str();
    for name in build.image.iter().flat_map(|i| &i.features) {
        let feature = root.feature(name)?;
        if feature.requires_media_accel {
            built.extend(
                feature
                    .packages
                    .iter()
                    .filter(|entry| entry.applies_to(distro, suite))
                    .map(|entry| entry.name().to_string()),
            );
        }
    }
    // Each app's deb is compiled by this build, whatever the archive also contains under
    // that name: the image installs the build's own.
    built.extend(
        build
            .image
            .iter()
            .flat_map(|i| &i.apps)
            .map(|a| a.deb.clone()),
    );
    Ok(built)
}

/// The package name each `[[extra_debs]]` entry supplies, read off its filename.
///
/// A pre-built `.deb` is pinned by URL or path and a sha256, and nothing in the config
/// states what package is inside it — the name is in the file, and reading it would mean
/// downloading and unpacking every pin, which is exactly what this command promises not
/// to do. The archive's own filename convention records it instead:
/// `<package>_<version>_<arch>.deb`, so the text before the first `_` is the name.
///
/// Used only to explain a refusal, never to claim a package is present. A filename that
/// does not follow the convention simply explains nothing, and the refusal it would have
/// covered is reported — the safe direction for a heuristic.
fn extra_deb_names(image: &boot2deb_core::model::ResolvedImage) -> BTreeSet<String> {
    image
        .extra_debs
        .iter()
        .filter_map(|deb| deb.locator().ok())
        .map(|locator| match locator {
            boot2deb_core::model::ExtraDebLocator::Url(s)
            | boot2deb_core::model::ExtraDebLocator::Path(s) => s,
        })
        .filter_map(|locator| locator.rsplit('/').next())
        .filter_map(|file| file.split('_').next())
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect()
}

/// Whether any name in `supplied` satisfies the dependency group `requirement`.
///
/// The requirement is the archive's own text for the group. Only the name is
/// compared — a local `.deb` is pinned by digest and this cannot know its version, so
/// claiming a *constraint* is met would be a claim the check cannot support. The version
/// is the build's own problem, and the build is where it is checked.
fn satisfiable_by(requirement: &str, supplied: &BTreeSet<String>) -> bool {
    boot2deb_core::debdep::groups(requirement)
        .flat_map(|group| group.alternatives)
        .any(|alternative| supplied.contains(alternative.name))
}
