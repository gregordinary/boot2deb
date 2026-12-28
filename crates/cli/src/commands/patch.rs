//! `patch import`: fetch a patch, normalize it, and slot it into a series.
//!
//! Fetches from a URL, a file, or stdin, then:
//!
//! - Normalizes to canonical `git am`-ready mbox.
//! - Dry-run `git am`-verifies the resulting series, under `--verify-tree`.
//! - Writes it into the patches repo.
//! - Inserts its label into the series' scope at the requested position. A label the
//!   series already lists keeps its place, and only the patch file is replaced.
//!
//! The verify works on a copy of the series, and the repo is written only after it. A
//! rejected patch therefore leaves the repo untouched, `--force` included.
//!
//! A successful import is deliberately inert. Builds read the series at the lock's
//! pinned commit. The patch therefore gets into a build only after a commit in the
//! patches repo and a `boot2deb update` re-pin. The success output prints that exact loop
//! (naming the recipes whose locks the import invalidates) rather than leaving it to
//! surface as a build-time pin mismatch.

use crate::args::PatchImportArgs;
use crate::config::default_patches_checkout;
use boot2deb_core::mbox::{self, ImportMeta};
use boot2deb_core::model::Overrides;
use boot2deb_core::series::derive_prefix;
use boot2deb_core::{load_series, resolve_recipe, ConfigRoot};
use boot2deb_engine::{patchimport, EngineError};

