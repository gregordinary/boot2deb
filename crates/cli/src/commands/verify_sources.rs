//! `verify-sources`: the source-pin durability survey.
//!
//! Probes each locked pin against the repository it was taken from. It reports whether
//! the pin is a durable tag, an ephemeral branch tip, or ORPHANED (on no branch or tag, so a
//! later fetch can fail). Read-only — `git ls-remote` plus a timeout-bounded ancestry check, no build, no
//! checkout, no hardware. An orphaned pin exits non-zero so CI can gate on it.

use crate::config::git_pins;
use boot2deb_core::hex::short;
use boot2deb_core::lock::Lock;
use boot2deb_core::{BuildPoint, ConfigRoot};
use boot2deb_engine::sources::{Durability, RemoteRefs};
use serde_json::json;

/// One pin to probe, as its row in the lock states it.
struct Probe {
    /// The axis every command prints the pin under.
    axis: String,
    /// The repository the pin was taken from.
    url: String,
    /// What the pin is called upstream.
    reference: String,
    /// The exact commit.
    commit: String,
}

/// The pins of `lock` to probe, in the lock's order.
fn probes(lock: &Lock) -> Vec<Probe> {
    git_pins(lock)
        .into_iter()
        .filter_map(|pin| {
            Some(Probe {
                axis: pin.kind.label(),
                url: pin.source?,
                reference: pin.reference,
                commit: pin.commit?,
            })
        })
        .collect()
}

/// Run `verify-sources <recipe>...`.
///
/// Every lock is read before the first probe, so one that cannot be read ends the run
/// at once. The pins of all of them are then probed together.
pub(crate) fn run(
    root: &ConfigRoot,
    recipes: &[String],
    json_out: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut surveys = Vec::with_capacity(recipes.len());
    for recipe in recipes {
        let lock = root.lock(&BuildPoint::parse(recipe)?)?;
        let probes = probes(&lock);
        surveys.push((recipe, lock, probes));
    }
    let pins: Vec<_> = surveys
        .iter()
        .flat_map(|(_, _, probes)| probes)
        .map(|p| (p.url.as_str(), p.reference.as_str(), p.commit.as_str()))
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
    for (recipe, lock, probes) in &surveys {
        let verdicts: Vec<Durability> = verdicts.by_ref().take(probes.len()).collect();
        let count = |f: fn(&Durability) -> bool| verdicts.iter().filter(|d| f(d)).count();
        let lost = count(|d| matches!(d, Durability::Orphaned(_)));
        let weak = count(|d| !d.is_durable()) - lost;
        orphaned += lost;
        undurable += weak;
        if json_out {
            documents.push(json!({
                "recipe": recipe,
                "pins": probes.iter().zip(&verdicts).map(|(p, d)| json!({
                    "axis": p.axis,
                    "url": p.url,
                    // Full commit, not the display abbreviation: a consumer comparing pins
                    // needs the value, and a human reading a document can still skim it.
                    "reference": p.reference,
                    "commit": p.commit,
                    "durability": d.label(),
                    "detail": d.detail(),
                })).collect::<Vec<_>>(),
                "orphaned": lost,
                "undurable": weak,
                "result": if lost > 0 { "fail" } else { "pass" },
            }));
        } else {
            print_survey(recipe, lock, probes, &verdicts);
        }
    }
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "recipes": documents,
                "orphaned": orphaned,
                "undurable": undurable,
                "result": if orphaned > 0 { "fail" } else { "pass" },
            }))?
        );
    }
    if orphaned > 0 {
        return Err(format!(
            "{orphaned} source pin(s) are ORPHANED — no branch or tag of their repository has \
             the commit. Re-pin via `boot2deb update` to a durable tag, or point the source at a mirror that \
             holds the commit (the config `git` field / a `--<pkg>-src` build override). A build \
             from these pins needs a local checkout of the source."
        )
        .into());
    }
    if json_out || pins.is_empty() {
        // The counts are already in the document; a trailing prose line would put
        // plain text on the stream a caller is parsing.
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

/// Print one recipe's pins and what was found out about each.
fn print_survey(recipe: &str, lock: &Lock, probes: &[Probe], verdicts: &[Durability]) {
    // A recipe can pin nothing from git: a distro kernel comes from the mirror and a
    // board whose firmware is its own builds no bootloader. There is then no upstream
    // to rot, which is a stronger guarantee than "all pins are durable" — so say so
    // rather than reporting on an empty set.
    if probes.is_empty() {
        match &lock.rootfs {
            Some(r) => println!(
                "{recipe} fetches nothing from git (its kernel is a distro package and its boot \
                 method builds no bootloader), so no source pin can rot upstream. Its package \
                 versions are pinned by sha256 in {}.",
                r.manifest
            ),
            None => println!(
                "{recipe} builds only a bootloader and fetches nothing from git, so it has no \
                 source pins that can rot upstream."
            ),
        }
        return;
    }
    println!("\n{recipe}");
    for (p, d) in probes.iter().zip(verdicts) {
        // Show the ref only when it is a name; a bare-commit pin's ref is the commit.
        let reference = if p.reference == p.commit {
            "(bare commit)"
        } else {
            &p.reference
        };
        println!(
            "  {:<12} {:<9} {reference} @ {}",
            p.axis,
            d.label(),
            short(&p.commit)
        );
        println!("               {}", d.detail());
    }
}
