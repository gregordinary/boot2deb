//! `verify-patches`: the patch gate — dry-run the locked series with `git am --3way`.
//!
//! Every patch axis is covered. The kernel axis verifies the `kernel` scope, plus
//! `ffmpeg` and `userspace` when the series includes patches for them. The u-boot
//! axis verifies the `uboot` scope. Each app that applies a series verifies its `app`
//! scope against the app's tree and its `app_packaging` scope against the packaging
//! tree.
//!
//! A recipe verifies every axis it has, each against its own version. A u-boot
//! series makes no claim about a kernel, nor an app series about either. Reporting
//! them at one target would misdescribe all but one of them.
//!
//! Each tree is either an explicit `--<tree>-path` checkout, or, when omitted,
//! auto-fetched at its locked pin into a durable cache. A fresh clone can therefore
//! verify with no hand-cloned trees.
//!
//! The patches checkout itself is resolved the same way `build` resolves it
//! (explicit, `../patches`, or auto-fetched at the pinned commit from the lock's own
//! record of where it came from). Unlike `build`, the pin is reported rather than
//! enforced.
//!
//! A local checkout is read as it stands, so that a patch being written can be gated
//! before it is committed. When that checkout is not the pinned commit, the run says
//! so. Its verdict is then about the working tree rather than about the series the
//! lock pins.

use crate::args::{SourceArgs, VerifyArgs};
use crate::config::{fetch_verify_tree, resolve_patches_source, PinnedBuild, Staleness};
use crate::render::{
    advise, print_event_at, print_event_beside_json, print_json, verdict, warn, Verbosity,
};
use boot2deb_core::model::{Overrides, ResolvedBuild, UserspaceTree};
use boot2deb_core::series::Scope;
use boot2deb_core::{BuildPoint, ConfigRoot, PatchSeries, RangeMatch, SeriesSet};
use boot2deb_engine::event::Event;
use boot2deb_engine::git::PinnedTree;
use boot2deb_engine::patches::PatchFailure;
use boot2deb_engine::{patches, pins};
use serde_json::json;
use std::path::{Path, PathBuf};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// One tree to verify: its narrowed series, and where the tree to apply it to is from.
#[derive(Debug)]
struct ResolvedTree {
    /// Tree label for messages (`"kernel"`, `"uboot"`, `"app jellyfin"`, …).
    label: String,
    /// Patches-repo-relative labels this version selects, in apply order.
    series: Vec<String>,
    /// The checkout to apply them to.
    checkout: Checkout,
    /// What that checkout is at, for messages.
    target: String,
}

/// The tree a series is applied to.
#[derive(Debug, PartialEq)]
enum Checkout {
    /// An explicit `--<tree>-path`, used as it stands.
    Given(PathBuf),
    /// The locked pin, from the shared cache. Fetched when its turn comes and released
    /// once its verdict is in, so a run has one cached tree at a time: two commands
    /// that verify the same trees then queue for each one rather than each waiting for
    /// the tree the other has.
    Pinned(VerifySource),
}

