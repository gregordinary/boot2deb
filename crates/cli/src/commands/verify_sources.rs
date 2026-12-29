//! `verify-sources`: the source-pin durability survey.
//!
//! Probes each locked pin against the upstream its lock records and reports whether it is
//! a durable tag, an ephemeral branch tip, or ORPHANED (on no branch or tag, so a later
//! fetch can fail). Read-only: `git ls-remote` plus a timeout-bounded ancestry check, no
//! build, no checkout, no hardware. An orphaned pin exits non-zero so CI can gate on it.

use crate::config::{git_pins, PinnedBuild, Staleness};
use crate::render::{print_json, verdict};
use boot2deb_core::hex::short;
use boot2deb_core::model::Overrides;
use boot2deb_core::pins::SourcePin;
use boot2deb_core::{BuildPoint, ConfigRoot};
use boot2deb_engine::sources::{Durability, RemoteRefs};
use serde_json::json;
use std::path::PathBuf;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// One recipe's pins, before they are probed.
struct Survey<'a> {
    recipe: &'a str,
    pins: Vec<SourcePin>,
    /// The list that the packages are pinned in, for a build that makes an image.
    manifest: Option<PathBuf>,
}

/// Run `verify-sources <recipe>...`.
///
/// Every recipe is read before the first probe, so one that cannot be read ends the run
/// at once. The pins of all of them are then probed together, one probe for a pin that
/// several of them share.
pub(crate) fn run(root: &ConfigRoot, recipes: &[String], json_out: bool) -> Result<()> {
    let mut surveys = Vec::with_capacity(recipes.len());
    for recipe in recipes {
        let PinnedBuild { point, lock, .. } = PinnedBuild::load(
            root,
            BuildPoint::parse(recipe)?,
            &Overrides::default(),
            Staleness::Enforce,
        )?;
        surveys.push(Survey {
            recipe,
            pins: git_pins(&lock),
            manifest: lock
                .rootfs
                .is_some()
                .then(|| root.manifest_path(&point))
                .transpose()?,
        });
    }
    let pins: Vec<(&str, &str, &str)> = surveys
        .iter()
        .flat_map(|survey| &survey.pins)
        .filter_map(|pin| {
            let (url, commit) = pin.git()?;
            Some((url, pin.reference.as_str(), commit))
        })
        .collect();
    if !json_out && !pins.is_empty() {
        println!(
            "probing {} source pin(s) of {} recipe(s) against their upstreams (read-only)",
            pins.len(),
            recipes.len()
        );
    }
    let remotes = RemoteRefs::expecting(pins.iter().map(|(url, ..)| url.to_string()));
    let mut verdicts = remotes.probe_all(&pins).into_iter();

    let mut documents = Vec::with_capacity(surveys.len());
    let (mut orphaned, mut undurable) = (0, 0);
    for survey in &surveys {
        let verdicts: Vec<Durability> = verdicts.by_ref().take(survey.pins.len()).collect();
        let lost = verdicts
            .iter()
            .filter(|d| matches!(d, Durability::Orphaned(_)))
            .count();
        let weak = verdicts.iter().filter(|d| !d.is_durable()).count() - lost;
        orphaned += lost;
        undurable += weak;
        if json_out {
            documents.push(json!({
                "recipe": survey.recipe,
                "pins": survey.pins.iter().zip(&verdicts).map(pin_json).collect::<Vec<_>>(),
                "orphaned": lost,
                "undurable": weak,
                "result": verdict(lost == 0),
            }));
        } else {
            print_survey(survey, &verdicts);
        }
    }
    if json_out {
        print_json(&json!({
            "recipes": documents,
            "orphaned": orphaned,
            "undurable": undurable,
            "result": verdict(orphaned == 0),
        }))?;
    }
    if orphaned > 0 {
        return Err(format!(
            "{orphaned} source pin(s) are ORPHANED — no branch or tag of their repository has \
             the commit. Re-pin via `boot2deb update` to a durable tag, or point the source at \
             a mirror that has the commit (the config `git` field / a `--<pkg>-src` build \
             override). A build from these pins needs a local checkout of the source."
        )
        .into());
    }
    // Under `--json` the counts are in the document.
    if json_out || pins.is_empty() {
        return Ok(());
    }
    println!();
    if undurable > 0 {
        println!(
            "{undurable} pin(s) are not durable tags (ephemeral or unconfirmed). They build today \
             but may rot upstream; pin release tags for long-term reproducibility."
        );
    } else {
        println!("all source pins are durable tags.");
    }
    Ok(())
}

/// One pin of the JSON document. `commit` is the whole one, for a caller that compares pins.
fn pin_json((pin, durability): (&SourcePin, &Durability)) -> serde_json::Value {
    let (url, commit) = pin.git().unzip();
    json!({
        "axis": pin.kind.label(),
        "url": url,
        "reference": pin.reference,
        "commit": commit,
        "durability": durability.label(),
        "detail": durability.detail(),
    })
}

/// Print one recipe's pins and what was found out about each.
fn print_survey(survey: &Survey, verdicts: &[Durability]) {
    let recipe = survey.recipe;
    // A recipe can pin nothing from git: a distro kernel comes from the mirror, and a board
    // with its own firmware builds no bootloader. That is a stronger guarantee than "all
    // pins are durable", so it is said and not reported as an empty set.
    if survey.pins.is_empty() {
        match &survey.manifest {
            Some(manifest) => println!(
                "{recipe} fetches nothing from git (its kernel is a distro package and its boot \
                 method builds no bootloader), so no source pin can rot upstream. Its package \
                 versions are pinned by sha256 in {}.",
                manifest.display()
            ),
            None => println!(
                "{recipe} builds only a bootloader and fetches nothing from git, so it has no \
                 source pins that can rot upstream."
            ),
        }
        return;
    }
    println!("\n{recipe}");
    let labels: Vec<String> = survey.pins.iter().map(|pin| pin.kind.label()).collect();
    let width = labels.iter().map(String::len).max().unwrap_or(0);
    for ((pin, label), durability) in survey.pins.iter().zip(&labels).zip(verdicts) {
        let commit = pin.git().map_or("", |(_, commit)| commit);
        // The ref is shown only when it is a name. A bare-commit pin's ref is the commit.
        let reference = if pin.reference == commit {
            "(bare commit)"
        } else {
            &pin.reference
        };
        println!(
            "  {label:<width$}  {:<9}  {reference} @ {}",
            durability.label(),
            short(commit)
        );
        println!("  {:<width$}  {}", "", durability.detail());
    }
}
