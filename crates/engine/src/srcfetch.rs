//! The commit-addressed source cache, and the trees made from it.
//!
//! A cache root has one directory per commit, `<root>/<commit>`, which is a git
//! repository containing that commit. Each commit is fetched from its upstream once per
//! machine and read by every recipe and every command that needs it:
//!
//! - A build copies the commit into the tree it compiles in (`place_tree`).
//!   [`prefetch`] fetches what a build is going to need at once, before the first stage.
//! - A verify gate patches the cached tree itself and resets it ([`ensure_tree`]).
//! - The `patches` repository has a cache root of its own, whose trees are only read
//!   ([`fetch_series`]).
//!
//! An entry has files checked out only once a gate has asked for its tree. A build copies
//! commits, so an entry that only builds use stays the size of its history.
//!
//! An entry is filled beside its name and renamed into place, so one that exists is
//! complete. Every reader has a shared lock on it and every writer an exclusive one
//! ([`tree_lock_path`]).

use crate::build::remove_tree;
use crate::error::EngineError;
use crate::event::{Event, EventSink, Step};
use crate::git::{self, PinnedTree, Reach};
use crate::lockfile::LockFile;
use crate::publish::Staged;
use boot2deb_core::hex::short;
use boot2deb_core::sources::normalize_ref;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// A checkout in a commit-addressed cache, and the lock that keeps it as it is.
///
/// Every recipe on one commit shares its cached tree. The gates patch a source tree and
/// reset it, and a patches checkout can be replaced when it is found damaged. A command
/// therefore keeps this value for as long as it reads or changes the tree. The tree is
/// free to other commands once it is dropped.
///
/// The lock file is [`tree_lock_path`], beside the tree rather than in it. The tree is a
/// git checkout that has to stay clean, and it can be deleted and fetched again.
#[derive(Debug)]
#[must_use = "another run can change the tree as soon as this is dropped"]
pub struct CachedTree {
    path: PathBuf,
    _lock: LockFile,
}

impl CachedTree {
    /// The checkout's directory.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// The lock file of the cached tree for `commit` under `cache_root`: `.<commit>.lock`.
pub fn tree_lock_path(cache_root: &Path, commit: &str) -> PathBuf {
    cache_root.join(format!(".{commit}.lock"))
}

/// One entry of a cache: the source, the commits it accepts, and where it is.
struct Entry<'a> {
    pin: &'a PinnedTree<'a>,
    reach: Reach,
    cache_root: &'a Path,
    /// The commit in the lowercase form git prints, which names the entry.
    commit: String,
    dir: PathBuf,
}

impl<'a> Entry<'a> {
    fn new(pin: &'a PinnedTree<'a>, reach: Reach, cache_root: &'a Path) -> Self {
        let commit = normalize_ref(pin.commit);
        Entry {
            pin,
            reach,
            cache_root,
            dir: cache_root.join(&commit),
            commit,
        }
    }

    fn lock(&self, exclusive: bool, step: &Step) -> Result<LockFile, EngineError> {
        let path = tree_lock_path(self.cache_root, &self.commit);
        let waiting = || {
            step.log(format!(
                "{}: waiting for another run to finish with the checkout at {}",
                self.pin.what,
                short(&self.commit)
            ))
        };
        if exclusive {
            LockFile::exclusive(&path, waiting)
        } else {
            LockFile::shared(&path, waiting)
        }
    }

    /// Fetch the entry from its upstream, replacing one that is there. The caller has
    /// the exclusive lock.
    fn fetch(&self, step: &Step) -> Result<(), EngineError> {
        // A hard-killed fetch leaves its staging directory. The cache is durable, so
        // leftovers would otherwise accrue.
        crate::gc::sweep_stale_temps(self.cache_root);
        // Fetched beside the entry and renamed, so an entry is only ever complete. A
        // damaged one goes only once its replacement is there.
        let staged = Staged::beside(&self.dir);
        let PinnedTree { what, url, .. } = self.pin;
        step.log(format!(
            "{what}: fetching {} from {url}",
            short(&self.commit)
        ));
        git::clone_commit(staged.path(), self.pin, self.reach, step)?;
        staged.publish_dir()
    }

