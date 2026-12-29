//! `clean`: remove a recipe's build scratch (or a selected subtree), and sweep the
//! durable caches every recipe shares, to reclaim disk or force a clean rebuild.
//! `--dry-run` previews with sizes and removes nothing.
//!
//! Two scopes of selector, distinguished by what they can address.
//!
//! The **work-dir** selectors name part of one recipe's scratch:
//!
//! - `--cache`, the rootfs early-cutoff cache.
//! - No selector at all, which takes the whole tree.
//!
//! They need a recipe and they need the ownership stamp. Without that guard a mistyped
//! `--work-dir` would be a recursive delete of an arbitrary tree (see
//! [`check_work_dir_removable`], which `--force` overrides).
//!
//! The **root-scoped** selectors name stores under the config root that every recipe
//! shares:
//!
//! - `--sandbox`, the base roots, pruned to what some lock's build uses.
//! - `--packages`, the `.deb`s the provisioner downloaded.
//! - `--artifacts`, the Tier-2 artifact store, pruned to what some lock uses.
//! - `--sources`, the auto-fetched source checkouts and firmware blobs, pruned to
//!   what some lock pins.
//! - `--kconfig`, `verify-config`'s scratch tree.
//! - `--all-caches`, the whole durable cache tree.
//!
//! Their paths are derived from `--root` rather than chosen by the caller, so they
//! sweep without a recipe and without the stamp. That is what makes a routine disk
//! sweep one command instead of one per slug.
//!
//! Every removal goes through [`boot2deb_engine::sandbox::reclaim_tree`], which is the
//! only route that gets past the mode-`0` work area an overlay leaves and past a
//! subuid-owned tree.
//!
//! Nothing is removed from under a command that is using it. `clean` takes the locks of
//! every work dir it removes from ([`lock_for_removal`]), and waits for the builds,
//! readers and `shell` sessions that have them. It does not wait for a store every recipe
//! shares, since some run could always be using that. A base root, the package cache or a
//! checkout in use is kept and reported, and `--all-caches` is refused. `--dry-run` takes
//! no lock.
//!
//! `--sources`, `--artifacts` and `--sandbox` prune *within* a store rather than
//! removing it, because all three stores are addressed by something a lock decides:
//!
//! - The three fetch caches (sources, `patches` checkouts, firmware blobs) are
//!   commit-addressed. An entry whose commit no lock in the config tree pins can only
//!   be re-fetched, never read back from, and is dead. A submodule's commit is recorded
//!   by the source that has it, and stays with that source.
//! - The artifact store is addressed by each node's output signature. An entry whose
//!   key no lock's build predicts ([`live_artifacts`]) is never restored, and is dead.
//! - A base root is named for what a build asks the archive for. One whose name no lock's
//!   build gives ([`live_roots`]) is dead, and so is one that a newer root of the same
//!   name has replaced.
//!
//! Each decision is only sound if the live set is complete. A lock that cannot be read,
//! parsed or (for the artifact keys and the root names) resolved therefore aborts the
//! sweep rather than narrowing it. The one narrowing this cannot detect is a missing
//! `--overlay`. The locks are read from the search paths, so a sweep invoked without the
//! overlays a build uses never sees them. The run reports how many locks it read for that
//! reason, and a count short of the tree the operator knows is the signal.

use super::why_rebuild::{PredictOptions, Predictor};
use crate::args::CleanArgs;
use crate::config::{
    artifact_cache, base_roots_dir, blob_cache, cache_dir, kconfig_cache, lock_digest,
    package_cache, patches_cache, sources_cache, PinnedBuild, Staleness,
};
use crate::fsutil::dir_size;
use crate::sandboxes;
use crate::workdir::{check_work_dir_removable, lock_for_removal, Removal, WorkDir};
use boot2deb_core::lock::{Lock, SnapshotMode};
use boot2deb_core::model::Overrides;
use boot2deb_core::weight::format_bytes;
use boot2deb_core::{BuildPoint, ConfigRoot};
use boot2deb_engine::artstore::{self, StoreEntry, StoreKey};
use boot2deb_engine::lockfile::LockFile;
use boot2deb_engine::sandbox::{
    base_roots, unused_base_roots, Claim, PackageCache, PublicationLock,
};
use boot2deb_engine::srcfetch::{submodule_commits, tree_lock_path};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// One lock file of the config tree, read.
struct ReadLock {
    /// Where it is.
    path: PathBuf,
    /// The build point it is named for.
    reference: String,
    lock: Lock,
    /// The sha256 of the file, from the same read.
    sha256: String,
}

impl ReadLock {
    /// The build point as the config resolves it now, with this lock.
    fn pinned(
        &self,
        root: &ConfigRoot,
        staleness: Staleness,
    ) -> Result<PinnedBuild, Box<dyn std::error::Error>> {
        PinnedBuild::of_lock(
            root,
            BuildPoint::parse(&self.reference)?,
            (self.lock.clone(), self.sha256.clone()),
            &Overrides::default(),
            staleness,
        )
    }
}

