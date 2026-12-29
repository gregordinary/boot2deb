//! `clean`: remove a recipe's build scratch (or a selected subtree), and sweep the
//! durable caches every recipe shares, to reclaim disk or force a clean rebuild.
//! `--dry-run` previews with sizes and removes nothing.
//!
//! Two scopes of selector, distinguished by what they can address.
//!
//! The **work-dir** selectors name a subtree of one recipe's scratch:
//!
//! - `--cache`, the rootfs early-cutoff cache.
//! - `--sandbox`, the provisioned roots.
//! - `--build-roots`, the build roots and the layers staged over them.
//! - No selector at all, which takes the whole tree.
//!
//! They need a recipe and they need the ownership stamp. Without that guard a mistyped
//! `--work-dir` would be a recursive delete of an arbitrary tree (see
//! [`check_work_dir_removable`], which `--force` overrides).
//!
//! The **root-scoped** selectors name stores under the config root that every recipe
//! shares:
//!
//! - `--artifacts`, the Tier-2 artifact store, pruned to what some lock uses.
//! - `--verify-trees`, the auto-fetched source checkouts and firmware blobs, pruned to
//!   what some lock pins.
//! - `--kconfig`, `verify-config`'s scratch tree.
//! - `--all-caches`, the whole durable cache tree.
//!
//! Their paths are derived from `--root` rather than chosen by the caller, so they
//! sweep without a recipe and without the stamp. That is what makes a routine disk
//! sweep one command instead of one per slug.
//!
//! `--build-roots` is the narrow work-dir selector, and the only one whose targets are
//! not a fixed path. It sweeps the build roots and their overlay layers while sparing
//! the packaging root, which is what a build root aged past the archive needs.
//!
//! Every removal goes through [`boot2deb_engine::sandbox::reclaim_tree`], which is the
//! only route that gets past the mode-`0` work area an overlay leaves and past a
//! subuid-owned tree.
//!
//! Nothing is removed from under a command that is using it. `clean` takes the locks of
//! every work dir it removes from ([`lock_for_removal`]), and waits for the builds,
//! readers and `shell` sessions that have them. `--dry-run` takes none.
//!
//! Each target has its own [`PublicationLock`]. The removal can take the
//! `<target>.lock` a published rootfs has beside it, and only this module knows
//! which targets are such trees. `--build-roots` selects base trees, so its targets are
//! [`PublicationLock::Take`], and it makes each lock a target in its own right
//! besides.
//!
//! Every other selector is for a directory that merely *contains* published trees: a
//! work dir, one of its subtrees (`cache/`, `sandbox/`), or a shared store. There the
//! `.lock` sibling is an unrelated path the caller never asked about. For the
//! whole-tree default it sits outside the stamped directory the ownership guard
//! checks.
//!
//! `--verify-trees` and `--artifacts` prune *within* a store rather than removing it,
//! because both stores are addressed by something a lock decides:
//!
//! - The three fetch caches (verify trees, `patches` checkouts, firmware blobs) are
//!   commit-addressed. An entry whose commit no lock in the config tree pins can only
//!   be re-fetched, never read back from, and is dead.
//! - The artifact store is addressed by each node's output signature. An entry whose
//!   key no lock's build predicts ([`live_artifacts`]) is never restored, and is dead.
//!
//! A checkout another run has locked is in use, and stays whatever the locks pin.
//!
//! Either decision is only sound if the live set is complete. A lock that cannot be
//! read, parsed or (for the artifact keys) resolved therefore aborts the sweep rather
//! than narrowing it. The one narrowing this cannot detect is a missing `--overlay`. The
//! locks are read from the search paths, so a sweep invoked without the overlays a
//! build uses never sees them. The run reports how many locks it read for that reason,
//! and a count short of the tree the operator knows is the signal.

use super::why_rebuild::{predict, PredictOptions};
use crate::args::CleanArgs;
use crate::config::{
    artifact_cache, blob_cache, cache_dir, kconfig_cache, lock_files, patches_cache,
    verify_trees_cache,
};
use crate::fsutil::dir_size;
use crate::render::human_size;
use crate::workdir::{check_work_dir_removable, lock_for_removal, work_dir_for, Removal};
use boot2deb_core::lock::Lock;
use boot2deb_core::model::Overrides;
use boot2deb_core::{resolve_recipe, BuildPoint, ConfigRoot};
use boot2deb_engine::artstore::{self, StoreEntry, StoreKey};
use boot2deb_engine::lockfile::LockFile;
use boot2deb_engine::sandbox::PublicationLock;
use boot2deb_engine::srcfetch::tree_lock_path;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Read and parse one lock file by path.
fn read_lock(path: &Path) -> Result<Lock, Box<dyn std::error::Error>> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    Ok(Lock::from_toml_str(&text, &path.display().to_string())?)
}