    /// The entry as a repository that contains the commit, under a shared lock. Its files
    /// can be absent or patched. `replace` fetches it even when it is there.
    fn repository(&self, replace: bool, step: &Step) -> Result<CachedTree, EngineError> {
        let mut lock = self.lock(false, step)?;
        if replace || !has_commit(&self.dir, &self.commit) {
            drop(lock);
            let exclusive = self.lock(true, step)?;
            // Asked again: another run can have filled the entry while this one waited.
            if replace || !has_commit(&self.dir, &self.commit) {
                self.fetch(step)?;
            }
            drop(exclusive);
            lock = self.lock(false, step)?;
        }
        Ok(CachedTree {
            path: self.dir.clone(),
            _lock: lock,
        })
    }

    /// The entry as a clean checkout of the commit, under the exclusive lock.
    fn tree(&self, step: &Step) -> Result<CachedTree, EngineError> {
        let lock = self.lock(true, step)?;
        let what = self.pin.what;
        let mut complete = false;
        if has_commit(&self.dir, &self.commit) {
            step.log(format!(
                "{what}: reusing the cached checkout at {}",
                short(&self.commit)
            ));
            complete = match restore(&self.dir, &self.commit) {
                Ok(()) => true,
                // Without git nothing is known about the tree, and nothing could be
                // fetched.
                Err(e @ EngineError::CommandSpawn { .. }) => return Err(e),
                Err(e) => {
                    step.log(format!("{what}: the cached checkout is damaged: {e}"));
                    false
                }
            };
        }
        if !complete {
            self.fetch(step)?;
            git::reset_hard(&self.dir, &self.commit)?;
        }
        Ok(CachedTree {
            path: self.dir.clone(),
            _lock: lock,
        })
    }
}

/// Whether `dir` is a repository of its own with `commit` in it. A stage can then reset it
/// to that commit without a fetch. The `.git` is looked for first, since git would
/// otherwise answer for whichever repository encloses `dir`.
pub fn has_commit(dir: &Path, commit: &str) -> bool {
    dir.join(".git").exists() && git::has_commit(dir, &normalize_ref(commit))
}

/// The commits that the cached source at `commit` records for its submodules, or none when
/// `cache_root` has no such source.
///
/// A stage fetches a submodule at the commit its parent's tree records, so no lock pins it
/// (Trusted Firmware-A's `contrib/dtc`). A sweep of the cache keeps these beside each
/// source it keeps.
///
/// # Errors
///
/// A git error when the cached source cannot be read.
pub fn submodule_commits(cache_root: &Path, commit: &str) -> Result<Vec<String>, EngineError> {
    let commit = normalize_ref(commit);
    let source = cache_root.join(&commit);
    if !has_commit(&source, &commit) {
        return Ok(Vec::new());
    }
    git::gitlinks(&source, &commit)
}

/// Bring the repository at `tree` to `commit` with exactly that commit's files,
/// whatever was left in it: an interrupted `git am`, applied patches, a build's output
/// and other untracked files, or no files at all.
///
/// Nothing in such a tree is worth keeping: its whole content is an upstream commit, or
/// was generated from one. An operator's own checkout is the opposite, and
/// [`crate::patches::verify_tree`] refuses to touch one that is dirty.
///
/// # Errors
///
/// [`EngineError::DirtyCheckout`] when the tree is still not clean afterwards, and what
/// git reports for a repository it cannot read. The caller fetches the tree again.
fn restore(tree: &Path, commit: &str) -> Result<(), EngineError> {
    // Without an index no file has been checked out, and git would list every one of them
    // as deleted to say so.
    let checked_out = tree.join(".git/index").exists();
    if !(checked_out && is_checkout_at(tree, commit)?) {
        // The abort's own result also says "false" when there was nothing to abort, so
        // the check below is the verdict.
        git::am_abort(tree);
        git::reset_hard(tree, commit)?;
    }
    // Git calls a tree clean with files in it that the project ignores, and a build would
    // read them.
    git::clean_untracked(tree)?;
    if is_checkout_at(tree, commit)? {
        Ok(())
    } else {
        Err(EngineError::DirtyCheckout {
            repo: tree.display().to_string(),
        })
    }
}