/// Every lock file in the config tree, which each prune decides what is live from.
///
/// How many there are is reported to the operator, because the one way a live set can be
/// silently narrow is outside the command's reach. The search paths come from `--overlay`,
/// so a sweep invoked without the overlays a build uses reads fewer locks and calls their
/// entries dead. A count that does not match the tree the operator knows is the signal.
///
/// # Errors
///
/// Any unreadable directory or unparseable lock. The sweep must not proceed on a partial
/// answer, because what is missing from a live set is deleted.
fn read_locks(root: &ConfigRoot) -> Result<Vec<ReadLock>, Box<dyn std::error::Error>> {
    root.lock_files()?
        .into_iter()
        .map(|(reference, path)| {
            let text = std::fs::read_to_string(&path)
                .map_err(|e| format!("read {}: {e}", path.display()))?;
            Ok(ReadLock {
                lock: Lock::from_toml_str(&text, &path.display().to_string())?,
                sha256: lock_digest(&text),
                path,
                reference,
            })
        })
        .collect()
}

/// Every commit that `locks` pin: the liveness set [`unpinned_checkouts`] sweeps a
/// commit-addressed cache against.
fn pinned_commits(locks: &[ReadLock]) -> BTreeSet<String> {
    locks.iter().flat_map(|l| l.lock.pinned_commits()).collect()
}

/// Every artifact-store key a build of some lock would restore from — the liveness set
/// [`dead_artifacts`] sweeps the store against.
///
/// Each lock is resolved and its compile nodes predicted exactly as `why-rebuild`
/// predicts them ([`Predictor`]), once for every choice a build of it can make that moves
/// a key:
///
/// - Every selection of the SoC's optional userspace trees, since naming one moves every
///   userspace key.
/// - Every `--snapshot` mode the lock supports, since the mode is in each root's identity.
///   A lock with no captured snapshot supports only `off`.
///
/// Pinned mode only: a `--patches-path` co-dev build keys on a live checkout no lock
/// pins, so what it stored is reachable from no lock.
///
/// # Errors
///
/// A lock that does not resolve, one the config has moved away from, and a node
/// whose key cannot be computed. The key set must be complete, because an entry missing
/// from it is a live entry deleted and the cost of that is a recompile of up to an hour.
fn live_artifacts(
    root: &ConfigRoot,
    locks: &[ReadLock],
) -> Result<BTreeSet<StoreKey>, Box<dyn std::error::Error>> {
    let mut live = BTreeSet::new();
    for lock in locks {
        let keys = lock_artifacts(root, lock).map_err(|why| {
            format!(
                "cannot compute the artifact keys of {} ({why}); pruning without them \
                 would delete entries that lock's build still restores",
                lock.path.display()
            )
        })?;
        live.extend(keys);
    }
    Ok(live)
}

/// The keys of [`live_artifacts`] that `lock` adds.
fn lock_artifacts(
    root: &ConfigRoot,
    lock: &ReadLock,
) -> Result<BTreeSet<StoreKey>, Box<dyn std::error::Error>> {
    let pinned = lock.pinned(root, Staleness::Enforce)?;
    let predictor = Predictor::new(root, &pinned)?;
    let work_dir = WorkDir::of(root, &lock.reference, None);
    let optional: Vec<String> = pinned
        .build
        .image
        .iter()
        .flat_map(|i| &i.userspace)
        .filter(|t| t.optional)
        .map(|t| t.name.clone())
        .collect();
    let mut keys = BTreeSet::new();
    for &mode in snapshot_modes(&pinned.lock) {
        let env = predictor.env(Some(mode))?;
        for selection in subsets(&optional) {
            let nodes = predictor.nodes(
                &env,
                &PredictOptions {
                    work_dir: &work_dir,
                    userspace: &pinned.userspace(&selection)?,
                    patches_path: None,
                    artifact_store: None,
                },
            )?;
            for node in nodes {
                keys.extend(node.keys);
            }
        }
    }
    Ok(keys)
}

/// The `--snapshot` modes a build of `lock` can run under.
fn snapshot_modes(lock: &Lock) -> &'static [SnapshotMode] {
    match lock.snapshot {
        Some(_) => &[SnapshotMode::Off, SnapshotMode::Fallback, SnapshotMode::Pin],
        None => &[SnapshotMode::Off],
    }
}