/// Run `patch import <source>`.
pub(crate) fn import(
    root: &ConfigRoot,
    source: &str,
    args: PatchImportArgs,
) -> Result<(), Box<dyn std::error::Error>> {
    let patches_path = args
        .patches_path
        .clone()
        .unwrap_or_else(|| default_patches_checkout(root));
    // `patch import` writes into a local clone (the patch file + the series
    // edit), so a missing checkout is a setup error with a remedy — unlike
    // `build`, which auto-fetches pinned commits and needs no checkout.
    if !patches_path.join(".git").exists() {
        return Err(format!(
            "no patches checkout at {}: `patch import` writes into a local clone of \
             the patches repo; clone it there or point --patches-path at one",
            patches_path.display()
        )
        .into());
    }
    // Fetch: `-` reads stdin; otherwise a URL is fetched or a file is read.
    let bytes = if source == "-" {
        let mut buf = Vec::new();
        std::io::Read::read_to_end(&mut std::io::stdin(), &mut buf)?;
        buf
    } else {
        patchimport::fetch(source)?
    };
    let text = String::from_utf8_lossy(&bytes);

    // Normalize (pure): classify the shape and produce canonical mbox + subject.
    let meta = ImportMeta {
        author: Some(args.author.clone()),
        subject: args.subject.clone(),
        origin: args.origin.clone(),
    };
    let normalized = mbox::normalize(&text, &meta)?;

    // The current scope list fixes the insertion index and the derived prefix.
    let series = load_series(&patches_path, &args.series)?;
    // `patch import` reasons about the list as paths: it derives a filename prefix
    // that reads near its neighbours, and verifies the spliced series. A range on a
    // neighbour changes neither, and the imported entry is written bare (= always).
    let scope_list: Vec<&str> = series.scope(args.scope).iter().map(|e| e.path()).collect();
    let position_error = |e| format!("--position {e} (the {} scope)", args.scope.as_str());
    let index = insert_index(args.position, scope_list.len()).map_err(position_error)?;

    // The destination label: `--as` verbatim, else <dest-dir>/<prefix>-<slug>.patch.
    let label = match &args.label {
        Some(explicit) => explicit.clone(),
        None => {
            let dest_dir = args
                .dest_dir
                .clone()
                .unwrap_or_else(|| format!("media-accel/{}", args.scope.as_str()));
            let slug = args
                .name
                .clone()
                .unwrap_or_else(|| mbox::slugify(&normalized.subject));
            let prefix = derive_prefix(&scope_list, index)?;
            format!("{dest_dir}/{prefix}-{slug}.patch")
        }
    };
    patchimport::safe_label(&label)?;

    let dest_path = patches_path.join(&label);
    if dest_path.exists() && !args.force {
        return Err(EngineError::PatchImportExists {
            path: dest_path.display().to_string(),
        }
        .into());
    }

    println!(
        "patch import: detected {}, subject \"{}\"",
        normalized.kind.label(),
        normalized.subject
    );

    // The series as it will read, and where in it the patch is.
    let listed = scope_list.iter().position(|l| *l == label);
    let index = match listed {
        Some(at) => listed_index(at, args.position).map_err(position_error)?,
        None => index,
    };
    let mut resulting = scope_list.clone();
    if listed.is_none() {
        resulting.insert(index, label.as_str());
    }

    // Recipes whose kernel uses this series — named in both the "verify it now" hint
    // (when the import is unverified) and the re-pin follow-up. Computed once.
    let recipes = recipes_using_series(root, &args.series);

    // Verify the resulting series against a source checkout, if one was supplied. The
    // patches repo is not written until it passes.
    if let Some(tree) = &args.verify_tree {
        let target = format!("{} ({})", args.series, tree.display());
        let applied = patchimport::verify_candidate(
            &patches_path,
            &resulting,
            &label,
            &normalized.mbox,
            tree,
            args.scope,
            &target,
        )?;
        println!(
            "patch import: git am-verified the {} series ({applied} patches) against {}",
            args.scope.as_str(),
            tree.display()
        );
    }

    // The patch file and its place in the series manifest, as one change.
    let series_path = patches_path
        .join("series")
        .join(format!("{}.toml", args.series));
    let insert = listed
        .is_none()
        .then_some((series_path.as_path(), args.scope, index));
    patchimport::publish_patch(&patches_path, &label, &normalized.mbox, insert)?;
    println!(
        "patch import: wrote {} ({} bytes)",
        label,
        normalized.mbox.len()
    );
    println!(
        "patch import: {}/{} {} the patch at position {} of {}",
        args.series,
        args.scope.as_str(),
        if listed.is_some() {
            "already listed"
        } else {
            "now lists"
        },
        index + 1,
        resulting.len()
    );
    if args.verify_tree.is_none() {
        // Unverified: the patch is on disk but has not been dry-run against a
        // kernel tree, so a non-applying patch would surface only at build time.
        // Name the exact command that verifies it now — `verify-patches`
        // auto-fetches the locked kernel, so no hand-cloned checkout is needed —
        // and point at `--verify-tree` for verifying during import next time.
        let verify_cmd = match recipes.first() {
            Some(r) => format!("boot2deb verify-patches {r}"),
            None => "boot2deb verify-patches <recipe>".to_string(),
        };
        eprintln!(
            "\n!! patch written but NOT verified — it has not been dry-run against a kernel tree."
        );
        eprintln!("   verify it now:   {verify_cmd}");
        eprintln!(
            "                    (auto-fetches the locked kernel at its pin — no checkout needed)"
        );
        eprintln!(
            "   next time:        add --verify-tree <kernel-checkout> to verify during import."
        );
    }

    // The two follow-ups without which the import never gets into a build: the
    // series is read at the lock's pinned patches commit, so an uncommitted or
    // unpinned import surfaces later as a build-time pin mismatch.
    let patches = patches_path.display();
    println!(
        "\nnext steps — no build reads the patch until the series is committed and re-pinned:"
    );
    println!("  1. commit it:      git -C {patches} add -A && git -C {patches} commit");
    if recipes.is_empty() {
        println!(
            "  2. re-pin locks:   boot2deb update <recipe>   (each recipe that applies series '{}')",
            args.series
        );
    } else {
        for (i, recipe) in recipes.iter().enumerate() {
            let head = if i == 0 {
                "2. re-pin locks:  "
            } else {
                "                  "
            };
            println!("  {head} boot2deb update {recipe}");
        }
    }
    Ok(())
}

/// Map a 1-based `--position` onto an insertion index for a list of `len`
/// entries; `None` appends. 0 and anything past one-beyond-the-end are errors
/// naming the valid range — a silent clamp would put the patch somewhere other
/// than where the caller asked.
fn insert_index(position: Option<usize>, len: usize) -> Result<usize, String> {
    match position {
        None => Ok(len),
        Some(0) => Err(format!(
            "is 1-based; use 1..={}, or omit it to append",
            len + 1
        )),
        Some(p) if p > len + 1 => Err(format!(
            "{p} is past the end of the {len}-entry list; use 1..={}",
            len + 1
        )),
        Some(p) => Ok(p - 1),
    }
}

/// The index of a patch the scope already lists at index `at`. A `--position` that asks
/// for another place is an error: replacing a patch does not reorder its series.
fn listed_index(at: usize, position: Option<usize>) -> Result<usize, String> {
    match position {
        Some(p) if p != at + 1 => Err(format!(
            "{p} would move a patch the series already lists at {}; edit the series to \
             reorder it",
            at + 1
        )),
        _ => Ok(at),
    }
}