/// Run `verify-patches <recipe>`.
///
/// Under `--json` the *verdict* is one document and the only thing on stdout — per axis,
/// how many patches applied and every one that did not. The fetches and `git am` runs
/// still stream like a build stage, on stderr, because what `git` said is the evidence a
/// failing CI log has to contain.
pub(crate) fn run(
    root: &ConfigRoot,
    point: BuildPoint,
    args: VerifyArgs,
    json_out: bool,
    verbosity: Verbosity,
) -> Result<()> {
    let pinned = PinnedBuild::load(root, point, &Overrides::default(), Staleness::Warn)?;
    let (build, lock) = (&pinned.build, &pinned.lock);
    let recipe = pinned.reference.as_str();
    refuse_absent_sources(&args.sources, build, recipe)?;
    let sink = move |e: Event| {
        if json_out {
            print_event_beside_json(verbosity, &e)
        } else {
            print_event_at(verbosity, &e)
        }
    };

    // Both axes read the same `patches` checkout at the same commit, so resolve it
    // once from whichever pin this recipe has. Nothing to verify when it has
    // neither: report it and succeed, rather than failing on a checkout the build
    // would never read.
    let Some(checkout_pin) = lock
        .patches
        .as_ref()
        .or(lock.uboot_patches.as_ref())
        .or(lock.apps.iter().find_map(|a| a.patches.as_ref()))
    else {
        if json_out {
            // A recipe with no series is a pass over an empty axis list, not a
            // different document: the same fields, all empty.
            print_json(&json!({
                "recipe": recipe, "axes": [], "failures": [], "result": verdict(true),
            }))?;
        } else {
            println!(
                "verify-patches {recipe}: this recipe applies no patch series (nothing to verify)"
            );
        }
        return Ok(());
    };
    let (patches, _dev) = resolve_patches_source(
        args.patches.patches_path.as_deref(),
        args.patches.patches_url.as_deref(),
        checkout_pin,
        root,
        &sink,
    )?;
    let patches_root = patches.path();
    // This gate reads the series off the checkout as it stands, which is what patch
    // co-development needs — but it makes a green ambiguous, because it is then a
    // verdict on the working tree rather than on the series the lock pins. Say which
    // one was measured whenever the two can differ. Silent in the ordinary case: an
    // auto-fetched checkout is a detached tree at the pin, so it never drifts.
    if let Some(drift) = pins::patches_drift(patches_root, &checkout_pin.commit)? {
        warn(format!(
            "{drift} — verifying the working tree's series, not the pinned one"
        ));
    }

    // Unreachable entries across every series either axis selects — a warning rather
    // than an error, because a dead entry breaks nothing; it is only clutter, and a
    // ledger that only grows becomes unreadable. Retiring one is safe: an old lock
    // pins an old `patches` commit whose tree still has the manifest line and the
    // file.
    for pin in lock
        .patches
        .iter()
        .chain(lock.uboot_patches.iter())
        .chain(lock.apps.iter().filter_map(|a| a.patches.as_ref()))
    {
        for (name, series) in SeriesSet::load(patches_root, &pin.series)?.iter() {
            report_unreachable(name, series)?;
        }
    }

    let mut trees = Vec::new();
    trees.extend(kernel_axis(build, lock, patches_root, &args)?);
    trees.extend(uboot_axis(build, lock, patches_root, &args)?);
    trees.extend(app_axes(lock, patches_root)?);

    let on_failure = if args.keep_going {
        patches::OnFailure::KeepGoing
    } else {
        patches::OnFailure::Stop
    };
    let mut axes: Vec<AxisReport> = Vec::new();
    // The error of the patch a run without `--keep-going` stopped at.
    let mut stopped = None;
    for tree in &trees {
        let cached;
        let checkout = match &tree.checkout {
            Checkout::Given(path) => path,
            Checkout::Pinned(src) => {
                let pin = PinnedTree {
                    what: &src.what,
                    url: &src.source,
                    reference: &src.reference,
                    commit: &src.commit,
                };
                cached = fetch_verify_tree(&pin, root, &sink)?;
                cached.path()
            }
        };
        let series: Vec<&str> = tree.series.iter().map(String::as_str).collect();
        let (applied, failures) = match patches::verify_tree(
            patches_root,
            &series,
            checkout,
            &tree.label,
            &tree.target,
            on_failure,
        ) {
            Ok(result) => result,
            Err(e) => match e.patch_failure() {
                Some((applied, failure)) => {
                    stopped = Some(e);
                    (applied, vec![failure])
                }
                None => return Err(e.into()),
            },
        };
        axes.push(AxisReport {
            tree,
            applied,
            failures,
        });
        if stopped.is_some() {
            break;
        }
    }
    report(recipe, &axes, stopped, json_out)
}