/// The name of every base root that a build of one of `locks` provisions. Each lock counts
/// with the snapshot mode it captured, which is what a build with no `--snapshot` uses.
///
/// # Errors
///
/// A lock that does not resolve. A name missing from the set is a root that the next build
/// has to bootstrap again.
fn live_roots(
    root: &ConfigRoot,
    locks: &[ReadLock],
) -> Result<BTreeSet<String>, Box<dyn std::error::Error>> {
    let host = boot2deb_core::HostInfo::detect();
    let mut live = BTreeSet::new();
    for lock in locks {
        // A root is only the cost of a bootstrap, so a lock that is waiting for its
        // `update` keeps its roots and does not stop the sweep.
        let pinned = lock.pinned(root, Staleness::Skip).map_err(|why| {
            format!(
                "cannot name the base roots of {} ({why}); pruning without them would \
                 delete roots that lock's build uses",
                lock.path.display()
            )
        })?;
        let archive = sandboxes::archive_for(&pinned.build, Some(&pinned.lock), None)?;
        live.extend(sandboxes::root_names(
            &pinned.build,
            host.debian_arch(),
            &archive,
            &sandboxes::host_archive(&pinned.build, &archive)?,
        ));
    }
    Ok(live)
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

/// `pinned`, with the commits that the pinned sources in the cache at `sources` record for
/// their submodules. A build fetches a submodule at that commit, and no lock states it.
///
/// # Errors
///
/// A cached source that git cannot read.
fn with_submodules(
    sources: &Path,
    pinned: BTreeSet<String>,
) -> Result<BTreeSet<String>, Box<dyn std::error::Error>> {
    let mut kept = pinned.clone();
    for commit in &pinned {
        kept.extend(submodule_commits(sources, commit)?);
    }
    Ok(kept)
}

/// The dead entries of one commit-addressed checkout cache: those named for a commit
/// no lock pins, in directory order made deterministic by sorting.
///
/// Only full-sha entries are candidates. Anything else in the store — a `.partial`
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

/// The checkouts that `store` has only the lock file of, by the path each would have, for
/// commits that no lock pins. A fetch that failed leaves one.
fn stray_tree_locks(store: &Path, pinned: &BTreeSet<String>) -> Vec<PathBuf> {
    let mut stray: Vec<PathBuf> = std::fs::read_dir(store)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let commit = name.to_str()?.strip_prefix('.')?.strip_suffix(".lock")?;
            (boot2deb_core::sources::is_full_sha(commit)
                && !pinned.contains(&commit.to_lowercase()))
            .then(|| store.join(commit))
        })
        .filter(|checkout| !checkout.exists())
        .collect();
    stray.sort();
    stray
}

/// What [`lock_checkouts`] found.
#[derive(Default)]
struct CheckoutLocks {
    /// The locks it took, each with its checkout and its file.
    held: Vec<(PathBuf, PathBuf, LockFile)>,
    /// The checkouts another run is using.
    busy: Vec<PathBuf>,
}

impl CheckoutLocks {
    /// Remove the lock file of every checkout that is gone, and release the locks. A lock
    /// file is removed only while this run has the lock, which is what lets a run that
    /// waits for it see that it has to open the file again.
    fn finish(self) -> Result<(), Box<dyn std::error::Error>> {
        for (checkout, file, _lock) in &self.held {
            if !checkout.exists() && file.exists() {
                std::fs::remove_file(file)
                    .map_err(|e| format!("failed to remove {}: {e}", file.display()))?;
            }
        }
        Ok(())
    }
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
        let file = tree_lock_path(store, commit);
        match LockFile::try_exclusive(&file)? {
            Some(lock) => locks.held.push((path.clone(), file, lock)),
            None => locks.busy.push(path.clone()),
        }
    }
    Ok(locks)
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
///
/// A target *contains* published trees rather than being one, so the `<target>.lock`
/// beside it is an unrelated path the caller never named, and stays. For a whole work dir
/// it is outside the stamped directory that the ownership guard checks.
fn remove(target: &Path, held: &mut Vec<Removal>) -> Result<(), Box<dyn std::error::Error>> {
    let mut whole = false;
    for removal in held.extract_if(.., |r| r.dir().starts_with(target)) {
        whole |= removal.dir() == target;
        removal.remove()?;
    }
    if !whole {
        boot2deb_engine::sandbox::reclaim_tree(target, PublicationLock::Keep)?;
    }
    Ok(())
}

/// Take every base root and the package cache out of use, for `--all-caches`.
///
/// # Errors
///
/// The first one another run is using. The cache is then left as it is.
fn claim_shared(root: &ConfigRoot) -> Result<Vec<Claim>, Box<dyn std::error::Error>> {
    let mut claims = Vec::new();
    for base in base_roots(&base_roots_dir(root))? {
        claims.push(base.claim()?.ok_or_else(|| in_use(&base.path()))?);
    }
    let packages = package_cache(root);
    claims.push(PackageCache::claim(&packages)?.ok_or_else(|| in_use(&packages))?);
    Ok(claims)
}

/// The refusal of `--all-caches` over `path`.
fn in_use(path: &Path) -> String {
    format!(
        "{} is in use by another run, so the cache was left alone; run this again when \
         that run ends",
        path.display()
    )
}

/// Remove the whole of the config root's cache, given the [`claim_shared`] of it.
///
/// The shared directories go through their claims and nothing else in them is touched. A
/// run that starts while this one is removing can already have set up a root of its own,
/// and the directory then stays for it.
fn remove_all_caches(
    root: &ConfigRoot,
    claims: Vec<Claim>,
    held: &mut Vec<Removal>,
) -> Result<(), Box<dyn std::error::Error>> {
    let cache = cache_dir(root);
    let bases = base_roots_dir(root);
    let packages = package_cache(root);
    let packages = packages.file_name().unwrap_or_default().as_encoded_bytes();
    let entries = std::fs::read_dir(&cache)?.collect::<Result<Vec<_>, _>>()?;
    for entry in entries {
        let shared =
            entry.path() == bases || entry.file_name().as_encoded_bytes().starts_with(packages);
        if !shared {
            remove(&entry.path(), held)?;
        }
    }
    for claim in claims {
        claim.remove()?;
    }
    for dir in [&bases, &cache] {
        match std::fs::remove_dir(dir) {
            Err(e)
                if !matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
                ) =>
            {
                return Err(e.into())
            }
            _ => {}
        }
    }
    Ok(())
}

