//! `verify-sources`: the source-pin durability survey.
//!
//! Probes each locked pin against its *configured* upstream URL and reports whether
//! it is a durable tag, an ephemeral branch tip, or ORPHANED (on no branch or tag, so a
//! later fetch can fail). Read-only — `git ls-remote` plus a timeout-bounded ancestry check, no build, no
//! checkout, no hardware. An orphaned pin exits non-zero so CI can gate on it.

use crate::config::{source_axes, SourceAxis};
use boot2deb_core::hex::short;
use boot2deb_core::lock::Lock;
use boot2deb_core::model::{Overrides, ResolvedBuild};
use boot2deb_core::{resolve_recipe, BuildPoint, ConfigRoot};
use boot2deb_engine::sources;
use serde_json::json;

/// The rkbin commit a Rockchip bootloader's blobs are fetched at, as an axis to probe
/// against the upstream its SoC layer sets. Present only where the boot method
/// consumes rkbin.
///
/// It is probed here and nowhere else, which is why it is not one of the
/// [`source_axes`]. rkbin publishes no tags, so the pin is always a commit on a branch.
/// The durability warning `update` prints and the ref comparison `outdated` makes would
/// only ever report that. Whether the commit is still reachable at all is what this
/// survey can say about it.
fn rkbin_axis<'a>(build: &ResolvedBuild, lock: &'a Lock) -> Option<SourceAxis<'a>> {
    let (boot, pin) = (build.rkbin_boot()?, lock.blobs.as_ref()?);
    Some(SourceAxis {
        name: "rkbin".into(),
        url: boot.rkbin.upstream.git.clone(),
        reference: &pin.reference,
        commit: &pin.commit,
    })
}

/// Run `verify-sources <recipe>`.
pub(crate) fn run(
    root: &ConfigRoot,
    recipe: &str,
    json_out: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let build = resolve_recipe(root, recipe, &Overrides::default())?;
    let lock = root.lock(&BuildPoint::parse(recipe)?)?;
    let mut axes = source_axes(&build, &lock)?;
    axes.extend(rkbin_axis(&build, &lock));
    // A recipe can pin nothing from git: a distro kernel comes from the mirror and a
    // board whose firmware is its own builds no bootloader. There is then no upstream
    // to rot, which is a stronger guarantee than "all pins are durable" — so say so
    // rather than reporting on an empty set.
    if axes.is_empty() {
        if json_out {
            // The empty-set case is still a pass with zero pins, not a special
            // document: a consumer counting orphans reads the same shape either way.
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "recipe": recipe, "pins": [], "orphaned": 0, "undurable": 0,
                    "result": "pass",
                }))?
            );
            return Ok(());
        }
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
        return Ok(());
    }
    if !json_out {
        println!(
            "probing {} source pins for {recipe} against their configured upstreams (read-only)\n",
            axes.len()
        );
    }
    let mut orphaned = 0usize;
    let mut undurable = 0usize;
    let mut rows = Vec::with_capacity(axes.len());
    for axis in &axes {
        let d = sources::probe(&axis.url, axis.reference, axis.commit);
        // Show the ref only when it is a name; a bare-commit pin's ref is the commit.
        let ref_display = if axis.reference == axis.commit {
            "(bare commit)".to_string()
        } else {
            axis.reference.to_string()
        };
        if json_out {
            rows.push(json!({
                "axis": axis.name,
                "url": axis.url,
                // Full commit, not the display abbreviation: a consumer comparing pins
                // needs the value, and a human reading a document can still skim it.
                "reference": axis.reference,
                "commit": axis.commit,
                "durability": d.label(),
                "detail": d.detail(),
            }));
        } else {
            println!(
                "  {:<12} {:<9} {} @ {}",
                axis.name,
                d.label(),
                ref_display,
                short(axis.commit)
            );
            println!("               {}", d.detail());
        }
        match d {
            sources::Durability::Orphaned(_) => orphaned += 1,
            sources::Durability::Durable(_) => {}
            _ => undurable += 1,
        }
    }
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "recipe": recipe,
                "pins": rows,
                "orphaned": orphaned,
                "undurable": undurable,
                "result": if orphaned > 0 { "fail" } else { "pass" },
            }))?
        );
    } else {
        println!();
    }
    if orphaned > 0 {
        return Err(format!(
            "{orphaned} source pin(s) are ORPHANED — no branch or tag of their configured URL has \
             the commit. Re-pin via `boot2deb update` to a durable tag, or point the source at a mirror that \
             holds the commit (the config `git` field / a `--<pkg>-src` build override). A build \
             from these pins needs a local checkout of the source."
        )
        .into());
    }
    if json_out {
        // The counts are already in the document; a trailing prose line would put
        // plain text on the stream a caller is parsing.
        return Ok(());
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testsupport::repo_root;

    /// The rkbin axis of one shipped recipe: its name, URL, ref and commit.
    fn rkbin_of(recipe: &str) -> Option<(String, String, String, String)> {
        let root = repo_root();
        let build = resolve_recipe(&root, recipe, &Overrides::default()).unwrap();
        let lock = root.lock(&BuildPoint::parse(recipe).unwrap()).unwrap();
        rkbin_axis(&build, &lock).map(|a| {
            (
                a.name.into_owned(),
                a.url,
                a.reference.to_string(),
                a.commit.to_string(),
            )
        })
    }

    /// A Rockchip board's rkbin commit is probed at the ref and commit its lock pins,
    /// and a board whose boot method fetches no rkbin contributes no rkbin axis.
    #[test]
    fn the_rkbin_axis_is_probed_where_the_boot_method_fetches_it() {
        let lock = repo_root()
            .lock(&BuildPoint::parse("turing-rk1/forky").unwrap())
            .unwrap();
        let blobs = lock.blobs.as_ref().unwrap();
        let (name, url, reference, commit) = rkbin_of("turing-rk1/forky").unwrap();
        assert_eq!(name, "rkbin");
        assert!(url.contains("rkbin"), "{url}");
        assert_eq!(reference, blobs.reference);
        assert_eq!(commit, blobs.commit);
        assert!(rkbin_of("raspberrypi-zero-w/forky").is_none());
        assert!(rkbin_of("asus-c201/forky").is_none());
    }
}