/// Whether `dir` is a clean checkout with its `HEAD` at `commit`.
fn is_checkout_at(dir: &Path, commit: &str) -> Result<bool, EngineError> {
    Ok(git::rev_parse_head(dir)? == commit && git::is_clean(dir)?)
}

/// The cached tree of `pin` under `cache_root`, clean at the pinned commit and the
/// caller's alone until it drops the [`CachedTree`].
///
/// The lock is exclusive because a gate patches the tree and resets it. It is taken
/// before the cache is looked at. Of two runs that both need a new commit, one fetches it
/// and the other finds it there. An entry that is there touches no network.
///
/// The tree is *restored* to that state, not assumed to be in it. A run killed in a `git
/// am` leaves applied commits and a `.git/rebase-apply` behind, in a tree that every
/// recipe on this commit shares. An entry git cannot restore is fetched again.
///
/// One process must not ask for a commit it already has the tree of: it would wait for
/// itself.
///
/// # Errors
///
/// [`EngineError::CommitUnreachable`] when the repository does not have the commit, and a
/// git or I/O error otherwise.
pub fn ensure_tree(
    pin: &PinnedTree,
    cache_root: &Path,
    step: &Step,
) -> Result<CachedTree, EngineError> {
    Entry::new(pin, Reach::Served, cache_root).tree(step)
}

/// The `patches` repository at `commit`, checked out under `cache_root` from `url`.
///
/// Builds only read it, so any number of them can have the returned [`CachedTree`] at
/// once. It is a detached checkout, clean at the pinned commit, which is what the pin
/// check of a build expects of a local checkout too.
///
/// The commit has to be on a branch. A repository can drop any other commit at any time,
/// so a pin on one fails here rather than on a later day. The whole history is therefore
/// fetched, which for this repository is small.
///
/// # Errors
///
/// [`EngineError::PatchesFetch`] when the commit cannot be fetched, with its URL. Patches
/// are never skipped, so the operator retries or passes a checkout with `--patches-path`.
pub fn fetch_series(
    url: &str,
    commit: &str,
    cache_root: &Path,
    step: &Step,
) -> Result<CachedTree, EngineError> {
    git::reject_optionlike("patches-url", url)?;
    let pin = PinnedTree {
        what: "patches",
        url,
        reference: commit,
        commit,
    };
    let entry = Entry::new(&pin, Reach::Branch, cache_root);
    let failed = |e: EngineError| match e {
        e @ EngineError::CommandSpawn { .. } => e,
        e => EngineError::PatchesFetch {
            url: url.to_string(),
            commit: commit.to_string(),
            detail: e.to_string(),
        },
    };
    let ready = || {
        has_commit(&entry.dir, &entry.commit)
            && matches!(is_checkout_at(&entry.dir, &entry.commit), Ok(true))
    };
    let mut lock = entry.lock(false, step)?;
    if !ready() {
        drop(lock);
        drop(entry.tree(step).map_err(failed)?);
        lock = entry.lock(false, step)?;
        if !ready() {
            return Err(failed(EngineError::DirtyCheckout {
                repo: entry.dir.display().to_string(),
            }));
        }
    }
    step.log(format!(
        "patches: using the checkout at {}",
        short(&entry.commit)
    ));
    Ok(CachedTree {
        path: entry.dir.clone(),
        _lock: lock,
    })
}