/// What a run removes, and the locks that keep every other command out of it.
#[derive(Default)]
struct Sweep {
    /// Each path to remove, and the claim it is removed through if it is one that every
    /// run shares.
    targets: Vec<(PathBuf, Option<Claim>)>,
    /// The work dirs this run removes from, each locked against every other command until
    /// the run ends or the directory is gone.
    held: Vec<Removal>,
    /// The locks of the cached checkouts it removes. They are kept until the run ends, so
    /// no checkout is taken into use while it is removed.
    checkouts: CheckoutLocks,
    /// The claims of a run that removes the whole cache.
    shared: Option<Vec<Claim>>,
}

impl Sweep {
    /// Add what `args` selects of `recipe`'s work dir.
    fn add_work_dir(
        &mut self,
        root: &ConfigRoot,
        recipe: Option<&str>,
        args: &CleanArgs,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(recipe) = recipe else {
            return Err(
                "clean needs a RECIPE to say whose build scratch to remove; every \
                 selector but `--cache` sweeps a shared cache without one"
                    .into(),
            );
        };
        let point = args.features.point(recipe)?;
        let work_dir = WorkDir::of(root, &point.reference(), args.work.work_dir.clone());
        // Every work-dir target sits inside a path the caller may have chosen, so the
        // ownership stamp gates all of them. The root-scoped stores are exempt: their
        // paths come from `--root`, not from a caller-supplied directory name.
        check_work_dir_removable(&work_dir, args.force)?;
        if !args.dry_run {
            self.held.extend(lock_for_removal(&work_dir)?);
        }
        let target = if args.cache {
            work_dir.cache()
        } else {
            work_dir.to_path_buf()
        };
        self.targets.push((target, None));
        Ok(())
    }

    /// Add what `args` selects of the stores every recipe shares.
    ///
    /// Every key, name and commit is read before anything is removed: a lock that will not
    /// parse or resolve must abort the whole run, not leave it half-swept. How many locks
    /// were read is said before any removal, because it is the one input to the liveness
    /// rules the command cannot check for itself: a sweep run without the `--overlay` flags
    /// a build uses reads fewer locks and calls their entries dead.
    fn add_stores(
        &mut self,
        root: &ConfigRoot,
        args: &CleanArgs,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if (args.all_caches || args.kconfig) && !args.dry_run {
            for scratch in subdirectories(&kconfig_cache(root)) {
                self.held.extend(lock_for_removal(&scratch)?);
            }
        }
        if args.all_caches {
            self.targets.push((cache_dir(root), None));
        }
        let locks = if args.sandbox || args.artifacts || args.sources {
            read_locks(root)?
        } else {
            Vec::new()
        };
        if args.sandbox {
            self.add_unused_roots(root, &locks, args.dry_run)?;
        }
        if args.packages {
            let packages = package_cache(root);
            if args.dry_run || !packages.exists() {
                self.targets.push((packages, None));
            } else if let Some(claim) = PackageCache::claim(&packages)? {
                self.targets.push((packages, Some(claim)));
            } else {
                println!("  {} (in use by another run, kept)", packages.display());
            }
        }
        if args.artifacts {
            let live = live_artifacts(root, &locks)?;
            let entries = artstore::entries(&artifact_cache(root))?;
            let dead = dead_artifacts(&entries, &live);
            println!(
                "  {} of {} artifact entr{} reached by {} lock(s) across {} config root(s)",
                entries.len() - dead.len(),
                entries.len(),
                if entries.len() == 1 { "y" } else { "ies" },
                locks.len(),
                root.search_paths().len()
            );
            self.targets.extend(dead.into_iter().map(|dir| (dir, None)));
        }
        if args.kconfig {
            self.targets.push((kconfig_cache(root), None));
        }
        if args.sources {
            self.add_unpinned_checkouts(root, &locks, args.dry_run)?;
        }
        if args.all_caches && !args.dry_run && cache_dir(root).exists() {
            let mut checkouts = Vec::new();
            for store in [sources_cache(root), patches_cache(root)] {
                checkouts.extend(unpinned_checkouts(&store, &BTreeSet::new()));
            }
            self.checkouts = lock_checkouts(&checkouts)?;
            if let Some(busy) = self.checkouts.busy.first() {
                return Err(in_use(busy).into());
            }
            self.shared = Some(claim_shared(root)?);
        }
        Ok(())
    }

    /// Add every base root that no lock's build uses, except the ones another run has.
    fn add_unused_roots(
        &mut self,
        root: &ConfigRoot,
        locks: &[ReadLock],
        dry_run: bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let bases = base_roots_dir(root);
        let live = live_roots(root, locks)?;
        let all = base_roots(&bases)?.len();
        let unused = unused_base_roots(&bases, &live)?;
        println!(
            "  {} of {all} base root(s) used by {} lock(s) across {} config root(s)",
            all - unused.len(),
            locks.len(),
            root.search_paths().len()
        );
        for base in unused {
            let claim = if dry_run { None } else { base.claim()? };
            if claim.is_none() && !dry_run {
                println!("  {} (in use by another run, kept)", base.path().display());
                continue;
            }
            self.targets.push((base.path(), claim));
        }
        Ok(())
    }