/// What verifying one tree found.
struct AxisReport<'a> {
    tree: &'a ResolvedTree,
    applied: usize,
    failures: Vec<PatchFailure>,
}

/// Print the verdict, and return the error of a run in which a patch did not apply.
///
/// `stopped` is the error of the patch at which a run without `--keep-going` ended. `axes`
/// then ends with that patch's tree, and the trees after it have no verdict. The JSON
/// document lists that failure as it lists any other. The human form leaves it to the
/// error, which contains the same text.
fn report(
    recipe: &str,
    axes: &[AxisReport],
    stopped: Option<boot2deb_engine::EngineError>,
    json_out: bool,
) -> Result<()> {
    let failures: Vec<&PatchFailure> = axes.iter().flat_map(|a| &a.failures).collect();
    if json_out {
        print_json(&json!({
            "recipe": recipe,
            "axes": axes.iter().map(|a| json!({
                "axis": a.tree.label,
                "target": a.tree.target,
                "applied": a.applied,
                "failed": a.failures.len(),
            })).collect::<Vec<_>>(),
            "failures": failures.iter().map(|f| json!({
                "axis": f.tree, "patch": f.patch, "detail": f.detail,
            })).collect::<Vec<_>>(),
            "result": verdict(failures.is_empty()),
        }))?;
    }
    if let Some(e) = stopped {
        return Err(e.into());
    }
    if !json_out {
        for AxisReport {
            tree,
            applied,
            failures,
        } in axes
        {
            let (label, target) = (&tree.label, &tree.target);
            if failures.is_empty() {
                println!(
                    "verify-patches {recipe}: {label} series applies ({applied} patches) against \
                     {target}"
                );
            } else {
                println!(
                    "verify-patches {recipe}: {label} series has {} patch(es) that do not apply \
                     against {target} ({applied} applied)",
                    failures.len()
                );
            }
        }
        if !failures.is_empty() {
            // The whole point of the keep-going pass: every boundary in one report,
            // rather than one per re-run.
            println!("\n{} patch(es) did not apply:\n", failures.len());
            for f in &failures {
                println!("  [{}] {}\n{}\n", f.tree, f.patch, f.detail);
            }
        }
    }
    if failures.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{} patch(es) do not apply — each failing patch was skipped, so a rework may \
         change the results after it",
        failures.len()
    )
    .into())
}

/// The userspace tree that the `userspace` scope's patches apply to: the one that declares
/// `patched`. A SoC with none has no userspace patches either.
fn patched_userspace(build: &ResolvedBuild) -> Option<&UserspaceTree> {
    build
        .image
        .iter()
        .flat_map(|i| &i.userspace)
        .find(|t| t.patched)
}

/// Refuse a flag that sets the source of a tree this recipe has no patches for, as `build`
/// refuses one for a source it does not have.
fn refuse_absent_sources(args: &SourceArgs, build: &ResolvedBuild, recipe: &str) -> Result<()> {
    let patched: Vec<&str> = patched_userspace(build)
        .iter()
        .map(|t| t.name.as_str())
        .collect();
    crate::sourceflags::refuse_absent(recipe, &args.flags(build, !patched.is_empty()))?;
    crate::sourceflags::refuse_unknown(
        recipe,
        "--userspace-src",
        args.userspace_srcs.iter().map(|(name, _)| name.as_str()),
        &patched,
    )
}