/// Recipes that apply patch series `series` on **either** axis — the locks a
/// `patch import` invalidates, named in its follow-up hint.
///
/// Both axes are scanned because a series name identifies one manifest, not one
/// axis: `rk3576-loader` and `h96-max-m9-util` are named only by a device's
/// `default_uboot_series`, so a kernel-only scan would leave an import into them
/// naming no recipe at all — exactly the recipes whose operator is least likely to
/// know which locks to re-pin.
///
/// Best-effort: a recipe that fails to resolve, or a cwd outside any config root,
/// contributes nothing rather than failing the import (which itself needs only the
/// patches repo).
fn recipes_using_series(root: &ConfigRoot, series: &str) -> Vec<String> {
    let Ok(names) = root.list_recipes() else {
        return Vec::new();
    };
    names
        .into_iter()
        .filter(|name| {
            resolve_recipe(root, name, &Overrides::default()).is_ok_and(|build| {
                let kernel = build
                    .image
                    .as_ref()
                    .is_some_and(|i| i.kernel.patch_series().iter().any(|p| p == series));
                let uboot = build
                    .rkbin_boot()
                    .and_then(|b| b.uboot_series.as_deref())
                    .is_some_and(|s| s == series);
                kernel || uboot
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testsupport::repo_root;

    #[test]
    fn insert_index_validates_the_one_based_position() {
        // None appends.
        assert_eq!(insert_index(None, 3), Ok(3));
        // In-range 1-based values map to 0-based indices, up to one past the end.
        assert_eq!(insert_index(Some(1), 3), Ok(0));
        assert_eq!(insert_index(Some(4), 3), Ok(3));
        // 0 is not a position (the flag is 1-based)...
        assert!(insert_index(Some(0), 3).unwrap_err().contains("1-based"));
        // ...and past-the-end values are errors, not a silent clamp-to-append.
        assert!(insert_index(Some(5), 3)
            .unwrap_err()
            .contains("past the end"));
    }

    #[test]
    fn a_listed_patch_keeps_its_place() {
        assert_eq!(listed_index(2, None), Ok(2));
        assert_eq!(listed_index(2, Some(3)), Ok(2));
        assert!(listed_index(2, Some(1))
            .unwrap_err()
            .contains("already lists at 3"));
    }

    #[test]
    fn recipes_using_series_finds_the_locks_an_import_invalidates() {
        // Every shipped RK1 recipe — base, media-accel, and jellyfin — resolves to the
        // rk3588-accel series, because the patch series lives on the shared kernel
        // axis. A `patch import` into it lists each recipe's update command; an unknown
        // series (or an unusable root) degrades to the generic hint.
        let root = repo_root();
        let recipes = recipes_using_series(&root, "rk3588-accel");
        assert!(
            recipes.contains(&"turing-rk1/forky".to_string()),
            "{recipes:?}"
        );
        assert!(
            recipes.contains(&"turing-rk1/media-accel-forky".to_string()),
            "{recipes:?}"
        );
        assert!(
            recipes.contains(&"turing-rk1/jellyfin-forky".to_string()),
            "{recipes:?}"
        );
        assert!(recipes_using_series(&root, "no-such-series").is_empty());
        let empty = tempfile::tempdir().unwrap();
        assert!(recipes_using_series(&ConfigRoot::new(empty.path()), "rk3588-accel").is_empty());
    }

    #[test]
    fn recipes_using_series_also_scans_the_uboot_axis() {
        // A u-boot series is set by a device's `default_uboot_series`, never by a
        // kernel — and `rk3576-generic/loader` has no kernel at all. Scanning only the
        // kernel axis left `patch import --scope uboot` naming no recipe, so the one
        // operator who most needs the `boot2deb update` lines got the generic hint.
        let root = repo_root();
        let loader = recipes_using_series(&root, "rk3576-loader");
        assert!(
            loader.contains(&"rk3576-generic/loader".to_string()),
            "{loader:?}"
        );
        // A board-specific u-boot series is found on the recipe that selects it, and
        // not on its siblings.
        let util = recipes_using_series(&root, "h96-max-m9-util");
        assert!(util.contains(&"h96-max-m9/util".to_string()), "{util:?}");
        assert!(!util.contains(&"h96-max-m9/forky".to_string()), "{util:?}");
        // A mixed recipe is matched by its u-boot series as well as its kernel ones.
        let display = recipes_using_series(&root, "rk3576-display");
        assert!(
            display.contains(&"h96-max-m9/forky".to_string()),
            "{display:?}"
        );
    }
}