    /// Add every cached checkout whose commit no lock pins, except the ones another run is
    /// reading or patching.
    fn add_unpinned_checkouts(
        &mut self,
        root: &ConfigRoot,
        locks: &[ReadLock],
        dry_run: bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let pinned = pinned_commits(locks);
        println!(
            "  {} commit(s) pinned by {} lock(s) across {} config root(s)",
            pinned.len(),
            locks.len(),
            root.search_paths().len()
        );
        let kept = with_submodules(&sources_cache(root), pinned)?;
        let stores = [sources_cache(root), patches_cache(root), blob_cache(root)];
        let mut dead: Vec<PathBuf> = stores
            .iter()
            .flat_map(|store| unpinned_checkouts(store, &kept))
            .collect();
        if !dry_run {
            let stray = stores.iter().flat_map(|s| stray_tree_locks(s, &kept));
            let candidates: Vec<PathBuf> = dead.iter().cloned().chain(stray).collect();
            self.checkouts = lock_checkouts(&candidates)?;
            for busy in self.checkouts.busy.iter().filter(|c| c.exists()) {
                println!("  {} (in use by another run, kept)", busy.display());
            }
            dead.retain(|checkout| !self.checkouts.busy.contains(checkout));
        }
        self.targets.extend(dead.into_iter().map(|dir| (dir, None)));
        Ok(())
    }

    /// Print each target and its size, and remove nothing.
    fn preview(&self) {
        for (target, _) in &self.targets {
            if target.exists() {
                let size = format_bytes(dir_size(target));
                println!("  would remove {} ({size})", target.display());
            } else {
                println!("  {} (absent)", target.display());
            }
        }
        println!("(dry run — nothing removed)");
    }

    /// Remove every target, printing each.
    ///
    /// No size is printed, since adding one up reads the metadata of every file, and that
    /// is as much work again as the removal. `--dry-run` is the preview that has them.
    fn remove_all(mut self, root: &ConfigRoot) -> Result<(), Box<dyn std::error::Error>> {
        let mut removed_any = false;
        for (target, claim) in self.targets {
            // A claim is also for what a killed bootstrap left, which has no tree.
            if !target.exists() && claim.is_none() {
                println!("  {} (absent)", target.display());
                continue;
            }
            match (claim, self.shared.take_if(|_| target == cache_dir(root))) {
                (Some(claim), _) => claim.remove().map_err(Into::into),
                (None, Some(claims)) => remove_all_caches(root, claims, &mut self.held),
                (None, None) => remove(&target, &mut self.held),
            }
            .map_err(|e| format!("failed to remove {}: {e}", target.display()))?;
            // The cache can have files in it that are another program's, or a new run's.
            let left = if target.exists() {
                ", except the files in it that this command does not own"
            } else {
                ""
            };
            println!("  removed {}{left}", target.display());
            removed_any = true;
        }
        self.checkouts.finish()?;
        if !removed_any {
            println!("nothing to remove");
        }
        Ok(())
    }
}