/// The kernel-family trees (`kernel`, plus `ffmpeg`/`userspace` where the series
/// includes patches for them), or an empty list when the lock pins no kernel series.
///
/// This is where `--kernel` applies: the candidate question is about a kernel tree,
/// and it relaxes both the envelope verdict and the range match.
fn kernel_axis(
    build: &ResolvedBuild,
    lock: &boot2deb_core::lock::Lock,
    patches_root: &Path,
    args: &VerifyArgs,
) -> Result<Vec<ResolvedTree>> {
    let Some(pin) = lock.patches.as_ref() else {
        // A candidate kernel is meaningless without a kernel series to measure, and
        // silently ignoring it would report a green about a different question.
        if let Some(reference) = args.kernel.as_deref() {
            return Err(format!(
                "--kernel {reference} has nothing to measure: this recipe pins no kernel \
                 patch series"
            )
            .into());
        }
        return Ok(Vec::new());
    };
    // A patch series implies a tree to apply it to, so the lock pins both or neither.
    let (Some(kernel), Some(kernel_pin)) = (
        build.image.as_ref().and_then(|i| i.kernel.compiled()),
        lock.kernel.as_ref(),
    ) else {
        return Err(
            "the lock pins a kernel patch series but no kernel to apply it to — \
                    re-run `boot2deb update`"
                .to_string()
                .into(),
        );
    };
    let series = SeriesSet::load(patches_root, &pin.series)?;

    // A candidate kernel shows whether the series would survive it, without mutating the
    // lock. It also relaxes the match: a release candidate is read as its base
    // release, because an RC tree is exactly what the question is about, whereas the
    // locked path stays release-strict (the envelope claims released kernels).
    let candidate = args.kernel.as_deref();
    let reference = candidate.unwrap_or(&kernel_pin.reference);
    let mode = match candidate {
        Some(_) => RangeMatch::Candidate,
        None => RangeMatch::Release,
    };

    // Declared-intent gate: is the kernel under test in every composed series'
    // envelope? On the locked path one series that does not cover it fails the whole
    // set; a candidate is measured instead — see [`outside_envelope`].
    for (name, declared) in series.outside(Scope::Kernel, reference, mode)? {
        match outside_envelope(candidate.is_some(), reference, name, declared) {
            Envelope::Measure(note) => advise(note),
            Envelope::Refuse(err) => return Err(err.into()),
        }
    }
    let target = format!("{} @ {reference}", kernel_pin.id);

    let kernel_tree = match args.kernel_path.clone() {
        Some(p) => Checkout::Given(p),
        None if candidate.is_some() => {
            // A candidate is a ref the lock does not pin, so there is no commit to
            // fetch it by. Requiring an explicit tree keeps this from silently
            // verifying against the locked kernel and reporting a green about
            // a different question.
            return Err(format!(
                "--kernel {reference} needs a tree holding it: pass --kernel-path \
                 <checkout> (checked out at {reference}), since the lock pins no \
                 commit for a kernel it does not name"
            )
            .into());
        }
        None => {
            // A `--kernel-src` local checkout/URL overrides the configured upstream
            // for the fetch; the tree is still checked out at exactly the locked commit.
            let url = match args.sources.kernel.kernel_src.clone() {
                Some(s) => s,
                None => pins::kernel_source_url(&kernel.source)?,
            };
            Checkout::Pinned(VerifySource {
                source: url,
                reference: kernel_pin.reference.clone(),
                commit: kernel_pin.commit.clone(),
                what: "kernel".into(),
            })
        }
    };
    // Narrow each scope to the entries the kernel under test selects, composing the
    // series in the order the kernel names them. These decide whether a scope needs a
    // tree at all: a scope with no entries from any series contributes nothing to fetch.
    let kernel_series = owned(series.select(Scope::Kernel, reference, mode)?);
    let ffmpeg_series = owned(series.select(Scope::Ffmpeg, reference, mode)?);
    let userspace_series = owned(series.select(Scope::Userspace, reference, mode)?);

    let mut trees = vec![ResolvedTree {
        label: "kernel".into(),
        series: kernel_series,
        checkout: kernel_tree,
        target: target.clone(),
    }];

    // The ffmpeg/userspace series verify only for a media-accel build, which is the
    // only one containing those source trees; without them there is nothing to fetch or
    // apply against (the series' ffmpeg/userspace scopes, if any, are moot here).
    if let (Some(ff), Some(ff_pins)) = (
        build.image.as_ref().and_then(|i| i.ffmpeg.as_ref()),
        &lock.ffmpeg,
    ) {
        if let Some(checkout) = tree_for_scope(
            args.ffmpeg_path.clone(),
            &ffmpeg_series,
            VerifySource {
                source: args
                    .sources
                    .ffmpeg_base_src
                    .clone()
                    .unwrap_or_else(|| ff.base.git.clone()),
                reference: ff_pins.base.reference.clone(),
                commit: ff_pins.base.commit.clone(),
                what: "ffmpeg base".into(),
            },
        ) {
            trees.push(ResolvedTree {
                label: "ffmpeg".into(),
                series: ffmpeg_series,
                checkout,
                target: target.clone(),
            });
        }
    }
    let patched = patched_userspace(build);
    if let (Some(tree), Some(pin)) = (
        patched,
        patched.and_then(|t| lock.userspace.iter().find(|p| p.name == t.name)),
    ) {
        if let Some(checkout) = tree_for_scope(
            args.userspace_path.clone(),
            &userspace_series,
            VerifySource {
                source: args
                    .sources
                    .userspace_srcs
                    .iter()
                    .find(|(name, _)| name == &tree.name)
                    .map_or_else(|| tree.git.clone(), |(_, src)| src.clone()),
                reference: pin.reference.clone(),
                commit: pin.commit.clone(),
                what: format!("userspace {}", tree.name),
            },
        ) {
            trees.push(ResolvedTree {
                label: "userspace".into(),
                series: userspace_series,
                checkout,
                target,
            });
        }
    }
    Ok(trees)
}