/// Fetch every source of `pins` that `cache_root` lacks, all of them at once.
///
/// A build's stages run one after another, and each waits for its own source. The fetches
/// depend on nothing, so a build that knows what it is going to compile runs them first.
/// The stages then copy from the cache (`place_tree`). A source two pins share is
/// fetched once, and a local checkout not at all, since a stage reads it directly. With
/// nothing to fetch, `sink` gets no step.
///
/// Pass only the sources of nodes that are going to compile, less those whose work tree
/// already [has the commit](has_commit). A node the artifact store restores needs none.
///
/// # Errors
///
/// The first failure, in the order of `pins`, once every fetch has ended. What the others
/// fetched stays in the cache.
pub fn prefetch(
    pins: &[PinnedTree],
    cache_root: &Path,
    sink: &dyn EventSink,
) -> Result<(), EngineError> {
    let mut seen = BTreeSet::new();
    let missing: Vec<&PinnedTree> = pins
        .iter()
        .filter(|pin| {
            let commit = normalize_ref(pin.commit);
            !is_local(pin.url)
                && !has_commit(&cache_root.join(&commit), &commit)
                && seen.insert(commit)
        })
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let step = Step::start(sink, "fetch");
    let (tx, events) = std::sync::mpsc::channel::<Event>();
    std::thread::scope(|scope| {
        let fetches: Vec<_> = missing
            .into_iter()
            .map(|pin| {
                let tx = tx.clone();
                scope.spawn(move || {
                    let sink = move |e: Event| {
                        let _ = tx.send(e);
                    };
                    let step = Step::start(&sink, "fetch");
                    Entry::new(pin, Reach::Served, cache_root)
                        .repository(false, &step)
                        .map(drop)
                })
            })
            .collect();
        drop(tx);
        // A sink is not shared between threads, so the messages come through this one.
        for event in events {
            if let Event::Log {
                stream,
                origin,
                line,
                ..
            } = event
            {
                step.emit(stream, origin, line);
            }
        }
        // The scope waits for every fetch, the ones after a failed one included.
        fetches.into_iter().try_for_each(|fetch| {
            fetch
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        })
    })?;
    step.finish();
    Ok(())
}

/// Whether `url` is a local path, such as the checkout a `--kernel-src` names.
fn is_local(url: &str) -> bool {
    Path::new(url).exists()
}

/// Make `dir` a clean checkout of `pin.commit`, for a stage to patch and compile in.
///
/// A tree already there that has the commit is reset to it, which takes seconds where a
/// new one of a kernel takes a minute. This is the ordinary case after a change to a
/// patch series, which leaves the base commit where it was. Any other `dir` is replaced
/// from `cache_root`, which is filled first when it lacks the commit. A local source is
/// read directly, as is every source when there is no cache.
///
/// Whatever is in `dir` goes. A stage therefore calls this inside
/// [`reuse_or_refresh_tree`](crate::build), after the stamp that described the old tree
/// has been removed. A failure leaves `dir` as far as it came, and that function removes
/// it.
///
/// # Errors
///
/// [`EngineError::CommitUnreachable`] when the repository does not have the commit, and a
/// git or I/O error otherwise.
pub(crate) fn place_tree(
    pin: &PinnedTree,
    cache_root: Option<&Path>,
    dir: &Path,
    step: &Step,
) -> Result<(), EngineError> {
    let what = pin.what;
    let commit = normalize_ref(pin.commit);
    if has_commit(dir, &commit) {
        match restore(dir, &commit) {
            Ok(()) => {
                step.log(format!("{what}: reset the tree to {}", short(&commit)));
                return Ok(());
            }
            Err(e @ EngineError::CommandSpawn { .. }) => return Err(e),
            Err(e) => step.log(format!(
                "{what}: the tree cannot be reset ({e}), replacing it"
            )),
        }
    }
    remove_tree(dir)?;
    match cache_root {
        Some(cache_root) if !is_local(pin.url) => {
            let entry = Entry::new(pin, Reach::Served, cache_root);
            let copy = |cached: CachedTree| {
                step.log(format!(
                    "{what}: copying {} from the source cache",
                    short(&commit)
                ));
                let source = cached.path().display().to_string();
                let local = PinnedTree {
                    url: &source,
                    reference: &commit,
                    commit: &commit,
                    ..*pin
                };
                git::clone_commit(dir, &local, Reach::Served, step)
            };
            match copy(entry.repository(false, step)?) {
                Ok(()) => {}
                Err(e @ EngineError::CommandSpawn { .. }) => return Err(e),
                Err(e) => {
                    step.log(format!("{what}: the cached source is damaged: {e}"));
                    remove_tree(dir)?;
                    copy(entry.repository(true, step)?)?;
                }
            }
        }
        _ => git::clone_commit(dir, pin, Reach::Served, step)?,
    }
    git::reset_hard(dir, &commit)
}