/// Run `clean [RECIPE]`.
pub(crate) fn run(
    root: &ConfigRoot,
    recipe: Option<&str>,
    args: CleanArgs,
) -> Result<(), Box<dyn std::error::Error>> {
    let root_scoped = args.sandbox
        || args.packages
        || args.artifacts
        || args.sources
        || args.kconfig
        || args.all_caches;
    // With no selector at all the target is the whole work dir, which is work-scoped.
    let work_scoped = args.cache || !root_scoped;
    // A shared store is swept for every recipe at once. An operator who names one expects
    // the sweep to stop at it, so the two together are refused rather than swept wider.
    let names_a_build =
        recipe.is_some() || args.work.work_dir.is_some() || !args.features.features.is_empty();
    if !work_scoped && names_a_build {
        return Err(
            "every selector but `--cache` sweeps a store every recipe shares, so a RECIPE, \
             --feature or --work-dir does not narrow it — leave it out, or add `--cache` to \
             clean that work dir too"
                .into(),
        );
    }
    let mut sweep = Sweep::default();
    if work_scoped {
        sweep.add_work_dir(root, recipe, &args)?;
    }
    if root_scoped {
        sweep.add_stores(root, &args)?;
    }
    if args.dry_run {
        sweep.preview();
        return Ok(());
    }
    sweep.remove_all(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::{FeatureArgs, WorkDirArg};
    use crate::testsupport::{editable_recipes, repo_root};
    use crate::workdir::mark_work_dir;
    use boot2deb_core::lock::SnapshotPin;
    use boot2deb_engine::sandbox::BaseRoot;
    use boot2deb_engine::testrepo::TestRepo;

    /// A stamped work dir with one overlay upper, as a build that was killed leaves it.
    fn stamped_work_dir() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        mark_work_dir(tmp.path()).unwrap();
        let layers = boot2deb_engine::sandbox::build_root_uppers(tmp.path());
        std::fs::create_dir_all(layers.join("ffmpeg/upper")).unwrap();
        // What an unprivileged overlay leaves beside the upper: a work area holding a
        // directory the kernel sets to mode `0`. It is owned by the caller and still
        // undeletable, because a recursive remove cannot descend into it.
        let work = layers.join("ffmpeg/.upper.work/work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::set_permissions(&work, std::os::unix::fs::PermissionsExt::from_mode(0o000))
            .unwrap();
        tmp
    }

    /// An invocation with no selector and no work dir.
    fn no_args() -> CleanArgs {
        CleanArgs {
            features: FeatureArgs::default(),
            work: WorkDirArg::default(),
            cache: false,
            sandbox: false,
            packages: false,
            artifacts: false,
            sources: false,
            kconfig: false,
            all_caches: false,
            dry_run: false,
            force: false,
        }
    }

    /// A work-dir-scoped invocation over `work_dir`.
    fn args(work_dir: &Path) -> CleanArgs {
        CleanArgs {
            work: WorkDirArg {
                work_dir: Some(work_dir.to_path_buf()),
            },
            ..no_args()
        }
    }

    /// A root-scoped invocation with one cache selector.
    fn cache_args(sources: bool, kconfig: bool, all_caches: bool) -> CleanArgs {
        CleanArgs {
            sources,
            kconfig,
            all_caches,
            ..no_args()
        }
    }

    /// Put a base root of `key` in place under `root`, without a bootstrap.
    fn stand_up(root: &ConfigRoot, key: &str, generation: &str) -> BaseRoot {
        let tree = base_roots_dir(root).join(format!("{key}-{generation}"));
        std::fs::create_dir_all(tree.join("usr")).unwrap();
        std::fs::write(tree.with_extension("pkgs"), "").unwrap();
        let mut roots = base_roots(&base_roots_dir(root)).unwrap();
        roots.retain(|r| r.path() == tree);
        roots.pop().expect("the name is a base root's")
    }

    /// A root is kept for either of two reasons: some lock's build uses it, or a run is
    /// using it now.
    #[test]
    fn sandbox_keeps_the_roots_the_locks_use_and_those_a_run_is_using() {
        let (_tmp, root) = editable_recipes();
        let live = live_roots(&root, &read_locks(&root).unwrap()).unwrap();
        let used = stand_up(&root, live.first().unwrap(), "000000000001");
        let dead = stand_up(&root, "build-arm64-forky-0123456789ab", "000000000001");
        let busy = stand_up(&root, "build-arm64-forky-0123456789ab", "000000000002");
        let _other_run = LockFile::shared(&busy.path().with_extension("use"), || {}).unwrap();
        let sandbox = |dry_run| CleanArgs {
            sandbox: true,
            dry_run,
            ..no_args()
        };

        run(&root, None, sandbox(true)).unwrap();
        assert!(dead.path().exists(), "a dry run removes nothing");
        run(&root, None, sandbox(false)).unwrap();
        assert!(used.path().exists(), "a lock's build uses it");
        assert!(busy.path().exists(), "another run uses it");
        assert!(!dead.path().exists());
        assert!(!dead.path().with_extension("pkgs").exists());
    }

    #[test]
    fn packages_removes_the_download_cache_unless_a_run_is_using_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = ConfigRoot::new(tmp.path());
        let dir = package_cache(&root);
        std::fs::create_dir_all(&dir).unwrap();
        let packages = || CleanArgs {
            packages: true,
            ..no_args()
        };
        let provisioner = PackageCache::open(&dir).unwrap();
        run(&root, None, packages()).unwrap();
        assert!(dir.exists());
        drop(provisioner);
        run(&root, None, packages()).unwrap();
        assert!(!dir.exists());
        // Nothing to remove is not an error, and leaves nothing behind.
        run(&root, None, packages()).unwrap();
        assert_eq!(std::fs::read_dir(cache_dir(&root)).unwrap().count(), 0);
    }

    #[test]
    fn all_caches_is_refused_while_a_run_uses_a_base_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = ConfigRoot::new(tmp.path());
        let base = stand_up(&root, "build-arm64-forky-0123456789ab", "000000000001");
        let artifacts = tmp.path().join("cache/artifacts/node");
        std::fs::create_dir_all(&artifacts).unwrap();
        let other = LockFile::shared(&base.path().with_extension("use"), || {}).unwrap();
        let err = run(&root, None, cache_args(false, false, true)).unwrap_err();
        assert!(err.to_string().contains("in use by another run"), "{err}");
        assert!(artifacts.exists() && base.path().exists());

        drop(other);
        run(&root, None, cache_args(false, false, true)).unwrap();
        assert!(!cache_dir(&root).exists());
    }

    /// A run that starts while the cache is being removed sets up a root of its own. That
    /// one is not removed with the others.
    #[test]
    fn all_caches_leaves_what_a_new_run_has_made() {
        let tmp = tempfile::tempdir().unwrap();
        let root = ConfigRoot::new(tmp.path());
        let old = stand_up(&root, "build-arm64-forky-0123456789ab", "000000000001");
        let claims = claim_shared(&root).unwrap();
        let new = stand_up(&root, "build-arm64-forky-0123456789ab", "000000000002");
        remove_all_caches(&root, claims, &mut Vec::new()).unwrap();
        assert!(!old.path().exists());
        assert!(new.path().exists());
    }

    #[test]
    fn clean_removes_the_mode_zero_overlay_work_area() {
        // The regression: `remove_dir_all` runs as the caller and stops at the mode-`0`
        // work directory, so `clean` failed with `Permission denied` on exactly the
        // builds that layer — which is every image build.
        let tmp = stamped_work_dir();
        let work_dir = tmp.path().to_path_buf();
        run(&repo_root(), Some("turing-rk1/forky"), args(&work_dir)).unwrap();
        assert!(!work_dir.exists(), "the whole work dir goes");
    }

    #[test]
    fn a_work_dir_scoped_clean_without_a_recipe_is_refused() {
        // The whole-tree default and the work-dir selector have nothing to address
        // without a recipe, so this is a usage error and not an empty sweep.
        let tmp = tempfile::tempdir().unwrap();
        let root = ConfigRoot::new(tmp.path());
        for cache in [false, true] {
            let err = run(&root, None, CleanArgs { cache, ..no_args() }).unwrap_err();
            assert!(err.to_string().contains("needs a RECIPE"), "{err}");
        }
    }

    #[test]
    fn a_target_leaves_the_lock_sibling_beside_it() {
        // A work dir and a part of it *hold* published rootfs trees rather than being one,
        // so `<target>.lock` is an unrelated path — plausibly someone else's file — that
        // the caller never named. For the whole-tree default it sits one level up from
        // the stamped directory the ownership guard checks, which is where a mistyped
        // `--work-dir` would land.
        for cache in [false, true] {
            let outer = tempfile::tempdir().unwrap();
            let work_dir = outer.path().join("work");
            mark_work_dir(&work_dir).unwrap();
            std::fs::create_dir_all(work_dir.join("cache/rootfs")).unwrap();
            let removed = if cache {
                work_dir.join("cache")
            } else {
                work_dir.clone()
            };
            let lock = removed.with_extension("lock");
            std::fs::write(&lock, "someone else's").unwrap();

            let args = CleanArgs {
                cache,
                ..args(&work_dir)
            };
            run(&repo_root(), Some("turing-rk1/forky"), args).unwrap();

            assert!(!removed.exists(), "the target itself goes either way");
            assert_eq!(std::fs::read(&lock).unwrap(), b"someone else's");
        }
    }

    #[test]
    fn a_shared_store_is_not_swept_for_one_recipe() {
        let tmp = tempfile::tempdir().unwrap();
        let root = ConfigRoot::new(tmp.path());
        let kept = kconfig_cache(&root).join("board");
        std::fs::create_dir_all(&kept).unwrap();
        for shared in [
            CleanArgs {
                kconfig: true,
                ..args(&tmp.path().join("w"))
            },
            CleanArgs {
                sandbox: true,
                ..no_args()
            },
        ] {
            let err = run(&root, Some("board/forky"), shared).unwrap_err();
            assert!(err.to_string().contains("every recipe shares"), "{err}");
        }
        assert!(kept.exists());
    }

    #[test]
    fn clean_refuses_a_work_dir_it_did_not_stamp() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("cache")).unwrap();
        let args = CleanArgs {
            cache: true,
            ..args(tmp.path())
        };
        let err = run(&repo_root(), Some("turing-rk1/forky"), args).unwrap_err();
        assert!(err.to_string().contains("not stamped"), "{err}");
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
            let tree = tmp.path().join("cache/sources").join(commit);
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
        let locks = read_locks(&root).unwrap();
        assert_eq!(locks.len(), root.lock_files().unwrap().len());
        let live = live_artifacts(&root, &locks).unwrap();
        // The RK1 recipe's kernel key is the one `why-rebuild` predicts for it.
        let recipe = "turing-rk1/forky";
        let point = BuildPoint::parse(recipe).unwrap();
        let pinned =
            PinnedBuild::load(&root, point, &Overrides::default(), Staleness::Enforce).unwrap();
        let predictor = Predictor::new(&root, &pinned).unwrap();
        let nodes = predictor
            .nodes(
                &predictor.env(None).unwrap(),
                &PredictOptions {
                    work_dir: &WorkDir::at("/nonexistent".into()),
                    userspace: &pinned.userspace(&[]).unwrap(),
                    patches_path: None,
                    artifact_store: None,
                },
            )
            .unwrap();
        let kernel = nodes.iter().find(|n| n.node == "kernel").unwrap();
        for key in &kernel.keys {
            assert!(live.contains(key), "{key:?} is reached by {recipe}");
        }
    }

    #[test]
    fn a_lock_whose_keys_cannot_be_computed_aborts_the_artifact_sweep() {
        // A lock with no recipe behind it resolves to nothing, so its build's keys are
        // unknown. Pruning anyway would delete what that build restores.
        let tmp = config_root_with_checkouts(&"a".repeat(40), &"b".repeat(40));
        let root = ConfigRoot::new(tmp.path());
        let err = live_artifacts(&root, &read_locks(&root).unwrap()).unwrap_err();
        assert!(
            err.to_string().contains("cannot compute the artifact keys"),
            "{err}"
        );
    }

    #[test]
    fn sources_prunes_the_unpinned_and_keeps_the_pinned() {
        let pinned = "a".repeat(40);
        let dead = "b".repeat(40);
        let tmp = config_root_with_checkouts(&pinned, &dead);
        let trees = tmp.path().join("cache/sources");
        // Not commit-addressed, so its liveness is not decidable by this rule: a
        // staging dir a hard-killed clone left, and a file an operator dropped in.
        std::fs::create_dir_all(trees.join(".abc123.9.0.partial/repo")).unwrap();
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
        assert!(trees.join(".abc123.9.0.partial").exists());
        assert!(trees.join("NOTES").exists());
    }

    /// No lock states the commit of a submodule, so the cached source that records it is
    /// what keeps it, and only while a lock pins that source.
    #[test]
    fn sources_keeps_the_submodules_of_a_pinned_source() {
        let sources = tempfile::tempdir().unwrap();
        let link = |byte: &str| byte.repeat(40);
        let cached = |submodule: &str| {
            let staging = sources.path().join("staging");
            let repo = TestRepo::init(&staging);
            let entry = format!("160000,{submodule},contrib/dtc");
            repo.git(&["update-index", "--add", "--cacheinfo", &entry]);
            repo.git(&["commit", "-qm", "source"]);
            let commit = repo.head();
            std::fs::rename(&staging, sources.path().join(&commit)).unwrap();
            commit
        };
        let (live, dead) = (cached(&link("c")), cached(&link("d")));
        for submodule in [link("c"), link("d")] {
            std::fs::create_dir(sources.path().join(submodule)).unwrap();
        }
        let pinned = BTreeSet::from([live, link("e")]);
        let kept = with_submodules(sources.path(), pinned).unwrap();
        let mut swept = [dead, link("d")].map(|commit| sources.path().join(commit));
        swept.sort();
        assert_eq!(unpinned_checkouts(sources.path(), &kept), swept);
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
    fn sources_counts_a_lock_in_any_root_and_at_either_depth() {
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
        let trees = tmp.path().join("cache/sources");
        std::fs::create_dir_all(trees.join(&toplevel_pin)).unwrap();

        let root =
            ConfigRoot::with_overlays(tmp.path().to_path_buf(), vec![overlay.path().to_path_buf()])
                .unwrap();
        run(&root, None, cache_args(true, false, false)).unwrap();

        assert!(trees.join(&overlay_pin).exists(), "pinned by the overlay");
        assert!(trees.join(&toplevel_pin).exists(), "pinned by a stray lock");
    }

    #[test]
    fn sources_reads_past_the_solved_package_manifests() {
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

        assert!(!tmp.path().join("cache/sources").join(&dead).exists());
        assert!(tmp.path().join("cache/sources").join(&pinned).exists());
    }

    #[test]
    fn sources_aborts_rather_than_sweep_on_an_unreadable_lock() {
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
            tmp.path().join("cache/sources").join(&dead).exists(),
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
        // The contrast that makes `--sources` worth having: liveness stops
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

    /// A cached checkout's lock file goes with it, and so does one whose checkout a failed
    /// fetch never made. The pinned checkout keeps its own.
    #[test]
    fn sources_removes_the_lock_files_of_the_checkouts_that_are_gone() {
        let [pinned, dead, stray] = ["a", "b", "c"].map(|c| c.repeat(40));
        let tmp = config_root_with_checkouts(&pinned, &dead);
        let store = tmp.path().join("cache/sources");
        let lock_of = |commit: &str| tree_lock_path(&store, commit);
        for commit in [&pinned, &dead, &stray] {
            std::fs::write(lock_of(commit), "").unwrap();
        }
        run(
            &ConfigRoot::new(tmp.path()),
            None,
            cache_args(true, false, false),
        )
        .unwrap();
        assert!(lock_of(&pinned).exists());
        assert!(!lock_of(&dead).exists());
        assert!(!lock_of(&stray).exists());
    }

    /// A build can ask for any snapshot mode its lock has a capture for, and each one has
    /// keys of its own. All of them are live.
    #[test]
    fn the_live_artifact_set_has_the_keys_of_every_snapshot_mode() {
        let root = repo_root();
        let mut locks = read_locks(&root).unwrap();
        locks.retain(|l| l.reference == "turing-rk1/forky");
        let [captured] = locks.as_mut_slice() else {
            panic!("one lock of the recipe");
        };
        captured.lock.snapshot = Some(SnapshotPin {
            timestamp: "20261228T000000Z".into(),
            mode: SnapshotMode::Fallback,
        });
        let captured = &locks[0];
        let live = live_artifacts(&root, &locks).unwrap();
        let pinned = captured.pinned(&root, Staleness::Enforce).unwrap();
        let predictor = Predictor::new(&root, &pinned).unwrap();
        let mut kernels = BTreeSet::new();
        for mode in [SnapshotMode::Off, SnapshotMode::Fallback, SnapshotMode::Pin] {
            let nodes = predictor
                .nodes(
                    &predictor.env(Some(mode)).unwrap(),
                    &PredictOptions {
                        work_dir: &WorkDir::at("/nonexistent".into()),
                        userspace: &pinned.userspace(&[]).unwrap(),
                        patches_path: None,
                        artifact_store: None,
                    },
                )
                .unwrap();
            let kernel = nodes.into_iter().find(|n| n.node == "kernel").unwrap();
            for key in kernel.keys {
                assert!(live.contains(&key), "{mode:?}: {key:?}");
                kernels.insert(key);
            }
        }
        assert!(kernels.len() > 1, "the mode is part of a key");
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
}