/// The `uboot` tree, or an empty list when the lock pins no u-boot series.
///
/// Gated and narrowed against the *u-boot* version, not the kernel's: the two axes
/// move independently, and a series' `applies_to_uboot` is a claim about the u-boot
/// tag alone. Release-strict — u-boot's own `-rc` tags are not something a lock pins.
fn uboot_axis(
    build: &ResolvedBuild,
    lock: &boot2deb_core::lock::Lock,
    patches_root: &Path,
    args: &VerifyArgs,
) -> Result<Vec<ResolvedTree>> {
    let Some(pin) = lock.uboot_patches.as_ref() else {
        return Ok(Vec::new());
    };
    // As on the kernel axis, a series implies a tree: the lock pins both or neither.
    let (Some(boot), Some(uboot_pin)) = (build.rkbin_boot(), lock.uboot.as_ref()) else {
        return Err(
            "the lock pins a u-boot patch series but no u-boot to apply it to — \
                    re-run `boot2deb update`"
                .to_string()
                .into(),
        );
    };
    let reference = &uboot_pin.reference;
    let series = SeriesSet::load(patches_root, &pin.series)?;
    let uboot_series = owned(series.compose(Scope::Uboot, reference)?);
    let target = format!("u-boot @ {reference}");
    let checkout = match args.uboot_path.clone() {
        Some(p) => Checkout::Given(p),
        None => Checkout::Pinned(VerifySource {
            source: args
                .sources
                .uboot_src
                .clone()
                .unwrap_or_else(|| boot.uboot_source.clone()),
            reference: reference.clone(),
            commit: uboot_pin.commit.clone(),
            what: "u-boot".into(),
        }),
    };
    Ok(vec![ResolvedTree {
        label: "uboot".into(),
        series: uboot_series,
        checkout,
        target,
    }])
}