/// Every commit any lock in the config tree pins — the liveness set
/// [`unpinned_checkouts`] sweeps a commit-addressed cache against.
///
/// Returns the commits and how many locks were read for them. The count is reported to
/// the operator because the one way this set can be silently narrow is outside the
/// command's reach. The search paths come from `--overlay`, so a sweep invoked without
/// the overlays a build uses reads fewer locks and calls their checkouts dead. A count
/// that does not match the tree the operator knows is the signal for that.
///
/// # Errors
///
/// Any unreadable directory or unparseable lock. The sweep must not proceed on a
/// partial answer, because a commit missing from this set is a live checkout deleted.
fn pinned_commits(
    root: &ConfigRoot,
) -> Result<(BTreeSet<String>, usize), Box<dyn std::error::Error>> {
    let locks = lock_files(root)?;
    let mut pinned = BTreeSet::new();
    for (_, path) in &locks {
        let lock = read_lock(path)?;
        pinned.extend(lock.pinned_commits().into_iter().map(str::to_owned));
    }
    Ok((pinned, locks.len()))
}

/// Every artifact-store key a build of some lock would restore from — the liveness set
/// [`dead_artifacts`] sweeps the store against.
///
/// Each lock is resolved and its compile nodes predicted exactly as `why-rebuild`
/// predicts them ([`predict`]), once for every selection
/// of the SoC's optional userspace trees, since naming one moves every userspace key.
/// Pinned mode only: a `--patches-path` co-dev build keys on a live checkout no lock
/// pins, so what it stored is reachable from no lock.
///
/// Returns the keys and how many locks were read for them, for the same reason
/// [`pinned_commits`] reports its count.
///
/// # Errors
///
/// A lock that does not parse or resolve, and a node whose key cannot be computed. The
/// key set must be complete, because an entry missing from it is a live entry deleted
/// and the cost of that is a recompile of up to an hour.
fn live_artifacts(
    root: &ConfigRoot,
) -> Result<(BTreeSet<StoreKey>, usize), Box<dyn std::error::Error>> {
    let locks = lock_files(root)?;
    let mut live = BTreeSet::new();
    for (reference, path) in &locks {
        let unknown = |why: String| -> Box<dyn std::error::Error> {
            format!(
                "cannot compute the artifact keys of {} ({why}); pruning without them \
                 would delete entries that lock's build still restores",
                path.display()
            )
            .into()
        };
        let lock = read_lock(path)?;
        let build = resolve_recipe(root, reference, &Overrides::default())
            .map_err(|e| unknown(e.to_string()))?;
        let optional: Vec<String> = build
            .image
            .iter()
            .flat_map(|i| &i.userspace)
            .filter(|t| t.optional)
            .map(|t| t.name.clone())
            .collect();
        for selection in subsets(&optional) {
            let nodes = predict(
                root,
                &lock,
                &build,
                &PredictOptions {
                    work_dir: work_dir_for(root, reference, None),
                    userspace: selection,
                    patches_path: None,
                    artifact_store: None,
                },
            )
            .map_err(|e| unknown(e.to_string()))?;
            for node in nodes {
                let keys = node
                    .keys
                    .ok_or_else(|| unknown(format!("node {} has no computable key", node.node)))?;
                live.extend(keys);
            }
        }
    }
    Ok((live, locks.len()))
}

/// Every subset of `names`, the empty one first, each in `names`' order.
fn subsets(names: &[String]) -> Vec<Vec<String>> {
    (0..1usize << names.len())
        .map(|mask| {
            names
                .iter()
                .enumerate()
                .filter(|(i, _)| mask & (1 << i) != 0)
                .map(|(_, n)| n.clone())
                .collect()
        })
        .collect()
}

/// The dead entries of the artifact store: those whose key no lock's build asks for,
/// and those with no key at all, which no restore can read. Sorted by path, as
/// [`artstore::entries`] lists them.
fn dead_artifacts(entries: &[StoreEntry], live: &BTreeSet<StoreKey>) -> Vec<PathBuf> {
    entries
        .iter()
        .filter(|e| e.key.as_ref().is_none_or(|k| !live.contains(k)))
        .map(|e| e.dir.clone())
        .collect()
}

/// The dead entries of one commit-addressed checkout cache: those named for a commit
/// no lock pins, in directory order made deterministic by sorting.
///
/// Only full-sha entries are candidates. Anything else in the store — a `.fetch-*`
/// staging dir a hard-killed clone left, or a file an operator dropped there — is not
/// commit-addressed, so its liveness is not decidable by this rule and it is left
/// alone. (The fetchers sweep their own stale staging dirs.)
fn unpinned_checkouts(store: &Path, pinned: &BTreeSet<String>) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(store) else {
        return Vec::new();
    };
    let mut dead: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter(|e| {
            e.file_name().to_str().is_some_and(|name| {
                boot2deb_core::sources::is_full_sha(name) && !pinned.contains(&name.to_lowercase())
            })
        })
        .map(|e| e.path())
        .collect();
    dead.sort();
    dead
}

/// What [`lock_checkouts`] found.
#[derive(Default)]
struct CheckoutLocks {
    /// The locks it took.
    held: Vec<LockFile>,
    /// The checkouts another run is using.
    busy: Vec<PathBuf>,
}