/// Prepare a cached kernel tree for the config gate. It is reset to the locked
/// `base_commit`, clearing patches a prior run left and aborting any interrupted
/// `git am`. The series' kernel `series` is then applied in place, leaving it patched
/// for `verify-config`'s out-of-tree kconfig run. Returns the number of patches
/// applied.
///
/// The cache tree is shared with `verify-patches` (which needs a clean base), so the
/// caller restores it with [`restore_tree`] once kconfig has run. `target` labels the
/// tree in apply messages.
pub fn apply_kernel_series(
    tree: &Path,
    base_commit: &str,
    patches_root: &Path,
    series: &[&str],
    target: &str,
) -> Result<usize, EngineError> {
    // Clear any leftover in-progress `am` and reset to a clean base, so an apply onto
    // a tree a prior (crashed) run left patched or mid-am starts from the pin.
    git::am_abort(tree);
    git::reset_hard(tree, base_commit)?;
    crate::patches::apply_tree(patches_root, series, tree, "kernel", target)
}

/// Restore a shared cache tree to its clean `base_commit` after the config gate. The
/// next `verify-patches` reuse then sees a clean base rather than a patched tree.
pub fn restore_tree(tree: &Path, base_commit: &str) -> Result<(), EngineError> {
    git::reset_hard(tree, base_commit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testrepo::{git, TestRepo};
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::sync::Mutex;

    /// An upstream with a tagged first commit and a later one, and a cache beside it.
    struct Fixture {
        tmp: tempfile::TempDir,
        origin: TestRepo,
        url: String,
        first: String,
        lines: Mutex<Vec<String>>,
    }

    impl Fixture {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let origin = TestRepo::init(&tmp.path().join("origin"));
            origin.serve_any_commit();
            origin.write("Makefile", "all:\n");
            origin.write("kernel/0001-a.patch", "one\n");
            let first = origin.commit("first");
            origin.git(&["tag", "v1.0"]);
            origin.write("kernel/0002-b.patch", "two\n");
            origin.commit("second");
            let url = origin.url();
            Fixture {
                tmp,
                origin,
                url,
                first,
                lines: Mutex::default(),
            }
        }

        fn cache(&self) -> PathBuf {
            self.tmp.path().join("cache")
        }

        fn work(&self) -> PathBuf {
            self.tmp.path().join("work/tree")
        }

        fn pin(&self) -> PinnedTree<'_> {
            PinnedTree {
                what: "kernel",
                url: &self.url,
                reference: "v1.0",
                commit: &self.first,
            }
        }

        /// Run `f` with a step whose messages are kept for [`fetches`](Self::fetches).
        fn with<T>(&self, f: impl FnOnce(&Step) -> T) -> T {
            let sink = |e: Event| {
                if let Event::Log { line, .. } = e {
                    self.lines.lock().unwrap().push(line);
                }
            };
            f(&Step::start(&sink, "test"))
        }

        /// How often a source was fetched from its upstream since the last call.
        fn fetches(&self) -> usize {
            let lines = std::mem::take(&mut *self.lines.lock().unwrap());
            lines.iter().filter(|l| l.contains(": fetching ")).count()
        }

        fn ensure(&self) -> Result<CachedTree, EngineError> {
            self.with(|step| ensure_tree(&self.pin(), &self.cache(), step))
        }

        fn series(&self) -> Result<CachedTree, EngineError> {
            self.with(|step| fetch_series(&self.url, &self.first, &self.cache(), step))
        }

        fn place(&self) -> Result<(), EngineError> {
            self.with(|step| place_tree(&self.pin(), Some(&self.cache()), &self.work(), step))
        }

        fn drop_origin(&self) {
            std::fs::remove_dir_all(self.origin.path()).unwrap();
        }

        /// Assert that `tree` is the first commit and nothing else.
        fn assert_first(&self, tree: &Path) {
            assert_eq!(git(tree, &["rev-parse", "HEAD"]), self.first);
            assert_eq!(git(tree, &["status", "--porcelain", "--ignored"]), "");
            assert!(tree.join("kernel/0001-a.patch").exists());
            assert!(!tree.join("kernel/0002-b.patch").exists());
            assert!(git::is_clean(tree).unwrap());
        }

        /// Leave `tree` as a killed `git am` does: a commit applied, state behind it,
        /// and an ignored file and an untracked one.
        fn wedge(&self, tree: &Path) {
            std::fs::write(tree.join("Makefile"), "patched\n").unwrap();
            git(tree, &["commit", "-qam", "half-applied patch"]);
            std::fs::create_dir_all(tree.join(".git/rebase-apply")).unwrap();
            std::fs::write(tree.join(".git/rebase-apply/next"), "3\n").unwrap();
            std::fs::write(tree.join(".git/info/exclude"), "*.o\n").unwrap();
            std::fs::write(tree.join("stale.o"), "object").unwrap();
            std::fs::write(tree.join("leftover"), "x").unwrap();
        }
    }

    #[test]
    fn a_tree_is_a_clean_checkout_named_by_its_commit_and_fetched_once() {
        let f = Fixture::new();
        let tree = f.ensure().unwrap();
        assert_eq!(tree.path(), f.cache().join(&f.first));
        f.assert_first(tree.path());
        drop(tree);
        assert_eq!(f.fetches(), 1);

        // Git calls a checkout with an ignored file clean.
        let entry = f.cache().join(&f.first);
        std::fs::write(entry.join(".git/info/exclude"), "*.o\n").unwrap();
        std::fs::write(entry.join("stale.o"), "object").unwrap();
        f.drop_origin();
        // An upper-case pin is the same commit, and the same entry.
        let upper = f.first.to_uppercase();
        let pin = PinnedTree {
            commit: &upper,
            ..f.pin()
        };
        let again = f.with(|step| ensure_tree(&pin, &f.cache(), step)).unwrap();
        assert_eq!(again.path(), entry);
        f.assert_first(&entry);
        assert_eq!(f.fetches(), 0);
    }

    #[test]
    fn a_tree_belongs_to_one_run_and_the_second_first_fetch_finds_it_there() {
        let f = Fixture::new();
        let using = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let tree = f.ensure().expect("every run gets the tree");
                    assert_eq!(using.fetch_add(1, SeqCst), 0, "two runs have one tree");
                    // A series left applied while this run has it is this run's alone.
                    std::fs::write(tree.path().join("Makefile"), "patched\n").unwrap();
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    restore_tree(tree.path(), &f.first).unwrap();
                    using.fetch_sub(1, SeqCst);
                });
            }
        });
        assert_eq!(f.fetches(), 1);
    }

    #[test]
    fn a_cached_directory_that_is_no_checkout_is_fetched_again() {
        // The enclosing repository stands in for the config tree the cache is in.
        let f = Fixture::new();
        let cache = f.origin.path().join("cache");
        std::fs::create_dir_all(cache.join(&f.first)).unwrap();
        f.origin.write("Makefile", "an operator's edit\n");
        let tree = f.with(|step| ensure_tree(&f.pin(), &cache, step)).unwrap();
        f.assert_first(tree.path());
        assert!(tree.path().join(".git").exists());
        let kept = std::fs::read_to_string(f.origin.path().join("Makefile")).unwrap();
        assert_eq!(kept, "an operator's edit\n");
    }

    /// The cache is shared by every recipe on a commit, so one killed gate must not
    /// break each later one.
    #[test]
    fn a_cached_tree_that_an_interrupted_run_left_is_restored_in_place() {
        let f = Fixture::new();
        let tree = f.ensure().unwrap().path().to_path_buf();
        f.wedge(&tree);
        f.drop_origin();
        assert_eq!(f.ensure().unwrap().path(), tree);
        f.assert_first(&tree);
    }

    #[test]
    fn apply_then_restore_leaves_a_clean_base() {
        let f = Fixture::new();
        let patches = f.tmp.path().join("patches");
        f.origin.git(&["checkout", "-q", "v1.0"]);
        f.origin.write("Makefile", "all:\n\techo hi\n");
        f.origin.commit("change");
        let patch = f.origin.format_patch(&patches.join("k"));
        let tree = f.ensure().unwrap();
        let tree = tree.path();
        let series = format!("k/{patch}");
        let applied = apply_kernel_series(tree, &f.first, &patches, &[&series], "test @ v1.0");
        assert_eq!(applied.unwrap(), 1);
        assert_ne!(git(tree, &["rev-parse", "HEAD"]), f.first);
        restore_tree(tree, &f.first).unwrap();
        f.assert_first(tree);
    }

    #[test]
    fn the_patches_are_read_by_any_number_of_builds_without_the_network() {
        let f = Fixture::new();
        let a = f.series().unwrap();
        f.assert_first(a.path());
        f.drop_origin();
        // Both are readers, so the second does not wait for the first.
        let b = f.series().unwrap();
        assert_eq!(a.path(), b.path());
    }

    #[test]
    fn a_damaged_patches_checkout_is_repaired_and_kept_when_it_cannot_be() {
        let f = Fixture::new();
        let entry = f.cache().join(&f.first);
        let patch = entry.join("kernel/0001-a.patch");
        drop(f.series().unwrap());

        std::fs::write(&patch, "edited\n").unwrap();
        drop(f.series().unwrap());
        assert_eq!(std::fs::read_to_string(&patch).unwrap(), "one\n");
        assert_eq!(f.fetches(), 1, "an edit is undone from the checkout itself");
        std::fs::remove_dir_all(entry.join(".git")).unwrap();
        drop(f.series().unwrap());
        f.assert_first(&entry);
        std::fs::remove_dir_all(&entry).unwrap();
        std::fs::create_dir(&entry).unwrap();
        drop(f.series().unwrap());
        assert!(patch.exists());

        // With no remote to fetch it from, the damaged entry is reported and left alone.
        std::fs::remove_dir_all(entry.join(".git")).unwrap();
        f.drop_origin();
        let failed = f.series().unwrap_err();
        assert!(
            matches!(failed, EngineError::PatchesFetch { .. }),
            "{failed}"
        );
        assert!(patch.exists());
    }

    #[test]
    fn concurrent_first_fetches_of_the_patches_all_succeed() {
        let f = Fixture::new();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let tree = f.series().expect("every run gets the checkout");
                    assert!(tree.path().join("kernel/0001-a.patch").exists());
                });
            }
        });
        assert_eq!(f.fetches(), 1);
    }

    #[test]
    fn a_patches_pin_no_branch_leads_to_is_refused_though_the_server_has_it() {
        let f = Fixture::new();
        f.origin.git(&["checkout", "-q", "--detach"]);
        let dangling = f.origin.commit("on no branch");
        let failed = f
            .with(|step| fetch_series(&f.url, &dangling, &f.cache(), step))
            .unwrap_err();
        assert!(
            matches!(failed, EngineError::PatchesFetch { .. }),
            "{failed}"
        );
        assert!(!f.cache().join(&dangling).exists());
    }

    #[test]
    fn an_option_like_patches_url_is_rejected() {
        let f = Fixture::new();
        let url = "--upload-pack=touch /tmp/pwn";
        let failed = f
            .with(|step| fetch_series(url, &f.first, &f.cache(), step))
            .unwrap_err();
        assert!(matches!(failed, EngineError::UnsafeGitArgument { .. }));
    }

    #[test]
    fn a_work_tree_is_copied_from_the_cache_and_records_no_remote() {
        let f = Fixture::new();
        f.place().unwrap();
        f.assert_first(&f.work());
        assert_eq!(git(&f.work(), &["remote"]), "");
        assert_eq!(f.fetches(), 1);
        // Neither the next recipe nor the gate fetches the commit again.
        f.drop_origin();
        std::fs::remove_dir_all(f.work()).unwrap();
        f.place().unwrap();
        f.assert_first(&f.work());
        f.assert_first(f.ensure().unwrap().path());
        assert_eq!(f.fetches(), 0);
    }

    /// The tree a stage finds stale has the patches of the old series, or half of them,
    /// and a build's output. Its base commit is what the new series applies to.
    #[test]
    fn a_work_tree_that_has_the_commit_is_reset_in_place() {
        let f = Fixture::new();
        f.place().unwrap();
        f.wedge(&f.work());
        // With neither upstream nor cache, only the tree itself can be the source.
        f.drop_origin();
        std::fs::remove_dir_all(f.cache()).unwrap();
        f.place().unwrap();
        f.assert_first(&f.work());
    }

    #[test]
    fn a_work_tree_of_another_commit_or_of_no_repository_is_replaced() {
        let f = Fixture::new();
        let other = TestRepo::init(&f.work());
        other.write("other", "x");
        other.commit("another project");
        f.place().unwrap();
        f.assert_first(&f.work());
        assert!(!f.work().join("other").exists());

        std::fs::remove_dir_all(f.work().join(".git")).unwrap();
        f.place().unwrap();
        f.assert_first(&f.work());
    }

    #[test]
    fn a_cached_source_that_lost_its_objects_is_fetched_again() {
        let f = Fixture::new();
        f.place().unwrap();
        assert_eq!(f.fetches(), 1);
        std::fs::remove_dir_all(f.work()).unwrap();
        // The commit is still there. What it consists of is not.
        let entry = f.cache().join(&f.first);
        damage(&entry, &f.first);
        assert!(has_commit(&entry, &f.first));
        f.place().unwrap();
        f.assert_first(&f.work());
        assert_eq!(f.fetches(), 1);
    }

    /// Reduce the repository at `entry` to the object of `commit` alone.
    fn damage(entry: &Path, commit: &str) {
        let object = git(entry, &["cat-file", "commit", commit]) + "\n";
        std::fs::remove_dir_all(entry.join(".git/objects")).unwrap();
        std::fs::create_dir_all(entry.join(".git/objects/pack")).unwrap();
        let file = entry.join("commit-object");
        std::fs::write(&file, object).unwrap();
        let written = git(
            entry,
            &[
                "hash-object",
                "-w",
                "-t",
                "commit",
                "--literally",
                "commit-object",
            ],
        );
        assert_eq!(written, commit);
    }

    #[test]
    fn a_local_source_is_read_directly() {
        let f = Fixture::new();
        let pin = PinnedTree {
            url: f.origin.local_source(),
            ..f.pin()
        };
        prefetch(&[pin], &f.cache(), &|_: Event| {}).unwrap();
        f.with(|step| place_tree(&pin, Some(&f.cache()), &f.work(), step))
            .unwrap();
        f.assert_first(&f.work());
        assert!(!f.cache().exists());
    }

    #[test]
    fn a_prefetch_fills_the_cache_once_per_commit_and_reports_the_first_failure() {
        let f = Fixture::new();
        let tip = f.origin.head();
        let absent = "0".repeat(40);
        let at = |commit| PinnedTree { commit, ..f.pin() };
        let events = AtomicUsize::new(0);
        let sink = |_: Event| {
            events.fetch_add(1, SeqCst);
        };
        let fetched = AtomicUsize::new(0);
        let log = |e: Event| {
            if let Event::Log { line, .. } = e {
                fetched.fetch_add(usize::from(line.contains(": fetching ")), SeqCst);
            }
        };
        let pins = [at(&absent), at(&f.first), at(&f.first), at(&tip)];
        let failed = prefetch(&pins, &f.cache(), &log).unwrap_err();
        assert!(
            matches!(failed, EngineError::CommitUnreachable { .. }),
            "{failed}"
        );
        assert_eq!(fetched.load(SeqCst), 3, "one for each commit");
        // What did arrive is there for the stage, with no files checked out yet.
        f.drop_origin();
        assert!(!f.cache().join(&f.first).join("Makefile").exists());
        prefetch(&[at(&f.first), at(&tip)], &f.cache(), &sink).unwrap();
        assert_eq!(events.load(SeqCst), 0, "nothing to fetch is no step");
        f.place().unwrap();
        f.assert_first(&f.work());
        assert_eq!(f.fetches(), 0);
    }

    #[test]
    fn a_cached_source_lists_the_commits_of_its_submodules() {
        let f = Fixture::new();
        let link = "1234567890".repeat(4);
        let entry = format!("160000,{link},contrib/dtc");
        f.origin
            .git(&["update-index", "--add", "--cacheinfo", &entry]);
        f.origin.git(&["commit", "-qm", "link"]);
        let commit = f.origin.head();
        let of = |commit: &str| submodule_commits(&f.cache(), commit).unwrap();
        assert!(of(&commit).is_empty(), "nothing is cached");
        let pins = [f.first.as_str(), &commit].map(|commit| PinnedTree { commit, ..f.pin() });
        prefetch(&pins, &f.cache(), &|_: Event| {}).unwrap();
        assert_eq!(of(&commit.to_uppercase()), [link]);
        assert!(of(&f.first).is_empty());
    }
}