/// Each app's two trees, for every app that applies a series: its own tree with the
/// `app` scope, and its packaging tree with the `app_packaging` scope. Gated and
/// narrowed against the app's pinned ref, which is the version `applies_to_app` makes
/// its claim about. A scope the series leaves empty contributes no tree.
fn app_axes(lock: &boot2deb_core::lock::Lock, patches_root: &Path) -> Result<Vec<ResolvedTree>> {
    let mut trees = Vec::new();
    for app in &lock.apps {
        let Some(pin) = &app.patches else {
            continue;
        };
        let series = SeriesSet::load(patches_root, &pin.series)?;
        let app_series = owned(series.compose(Scope::App, &app.reference)?);
        if let Some(checkout) = tree_for_scope(
            None,
            &app_series,
            VerifySource {
                source: app.source.clone(),
                reference: app.reference.clone(),
                commit: app.commit.clone(),
                what: format!("app {}", app.name),
            },
        ) {
            trees.push(ResolvedTree {
                label: format!("app {}", app.name),
                series: app_series,
                checkout,
                target: format!("{} @ {}", app.name, app.reference),
            });
        }
        let packaging_series = owned(series.compose(Scope::AppPackaging, &app.reference)?);
        let Some(dotnet) = &app.dotnet else {
            if packaging_series.is_empty() {
                continue;
            }
            return Err(format!(
                "the lock pins app '{}' patches for a packaging tree it does not pin — \
                 re-run `boot2deb update`",
                app.name
            )
            .into());
        };
        if let Some(checkout) = tree_for_scope(
            None,
            &packaging_series,
            VerifySource {
                source: dotnet.packaging.source.clone(),
                reference: dotnet.packaging.reference.clone(),
                commit: dotnet.packaging.commit.clone(),
                what: format!("app {} packaging", app.name),
            },
        ) {
            trees.push(ResolvedTree {
                label: format!("app {} packaging", app.name),
                series: packaging_series,
                checkout,
                target: format!("{}-packaging @ {}", app.name, dotnet.packaging.reference),
            });
        }
    }
    Ok(trees)
}

/// A composed patch list, detached from the series it was read from.
fn owned(series: Vec<&str>) -> Vec<String> {
    series.into_iter().map(str::to_string).collect()
}

/// Print a warning for every entry a series can never select.
fn report_unreachable(name: &str, series: &PatchSeries) -> Result<()> {
    for (scope, entry) in series.unreachable(name)? {
        warn(format!(
            "{} entry {} is unreachable — its range {} cannot overlap the {} \
             envelope of series '{}', so no version that series admits can select it; \
             retire the entry and its file",
            scope.as_str(),
            entry.path(),
            entry.kernels().unwrap_or("(none)"),
            // Each scope is gated by its own axis's envelope, so the range quoted back
            // must be the one the entry was actually measured against.
            series.envelope(scope).unwrap_or("*"),
            name,
        ));
    }
    Ok(())
}

/// The upstream a verify tree is fetched from: where, at what, and what to call it.
///
/// A struct because all four are strings: a swapped pair would fetch the right repo at
/// the wrong commit, or cache one tree under another's name, and would compile.
#[derive(Debug, PartialEq)]
struct VerifySource {
    /// The configured upstream, or a `--<tree>-src` override the caller applied.
    source: String,
    /// The lock's human-readable ref, for the progress line.
    reference: String,
    /// The exact commit to check out — what the verify actually applies the patches to.
    commit: String,
    /// What this tree is, for the step's log and for an unreachable commit's remedy
    /// ("kernel", "ffmpeg base", "userspace mpp", …).
    what: String,
}

/// Where one optional verify tree is from: an explicit `--<tree>-path` wins; otherwise
/// `source` at its pin, but only when its `series` is non-empty (an empty scope
/// contributes no tree, so `None`).
fn tree_for_scope(
    explicit: Option<PathBuf>,
    series: &[String],
    source: VerifySource,
) -> Option<Checkout> {
    match explicit {
        Some(p) => Some(Checkout::Given(p)),
        None if series.is_empty() => None,
        None => Some(Checkout::Pinned(source)),
    }
}