/// Take the lock of each cached checkout in `paths` without waiting for any. A path not
/// named for a commit has no such lock and is passed over.
fn lock_checkouts<'a>(
    paths: impl IntoIterator<Item = &'a PathBuf>,
) -> Result<CheckoutLocks, Box<dyn std::error::Error>> {
    let mut locks = CheckoutLocks::default();
    for path in paths {
        let (Some(store), Some(commit)) = (path.parent(), path.file_name()) else {
            continue;
        };
        let Some(commit) = commit
            .to_str()
            .filter(|c| boot2deb_core::sources::is_full_sha(c))
        else {
            continue;
        };
        match LockFile::try_exclusive(&tree_lock_path(store, commit))? {
            Some(lock) => locks.held.push(lock),
            None => locks.busy.push(path.clone()),
        }
    }
    Ok(locks)
}

/// The publication lock a provisioned rootfs at `path` has — `<path>.lock`, beside
/// the tree rather than inside it.
///
/// Listed here because [`boot2deb_engine::sandbox::reclaim_tree`] removes it with the
/// tree it belongs to, so a run that also has it as a target of its own has to know
/// it is already gone rather than never present.
fn publication_lock(path: &Path) -> Option<PathBuf> {
    let mut name = path.file_name()?.to_os_string();
    name.push(".lock");
    Some(path.with_file_name(name))
}

/// The directories directly under `dir`, sorted. None where `dir` does not exist.
fn subdirectories(dir: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    found.sort();
    found
}

/// Remove `target`. A work dir in `held` that is `target`, or is inside it, goes through
/// [`Removal::remove`], which removes the lock files after everything else.
fn remove(
    target: &Path,
    lock: PublicationLock,
    held: &mut Vec<Removal>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut whole = false;
    for removal in held.extract_if(.., |r| r.dir().starts_with(target)) {
        whole |= removal.dir() == target;
        removal.remove()?;
    }
    if !whole {
        boot2deb_engine::sandbox::reclaim_tree(target, lock)?;
    }
    Ok(())
}

/// Run `clean [RECIPE]`.
pub(crate) fn run(
    root: &ConfigRoot,
    recipe: Option<&str>,
    args: CleanArgs,
) -> Result<(), Box<dyn std::error::Error>> {
    let root_scoped = args.artifacts || args.verify_trees || args.kconfig || args.all_caches;
    let work_scoped = args.cache || args.sandbox || args.build_roots;
    // With no selector at all the target is the whole work dir, which is work-scoped.
    let work_scoped = work_scoped || !root_scoped;
    // A shared store is swept for every recipe at once. An operator who names one expects
    // the sweep to stop at it, so the two together are refused rather than swept wider.
    if !work_scoped && (recipe.is_some() || args.work_dir.is_some()) {
        return Err(
            "`--artifacts`, `--verify-trees`, `--kconfig` and `--all-caches` sweep stores \
             every recipe shares, so a RECIPE or --work-dir does not narrow them — leave it \
             out, or add `--cache`, `--sandbox` or `--build-roots` to clean that work dir too"
                .into(),
        );
    }

    // Each target records what its removal may take beside it: only this module knows
    // which of them are rootfs trees the provisioner published and which merely hold
    // some, and `reclaim_tree` cannot tell them apart from the path.
    let mut targets: Vec<(PathBuf, PublicationLock)> = Vec::new();
    // The work dirs this run removes from, each locked against every other command until
    // the run ends or the directory is gone.
    let mut held: Vec<Removal> = Vec::new();

    if work_scoped {
        let Some(recipe) = recipe else {
            return Err(
                "clean needs a RECIPE to say whose build scratch to remove; \
                        `--artifacts`, `--verify-trees`, `--kconfig` and `--all-caches` \
                        sweep the shared caches without one"
                    .into(),
            );
        };
        // Validate the recipe-name shape (reject `..`/absolute/separators) before it is
        // joined into a filesystem path, consistent with the config write paths.
        BuildPoint::parse(recipe)?;
        let work_dir = work_dir_for(root, recipe, args.work_dir);
        // Every work-dir target sits inside a path the caller may have chosen, so the
        // ownership stamp gates all of them. The root-scoped stores are exempt: their
        // paths come from `--root`, not from a caller-supplied directory name.
        check_work_dir_removable(&work_dir, args.force)?;
        if !args.dry_run {
            held.extend(lock_for_removal(&work_dir)?);
        }
        if !(args.cache || args.sandbox || args.build_roots) {
            targets.push((work_dir, PublicationLock::Keep));
        } else {
            if args.cache {
                targets.push((work_dir.join("cache"), PublicationLock::Keep));
            }
            if args.sandbox {
                targets.push((work_dir.join("sandbox"), PublicationLock::Keep));
            }
            // Enumerated by the module that creates these trees rather than reconstructed
            // here, so what is swept and what is spared cannot drift from how they are
            // named. It returns the trees that exist, which is why this extends
            // rather than pushes.
            //
            // The one selector whose targets are published rootfs trees, so the one
            // that takes the lock beside each: it makes those locks targets of its
            // own too, which is what the `taken` bookkeeping below is for.
            if args.build_roots {
                targets.extend(
                    boot2deb_engine::sandbox::build_root_trees(&work_dir)
                        .into_iter()
                        .map(|tree| (tree, PublicationLock::Take)),
                );
            }
        }
    }

    // Every root-scoped store contains published trees rather than being one — the
    // kconfig cache has a work dir with a provisioned cross root under it, the checkout
    // caches have git trees — so none of their `.lock` siblings is this removal's to
    // take.
    if (args.all_caches || args.kconfig) && !args.dry_run {
        for scratch in subdirectories(&kconfig_cache(root)) {
            held.extend(lock_for_removal(&scratch)?);
        }
    }
    if args.all_caches {
        targets.push((cache_dir(root), PublicationLock::Keep));
    }
    if args.artifacts {
        // Every key is computed before anything is removed: a lock that will not
        // resolve must abort the whole run, not leave it half-swept.
        let (live, locks) = live_artifacts(root)?;
        let entries = artstore::entries(&artifact_cache(root))?;
        let dead = dead_artifacts(&entries, &live);
        // Said before any removal, for the reason the `--verify-trees` count is: a sweep
        // run without the `--overlay` flags a build uses reads fewer locks.
        println!(
            "  {} of {} artifact entr{} reached by {locks} lock(s) across {} config root(s)",
            entries.len() - dead.len(),
            entries.len(),
            if entries.len() == 1 { "y" } else { "ies" },
            root.search_paths().len()
        );
        targets.extend(dead.into_iter().map(|dir| (dir, PublicationLock::Keep)));
    }
    if args.kconfig {
        targets.push((kconfig_cache(root), PublicationLock::Keep));
    }
    if args.verify_trees {
        // Resolved before anything is removed: a lock that will not parse must abort
        // the whole run, not leave it half-swept.
        let (pinned, locks) = pinned_commits(root)?;
        // Said before any removal, because this is the one input to the liveness rule
        // the command cannot check for itself: a sweep run without the `--overlay`
        // flags a build uses reads fewer locks and calls their checkouts dead.
        println!(
            "  {} commit(s) pinned by {locks} lock(s) across {} config root(s)",
            pinned.len(),
            root.search_paths().len()
        );
        for store in [
            verify_trees_cache(root),
            patches_cache(root),
            blob_cache(root),
        ] {
            targets.extend(
                unpinned_checkouts(&store, &pinned)
                    .into_iter()
                    .map(|checkout| (checkout, PublicationLock::Keep)),
            );
        }
    }

    // A checkout another run is reading or patching stays. The locks of the others are
    // kept until this run ends, so none of them is taken into use while it is removed.
    let mut tree_locks = Vec::new();
    if !args.dry_run && args.verify_trees {
        let locks = lock_checkouts(targets.iter().map(|(target, _)| target))?;
        targets.retain(|(target, _)| !locks.busy.contains(target));
        for busy in &locks.busy {
            println!("  {} (in use by another run, kept)", busy.display());
        }
        tree_locks = locks.held;
    }
    if !args.dry_run && args.all_caches {
        let mut checkouts = Vec::new();
        for store in [verify_trees_cache(root), patches_cache(root)] {
            checkouts.extend(unpinned_checkouts(&store, &BTreeSet::new()));
        }
        let locks = lock_checkouts(&checkouts)?;
        if let Some(busy) = locks.busy.first() {
            return Err(format!(
                "{} is in use by another run, so the cache was left alone; run this again \
                 when that run ends",
                busy.display()
            )
            .into());
        }
        tree_locks = locks.held;
    }

    let mut removed_any = false;
    // Every path an earlier removal in this run already took. A `PublicationLock::Take`
    // removal takes the `<tree>.lock` a published rootfs has, along with the tree —
    // and `--build-roots`, the one selector that asks for that, makes each such lock
    // a target in its own right. Reporting it "absent" would read as a target that was
    // never there, and would contradict the `--dry-run` line that listed it.
    let mut taken: BTreeSet<PathBuf> = BTreeSet::new();
    for (target, lock) in &targets {
        if !target.exists() {
            if taken.contains(target) {
                println!("  removed {} (with its tree)", target.display());
                removed_any = true;
            } else {
                println!("  {} (absent)", target.display());
            }
            continue;
        }
        let size = human_size(dir_size(target));
        if args.dry_run {
            println!("  would remove {} ({size})", target.display());
        } else {
            // `--build-roots` lists the `.lock` and `.pkgs` files beside each tree as
            // well as the trees, and a base is only reusable with its manifest — so
            // leaving the files would leave a base that re-provisions anyway, having
            // spared nothing.
            // A hard-killed build leaves two kinds of directory the caller cannot
            // delete on its own: a provisioned rootfs whose files belong to
            // subordinate uids, and the mode-`0` work area an unprivileged overlay
            // leaves under every layer. `reclaim_tree` removes both, through the id-map
            // whose uids own them. The kconfig scratch needs this too: each of its work
            // dirs contains a provisioned cross root.
            remove(target, *lock, &mut held)
                .map_err(|e| format!("failed to remove {}: {e}", target.display()))?;
            // Only a removal that was asked to take the lock did; recording one that
            // was not would report a still-standing file as already gone.
            if *lock == PublicationLock::Take {
                if let Some(lock) = publication_lock(target) {
                    taken.insert(lock);
                }
            }
            println!("  removed {} ({size})", target.display());
            removed_any = true;
        }
    }
    drop(tree_locks);
    if args.dry_run {
        println!("(dry run — nothing removed)");
    } else if !removed_any {
        println!("nothing to remove");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testsupport::repo_root;
    use crate::workdir::mark_work_dir;

    /// A stamped work dir holding one build root, one packaging root, the files a
    /// bootstrap leaves beside each, and an overlay upper.
    fn stamped_work_dir() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        mark_work_dir(tmp.path()).unwrap();
        let sandbox = tmp.path().join("sandbox");
        for leaf in ["build-arm64-forky-0123456789ab", "package-amd64-forky-ba98"] {
            std::fs::create_dir_all(sandbox.join(leaf)).unwrap();
            std::fs::write(sandbox.join(leaf).join("marker"), "x").unwrap();
            std::fs::write(sandbox.join(format!("{leaf}.lock")), "").unwrap();
            std::fs::write(sandbox.join(format!("{leaf}.pkgs")), "manifest").unwrap();
        }
        std::fs::create_dir_all(sandbox.join("layers/ffmpeg/upper")).unwrap();
        // What an unprivileged overlay leaves beside the upper: a work area holding a
        // directory the kernel sets to mode `0`. It is owned by the caller and still
        // undeletable, because a recursive remove cannot descend into it.
        let work = sandbox.join("layers/ffmpeg/.upper.work/work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::set_permissions(&work, std::os::unix::fs::PermissionsExt::from_mode(0o000))
            .unwrap();
        tmp
    }

    /// A work-dir-scoped invocation: every root-scoped selector off, so the only
    /// thing under test is what happens inside `work_dir`.
    fn args(work_dir: &std::path::Path, build_roots: bool, sandbox: bool) -> CleanArgs {
        CleanArgs {
            work_dir: Some(work_dir.to_path_buf()),
            cache: false,
            sandbox,
            build_roots,
            artifacts: false,
            verify_trees: false,
            kconfig: false,
            all_caches: false,
            dry_run: false,
            force: false,
        }
    }

    /// A root-scoped invocation: no work dir, no recipe, one cache selector.
    fn cache_args(verify_trees: bool, kconfig: bool, all_caches: bool) -> CleanArgs {
        CleanArgs {
            work_dir: None,
            cache: false,
            sandbox: false,
            build_roots: false,
            artifacts: false,
            verify_trees,
            kconfig,
            all_caches,
            dry_run: false,
            force: false,
        }
    }

    #[test]
    fn build_roots_removes_the_build_roots_and_layers_and_spares_the_packaging_root() {
        let tmp = stamped_work_dir();
        let sandbox = tmp.path().join("sandbox");
        run(
            &repo_root(),
            Some("turing-rk1/forky"),
            args(tmp.path(), true, false),
        )
        .unwrap();

        assert!(!sandbox.join("build-arm64-forky-0123456789ab").exists());
        // The files beside the tree go with it: a base kept without its manifest is
        // not reusable, so leaving them would spare nothing and confuse the next read.
        assert!(!sandbox.join("build-arm64-forky-0123456789ab.lock").exists());
        assert!(!sandbox.join("build-arm64-forky-0123456789ab.pkgs").exists());
        assert!(!sandbox.join("layers").exists());
        // The whole point of the selector: the packaging root is never layered, so it
        // cannot skew, and re-bootstrapping it is the cost `--sandbox` charges.
        assert!(sandbox.join("package-amd64-forky-ba98/marker").exists());
        assert!(sandbox.join("package-amd64-forky-ba98.pkgs").exists());
    }

    #[test]
    fn sandbox_removes_the_packaging_root_too() {
        // The contrast that makes the narrow selector worth having, asserted rather
        // than assumed — `--sandbox` is the coarse answer to the same skew.
        let tmp = stamped_work_dir();
        run(
            &repo_root(),
            Some("turing-rk1/forky"),
            args(tmp.path(), false, true),
        )
        .unwrap();
        assert!(!tmp.path().join("sandbox").exists());
    }

    #[test]
    fn clean_removes_the_mode_zero_overlay_work_area() {
        // The regression: `remove_dir_all` runs as the caller and stops at the mode-`0`
        // work directory, so `clean` failed with `Permission denied` on exactly the
        // builds that layer — which is every image build.
        let tmp = stamped_work_dir();
        let work_dir = tmp.path().to_path_buf();
        run(
            &repo_root(),
            Some("turing-rk1/forky"),
            args(&work_dir, false, false),
        )
        .unwrap();
        assert!(!work_dir.exists(), "the whole work dir goes");
    }

    /// A config root holding one recipe lock that pins `pinned`, plus a
    /// commit-addressed checkout store holding both a pinned and an unpinned tree.
    fn config_root_with_checkouts(pinned: &str, dead: &str) -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let recipes = tmp.path().join("recipes/turing-rk1");
        std::fs::create_dir_all(&recipes).unwrap();
        std::fs::write(
            recipes.join("forky.lock"),
            format!(
                "[kernel]\n\
                 id = \"k\"\n\
                 source = \"https://k.example/k.git\"\n\
                 ref = \"v1\"\n\
                 commit = \"{pinned}\"\n\
                 revision = 1\n\
                 config_sha256 = \"dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd\"\n"
            ),
        )
        .unwrap();
        for commit in [pinned, dead] {
            let tree = tmp.path().join("cache/verify-trees").join(commit);
            std::fs::create_dir_all(&tree).unwrap();
            std::fs::write(tree.join("Makefile"), "x").unwrap();
        }
        tmp
    }

    #[test]
    fn subsets_cover_every_selection_of_the_optional_trees() {
        let names = ["libmali".to_string(), "extra".to_string()];
        let all = subsets(&names);
        assert_eq!(all.len(), 4);
        assert!(all[0].is_empty(), "a plain build names none");
        assert!(all.contains(&vec!["libmali".to_string(), "extra".to_string()]));
        assert_eq!(subsets(&[]), vec![Vec::<String>::new()]);
    }

    #[test]
    fn an_entry_is_dead_when_no_lock_reaches_its_key_or_it_has_none() {
        let key = |node: &str, sig: &str| StoreKey {
            node: node.into(),
            signature: sig.into(),
        };
        let entry = |dir: &str, k: Option<StoreKey>| StoreEntry {
            dir: PathBuf::from(dir),
            key: k,
        };
        let entries = [
            entry("/s/kernel/a", Some(key("kernel", "a"))),
            entry("/s/kernel/b", Some(key("kernel", "b"))),
            // The same signature under another node is another entry entirely.
            entry("/s/ffmpeg/a", Some(key("ffmpeg", "a"))),
            entry("/s/uboot/c", None),
        ];
        let live = BTreeSet::from([key("kernel", "a"), key("uboot", "c")]);
        assert_eq!(
            dead_artifacts(&entries, &live),
            [
                PathBuf::from("/s/kernel/b"),
                PathBuf::from("/s/ffmpeg/a"),
                PathBuf::from("/s/uboot/c"),
            ]
        );
    }

    #[test]
    fn the_live_artifact_set_is_what_the_prediction_asks_for() {
        // Over the shipped tree, offline: every key is derived from the locks and the
        // resolution, never probed from a store.
        let root = repo_root();
        let (live, locks) = live_artifacts(&root).unwrap();
        assert_eq!(locks, lock_files(&root).unwrap().len());
        // The RK1 recipe's kernel key is the one `why-rebuild` predicts for it.
        let recipe = "turing-rk1/forky";
        let lock = root.lock(&BuildPoint::parse(recipe).unwrap()).unwrap();
        let build = resolve_recipe(&root, recipe, &Overrides::default()).unwrap();
        let nodes = predict(
            &root,
            &lock,
            &build,
            &PredictOptions {
                work_dir: PathBuf::from("/nonexistent"),
                userspace: Vec::new(),
                patches_path: None,
                artifact_store: None,
            },
        )
        .unwrap();
        let kernel = nodes.iter().find(|n| n.node == "kernel").unwrap();
        for key in kernel.keys.as_ref().unwrap() {
            assert!(live.contains(key), "{key:?} is reached by {recipe}");
        }
    }

    #[test]
    fn a_lock_whose_keys_cannot_be_computed_aborts_the_artifact_sweep() {
        // A lock with no recipe behind it resolves to nothing, so its build's keys are
        // unknown. Pruning anyway would delete what that build restores.
        let tmp = config_root_with_checkouts(&"a".repeat(40), &"b".repeat(40));
        let err = live_artifacts(&ConfigRoot::new(tmp.path())).unwrap_err();
        assert!(
            err.to_string().contains("cannot compute the artifact keys"),
            "{err}"
        );
    }

    #[test]
    fn verify_trees_prunes_the_unpinned_and_keeps_the_pinned() {
        let pinned = "a".repeat(40);
        let dead = "b".repeat(40);
        let tmp = config_root_with_checkouts(&pinned, &dead);
        let trees = tmp.path().join("cache/verify-trees");
        // Not commit-addressed, so its liveness is not decidable by this rule: a
        // staging dir a hard-killed clone left, and a file an operator dropped in.
        std::fs::create_dir_all(trees.join(".fetch-abc123/repo")).unwrap();
        std::fs::write(trees.join("NOTES"), "keep me").unwrap();
        // The sibling patches cache is swept by the same rule, off the same pinned set.
        let patches = tmp.path().join("cache/patches");
        std::fs::create_dir_all(patches.join(&dead)).unwrap();
        // And the firmware blob cache, keyed on the lock's `[blobs] commit`.
        let blobs = tmp.path().join("cache/blobs");
        std::fs::create_dir_all(blobs.join(&dead)).unwrap();
        std::fs::create_dir_all(blobs.join(&pinned)).unwrap();

        run(
            &ConfigRoot::new(tmp.path()),
            None,
            cache_args(true, false, false),
        )
        .unwrap();

        assert!(trees.join(&pinned).exists(), "a pinned checkout is live");
        assert!(!trees.join(&dead).exists(), "an unpinned checkout is dead");
        assert!(!patches.join(&dead).exists(), "and so is its patches twin");
        assert!(!blobs.join(&dead).exists(), "and its blob twin");
        assert!(
            blobs.join(&pinned).exists(),
            "while a pinned blob commit is live"
        );
        assert!(trees.join(".fetch-abc123").exists());
        assert!(trees.join("NOTES").exists());
    }

    /// The smallest whole lock that pins u-boot at `commit`.
    fn uboot_lock(commit: &str) -> String {
        let (blobs, sha) = ("e".repeat(40), "9".repeat(64));
        format!(
            "[uboot]\nsource = \"u://s\"\nref = \"v2\"\ncommit = \"{commit}\"\n\
             revision = 1\nconfig_sha256 = \"{sha}\"\n\
             [blobs]\nsource = \"b://s\"\nref = \"master\"\ncommit = \"{blobs}\"\n\
             atf = \"bl31.elf@sha256:{sha}\"\ntpl = \"ddr.bin@sha256:{sha}\"\n"
        )
    }

    #[test]
    fn verify_trees_counts_a_lock_in_any_root_and_at_either_depth() {
        // Liveness is a property of the whole config tree, so an overlay's lock keeps a
        // checkout just as a shipped one does — and a stray top-level `recipes/*.lock`
        // counts too, since the sweep reads lock *files* rather than the recipe
        // inventory (a lock whose `.toml` was deleted still pins its checkouts).
        let overlay_pin = "c".repeat(40);
        let toplevel_pin = "d".repeat(40);
        let tmp = config_root_with_checkouts(&"a".repeat(40), &overlay_pin);
        let overlay = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(overlay.path().join("recipes/h96-max-m9")).unwrap();
        std::fs::write(
            overlay.path().join("recipes/h96-max-m9/forky.lock"),
            uboot_lock(&overlay_pin),
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("recipes/stray.lock"),
            uboot_lock(&toplevel_pin),
        )
        .unwrap();
        let trees = tmp.path().join("cache/verify-trees");
        std::fs::create_dir_all(trees.join(&toplevel_pin)).unwrap();

        let root =
            ConfigRoot::with_overlays(tmp.path().to_path_buf(), vec![overlay.path().to_path_buf()])
                .unwrap();
        run(&root, None, cache_args(true, false, false)).unwrap();

        assert!(trees.join(&overlay_pin).exists(), "pinned by the overlay");
        assert!(trees.join(&toplevel_pin).exists(), "pinned by a stray lock");
    }

    #[test]
    fn verify_trees_reads_past_the_solved_package_manifests() {
        // A `<recipe>.pkgs.lock` sits beside the lock it belongs to and shares the
        // extension, but contains `name version arch sha256` lines rather than TOML. Read
        // as a lock it is a parse error, which under the abort rule would make the
        // sweep a no-op on every real config tree.
        let pinned = "a".repeat(40);
        let dead = "b".repeat(40);
        let tmp = config_root_with_checkouts(&pinned, &dead);
        std::fs::write(
            tmp.path().join("recipes/turing-rk1/forky.pkgs.lock"),
            "# solved package manifest\nadduser 3.157 all ".to_string() + &"3".repeat(64) + "\n",
        )
        .unwrap();

        run(
            &ConfigRoot::new(tmp.path()),
            None,
            cache_args(true, false, false),
        )
        .unwrap();

        assert!(!tmp.path().join("cache/verify-trees").join(&dead).exists());
        assert!(tmp.path().join("cache/verify-trees").join(&pinned).exists());
    }

    #[test]
    fn verify_trees_aborts_rather_than_sweep_on_an_unreadable_lock() {
        // The safety property the whole selector rests on: a pinned set that is
        // *narrower* than the truth deletes a live checkout. A lock that will not parse
        // means the set cannot be known, so nothing is removed — not even the entries
        // the readable locks already proved dead.
        let dead = "b".repeat(40);
        let tmp = config_root_with_checkouts(&"a".repeat(40), &dead);
        std::fs::write(
            tmp.path().join("recipes/turing-rk1/trixie.lock"),
            "[kernel]\nthis is not a lock\n",
        )
        .unwrap();

        let err = run(
            &ConfigRoot::new(tmp.path()),
            None,
            cache_args(true, false, false),
        )
        .unwrap_err();

        assert!(err.to_string().contains("trixie.lock"), "{err}");
        assert!(
            tmp.path().join("cache/verify-trees").join(&dead).exists(),
            "nothing is removed when the pinned set is unknown"
        );
    }

    #[test]
    fn kconfig_removes_the_scratch_tree_and_needs_no_recipe() {
        // The shape the by-hand sweep lacked: one command for every slug, with no
        // `--work-dir` and no ownership stamp, because the path comes from `--root`.
        let tmp = tempfile::tempdir().unwrap();
        let scratch = tmp.path().join("cache/kconfig/turing-rk1-forky");
        std::fs::create_dir_all(scratch.join("build")).unwrap();
        let artifacts = tmp.path().join("cache/artifacts/node");
        std::fs::create_dir_all(&artifacts).unwrap();

        run(
            &ConfigRoot::new(tmp.path()),
            None,
            cache_args(false, true, false),
        )
        .unwrap();

        assert!(!tmp.path().join("cache/kconfig").exists());
        assert!(artifacts.exists(), "a sibling store is not collateral");
    }

    #[test]
    fn all_caches_takes_the_pinned_checkouts_and_every_sibling_store() {
        // The contrast that makes `--verify-trees` worth having: liveness stops
        // mattering, and the whole tree goes.
        let pinned = "a".repeat(40);
        let tmp = config_root_with_checkouts(&pinned, &"b".repeat(40));
        std::fs::create_dir_all(tmp.path().join("cache/artifacts/node")).unwrap();
        std::fs::create_dir_all(tmp.path().join("cache/extra-debs")).unwrap();

        run(
            &ConfigRoot::new(tmp.path()),
            None,
            cache_args(false, false, true),
        )
        .unwrap();

        assert!(!tmp.path().join("cache").exists());
        assert!(
            tmp.path().join("recipes/turing-rk1/forky.lock").exists(),
            "the config tree is not a cache"
        );
    }

    #[test]
    fn a_work_dir_scoped_clean_without_a_recipe_is_refused() {
        // The whole-tree default and the work-dir selectors have nothing to address
        // without a recipe, so this is a usage error and not an empty sweep.
        let tmp = tempfile::tempdir().unwrap();
        let root = ConfigRoot::new(tmp.path());
        for args in [cache_args(false, false, false), {
            let mut a = cache_args(false, false, false);
            a.sandbox = true;
            a
        }] {
            let err = run(&root, None, args).unwrap_err();
            assert!(err.to_string().contains("needs a RECIPE"), "{err}");
        }
    }

    #[test]
    fn a_container_target_leaves_the_lock_sibling_beside_it() {
        // The distinction `PublicationLock` exists to make. A work dir and the
        // `sandbox/` subtree under it *hold* published rootfs trees rather than being
        // one, so `<target>.lock` is an unrelated path — plausibly someone else's file
        // — that the caller never named. It is not a target, and for the whole-tree
        // default it sits one level up from the stamped directory the ownership guard
        // checks, which is where a mistyped `--work-dir` would land.
        //
        // The `.pkgs` sibling is the control: nothing ever took it, and both files are
        // the test's own in exactly the same sense.
        for sandbox_only in [false, true] {
            let outer = tempfile::tempdir().unwrap();
            let work_dir = outer.path().join("work");
            mark_work_dir(&work_dir).unwrap();
            std::fs::create_dir_all(work_dir.join("sandbox/build-arm64-forky-abc")).unwrap();
            let (removed, sibling_of) = if sandbox_only {
                (work_dir.join("sandbox"), work_dir.clone())
            } else {
                (work_dir.clone(), outer.path().to_path_buf())
            };
            let name = removed.file_name().unwrap().to_str().unwrap().to_string();
            let lock = sibling_of.join(format!("{name}.lock"));
            let pkgs = sibling_of.join(format!("{name}.pkgs"));
            std::fs::write(&lock, "someone else's").unwrap();
            std::fs::write(&pkgs, "someone else's").unwrap();

            run(
                &repo_root(),
                Some("turing-rk1/forky"),
                args(&work_dir, false, sandbox_only),
            )
            .unwrap();

            assert!(!removed.exists(), "the target itself goes either way");
            assert_eq!(
                std::fs::read(&lock).unwrap(),
                b"someone else's",
                "the lock beside {} is not this removal's to take",
                removed.display(),
            );
            assert!(pkgs.exists(), "nor is anything else beside it");
        }
    }

    #[test]
    fn a_shared_store_is_not_swept_for_one_recipe() {
        let tmp = tempfile::tempdir().unwrap();
        let root = ConfigRoot::new(tmp.path());
        let kept = kconfig_cache(&root).join("board");
        std::fs::create_dir_all(&kept).unwrap();
        let kconfig = || CleanArgs {
            kconfig: true,
            ..args(&tmp.path().join("w"), false, false)
        };
        let err = run(&root, Some("board/forky"), kconfig()).unwrap_err();
        assert!(err.to_string().contains("every recipe shares"), "{err}");
        assert!(kept.exists());
    }

    #[test]
    fn a_checkout_in_use_is_reported_busy() {
        let tmp = tempfile::tempdir().unwrap();
        let [used, free] = ["a", "b"].map(|c| tmp.path().join(c.repeat(40)));
        let _user = LockFile::shared(&tree_lock_path(tmp.path(), &"a".repeat(40)), || {}).unwrap();
        let locks = lock_checkouts([&used, &free, &tmp.path().join("kconfig")]).unwrap();
        assert_eq!(locks.busy, [used]);
        assert_eq!(locks.held.len(), 1);
    }

    #[test]
    fn a_trees_publication_lock_is_named_beside_it_not_inside_it() {
        // What `reclaim_tree` takes along with a tree, and therefore what the removal
        // report has to recognize as already gone rather than never present.
        assert_eq!(
            publication_lock(Path::new("/w/sandbox/build-arm64-forky-abc")),
            Some(PathBuf::from("/w/sandbox/build-arm64-forky-abc.lock"))
        );
        // A path with no final component is no tree, so it has no lock.
        assert_eq!(publication_lock(Path::new("/")), None);
    }

    #[test]
    fn build_roots_refuses_a_work_dir_it_did_not_stamp() {
        // The guard covers every selector that removes within a caller-named path,
        // and this one names paths it discovered by reading that directory.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("sandbox")).unwrap();
        let err = run(
            &repo_root(),
            Some("turing-rk1/forky"),
            args(tmp.path(), true, false),
        )
        .unwrap_err();
        assert!(err.to_string().contains("not stamped"), "{err}");
    }
}