/// What a kernel falling outside a series' declared `applies_to_kernel` means for
/// this run.
enum Envelope {
    /// Say so and measure it anyway, containing the note to print.
    Measure(String),
    /// Refuse, containing the error.
    Refuse(String),
}

/// Decide how to treat a kernel the series does not claim.
///
/// On the **locked** path this is a real defect: the build would apply a series to a
/// kernel it makes no claim about, so it refuses.
///
/// On the **candidate** path it is the interesting case rather than a refusal.
/// "Would this series survive 7.2?" is asked precisely while the envelope still says
/// `<7.2`, so gating on the envelope would answer the question by assuming it — the
/// only way past would be to widen the claim first, which is the very thing the run
/// exists to test. So the run says the kernel is out of envelope and then measures
/// it, and what `git am` does is the answer. Per-entry ranges still narrow the series
/// ([`series_for`](boot2deb_core::PatchSeries::series_for) does not re-check the
/// envelope), so a patch already marked obsolete at this kernel drops out rather than
/// counting as a failure.
///
/// There is no candidate path on the u-boot axis, so its envelope gate
/// ([`ensure_applies`](boot2deb_core::PatchSeries::ensure_applies))
/// always refuses.
///
/// Pure, so which envelope verdict a given axis gets is unit-testable.
fn outside_envelope(candidate: bool, reference: &str, series: &str, declared: &str) -> Envelope {
    if candidate {
        Envelope::Measure(format!(
            "{reference} is outside series '{series}' (declared {declared}) — measuring \
             it anyway; a clean result is the evidence for widening the envelope, not a claim \
             that it already covers this kernel"
        ))
    } else {
        Envelope::Refuse(format!(
            "kernel {reference} is outside series '{series}' (declared {declared})"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::PatchesSourceArgs;
    use crate::testsupport::repo_root;
    use boot2deb_core::resolve_recipe;

    /// A patches checkout holding one series manifest, for the axis tests. The
    /// `TempDir` is returned so the caller keeps it alive.
    fn patches_with(name: &str, manifest: &str) -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("series")).unwrap();
        std::fs::write(
            tmp.path().join("series").join(format!("{name}.toml")),
            manifest,
        )
        .unwrap();
        tmp
    }

    /// `VerifyArgs` with every tree left to auto-fetch; tests set the fields they
    /// need so no test depends on a default it did not state.
    fn args() -> VerifyArgs {
        VerifyArgs {
            kernel_path: None,
            sources: SourceArgs::default(),
            ffmpeg_path: None,
            uboot_path: None,
            userspace_path: None,
            patches: PatchesSourceArgs::default(),
            kernel: None,
            keep_going: false,
        }
    }

    #[test]
    fn a_uboot_only_recipe_resolves_a_uboot_tree_to_dry_run() {
        // The false green this replaces: `verify-patches rk3576-generic/loader` keyed
        // on `lock.patches`, found none, printed "nothing to verify" and exited 0 —
        // for a recipe whose whole deliverable is a patched u-boot, and which has no
        // other verification path at all.
        let root = repo_root();
        let build = resolve_recipe(&root, "rk3576-generic/loader", &Overrides::default()).unwrap();
        let lock = root
            .lock(&BuildPoint::parse("rk3576-generic/loader").unwrap())
            .unwrap();
        assert!(lock.patches.is_none(), "the fixture recipe has no kernel");
        let patches = patches_with(
            "rk3576-loader",
            "uboot = [\"rk3576/loader/0001-a.patch\", \"rk3576/loader/0002-b.patch\"]\n",
        );
        // An explicit checkout keeps the test off the network; what is under test is
        // that the axis is resolved at all, and at the right version.
        let tree = tempfile::tempdir().unwrap();
        let mut args = args();
        args.uboot_path = Some(tree.path().to_path_buf());
        let trees = uboot_axis(&build, &lock, patches.path(), &args).unwrap();

        assert_eq!(trees.len(), 1);
        assert_eq!(trees[0].label, "uboot");
        assert_eq!(trees[0].checkout, Checkout::Given(tree.path().into()));
        assert_eq!(
            trees[0].series,
            ["rk3576/loader/0001-a.patch", "rk3576/loader/0002-b.patch"]
        );
        // Reported at the u-boot ref the lock pins, not a kernel's.
        assert_eq!(
            trees[0].target,
            format!("u-boot @ {}", lock.uboot.as_ref().unwrap().reference)
        );
    }

    #[test]
    fn the_uboot_axis_refuses_a_series_that_does_not_claim_the_pinned_uboot() {
        // The verify-side half of the envelope gate the build node now runs. A series
        // that claims only 2025 must not report a green against the 2026 u-boot the
        // lock pins — the gate needs a fixture, since every shipped u-boot series
        // deliberately declares no envelope.
        let root = repo_root();
        let build = resolve_recipe(&root, "rk3576-generic/loader", &Overrides::default()).unwrap();
        let lock = root
            .lock(&BuildPoint::parse("rk3576-generic/loader").unwrap())
            .unwrap();
        let patches = patches_with(
            "rk3576-loader",
            "applies_to_uboot = \">=2025.01, <2026.01\"\nuboot = []\n",
        );
        let tree = tempfile::tempdir().unwrap();
        let mut args = args();
        args.uboot_path = Some(tree.path().to_path_buf());
        let err = uboot_axis(&build, &lock, patches.path(), &args)
            .unwrap_err()
            .to_string();
        assert!(err.contains("does not target u-boot"), "{err}");
        assert!(err.contains(">=2025.01, <2026.01"), "{err}");
    }

    #[test]
    fn a_candidate_kernel_is_refused_where_there_is_no_kernel_series_to_measure() {
        // `--kernel` asks "would this series survive X?". On a recipe with no kernel
        // series there is nothing to measure, and silently ignoring the flag would
        // report a green about a different question.
        let root = repo_root();
        let build = resolve_recipe(&root, "rk3576-generic/loader", &Overrides::default()).unwrap();
        let lock = root
            .lock(&BuildPoint::parse("rk3576-generic/loader").unwrap())
            .unwrap();
        let patches = patches_with("rk3576-loader", "uboot = []\n");
        let mut with_candidate = args();
        with_candidate.kernel = Some("v7.2".to_string());
        let err = kernel_axis(&build, &lock, patches.path(), &with_candidate)
            .unwrap_err()
            .to_string();
        assert!(err.contains("nothing to measure"), "{err}");
        // Without the flag the axis simply contributes no trees.
        assert!(kernel_axis(&build, &lock, patches.path(), &args())
            .unwrap()
            .is_empty());
    }

    #[test]
    fn a_candidate_outside_the_envelope_is_measured_not_refused() {
        // The regression this guards: refusing here made `--kernel` unable to answer
        // the only question it exists for, since a series is asked about 7.2 exactly
        // while its envelope still excludes 7.2.
        let Envelope::Measure(note) =
            outside_envelope(true, "v7.2-rc5", "rk3588-accel", ">=7.0, <7.2")
        else {
            panic!("a candidate outside the envelope must be measured, not refused");
        };
        assert!(note.contains("v7.2-rc5"), "{note}");
        assert!(note.contains("rk3588-accel"), "{note}");
        assert!(note.contains(">=7.0, <7.2"), "{note}");
    }

    #[test]
    fn the_locked_kernel_outside_the_envelope_still_refuses() {
        // The build path keeps its gate: applying a series to a kernel it makes no
        // claim about is a defect, not a question.
        let Envelope::Refuse(err) = outside_envelope(false, "v7.2", "rk3588-accel", ">=7.0, <7.2")
        else {
            panic!("the locked path must refuse a kernel outside the envelope");
        };
        assert!(err.contains("v7.2"), "{err}");
        assert!(err.contains("rk3588-accel"), "{err}");
    }
}
