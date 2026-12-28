//! Auto-fetch of a pinned *source* tree (kernel, ffmpeg, userspace) into a durable,
//! commit-addressed cache. The verify gates then run on a fresh clone, with no
//! hand-cloned checkout. That is the "select a device, everything it needs is fetched"
//! ergonomic, extended from the build to `verify-patches`/`verify-config`.
//!
//! Mirrors [`crate::patchfetch`] (which does the same for the `patches` repo), but for
//! the build's source trees. It reuses the git shell-out `fetch_commit`, the same one
//! the compile stages use. A tag, branch, or reachable-commit pin therefore all
//! resolve uniformly, and land the tree at exactly the locked commit.

use crate::build;
use crate::error::EngineError;
use crate::event::Step;
use crate::lockfile::LockFile;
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
    /// The tree at `path`, for as long as `lock` is held.
    pub(crate) fn new(path: PathBuf, lock: LockFile) -> Self {
        CachedTree { path, _lock: lock }
    }

    /// The checkout's directory.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// The lock file of the cached tree for `commit` under `cache_root`: `.<commit>.lock`.
pub fn tree_lock_path(cache_root: &Path, commit: &str) -> PathBuf {
    cache_root.join(format!(".{commit}.lock"))
}

/// Materialize `source` at the locked `commit` into a commit-addressed directory
/// under `cache_root`, returning that clean, detached checkout.
///
/// Durable and content-addressed like [`crate::patchfetch::fetch_series`]. A present
/// `cache_root/<commit>` is always a complete checkout at that commit. The fetch
/// stages into a temp sibling and atomically renames on success. An interrupted clone
/// therefore never leaves a half-materialized tree a later run trusts. A hit touches
/// no network.
///
/// The tree is the caller's alone until it drops the [`CachedTree`]: the lock is
/// exclusive, because a gate patches the tree and resets it. It is taken before the
/// cache is looked at. Of two runs that both need a new commit, one fetches it and the
/// other finds it there.
///
/// The returned tree always sits at `commit` with a clean worktree. A verify gate can
/// therefore apply a series onto it and hard-reset around it (see
/// [`apply_kernel_series`] / [`restore_tree`]).
///
/// That last guarantee is *restored*, not assumed: a hit runs
/// [`restore_cache_tree`]. A run killed mid-`git am` leaves applied commits and a
/// `.git/rebase-apply` behind. The cache is keyed on the commit and shared across
/// recipes. That wreckage would otherwise make every later gate against that commit
/// fail, including for recipes unrelated to the one that died. A tree git cannot restore
/// is deleted and fetched again.
///
/// `reference` is the pin's ref (tag/branch) for the shallow fetch. `what` labels the
/// tree in a [`EngineError::CommitMismatch`] (e.g. `"kernel"`, `"ffmpeg base"`).
///
/// One process must not ask for a commit it already has the tree of: it would wait for
/// itself.
pub fn ensure_tree(
    source: &str,
    reference: &str,
    commit: &str,
    what: &str,
    cache_root: &Path,
    step: &Step,
) -> Result<CachedTree, EngineError> {
    let dest = cache_root.join(commit);
    let lock = LockFile::exclusive(&tree_lock_path(cache_root, commit), || {
        step.log(format!(
            "{what}: waiting for another run to finish with the checkout at {}",
            short(commit)
        ))
    })?;
    if dest.exists() {
        step.log(format!(
            "{what}: reusing cached checkout at {}",
            short(commit)
        ));
        match restore_cache_tree(&dest, commit, what, step) {
            Ok(()) => return Ok(CachedTree::new(dest, lock)),
            // Without git nothing is known about the tree, and nothing could be fetched.
            Err(e @ EngineError::GitSpawn { .. }) => return Err(e),
            Err(e) => {
                step.log(format!(
                    "{what}: the cached checkout is damaged, fetching it again: {e}"
                ));
                std::fs::remove_dir_all(&dest).map_err(|s| EngineError::io(&dest, s))?;
            }
        }
    }
    // Sweep `.fetch-*` staging dirs a hard-killed clone may have left; the cache is
    // durable (it outlives every work dir), so leftovers would otherwise accrue.
    crate::gc::sweep_stale_temps(cache_root);

    // Stage into a temp sibling on the same filesystem, then rename atomically so
    // `dest` only ever appears fully checked out.
    let staging = tempfile::Builder::new()
        .prefix(".fetch-")
        .tempdir_in(cache_root)
        .map_err(|s| EngineError::io(cache_root, s))?;
    let repo_dir = staging.path().join("repo");

    step.log(format!("{what}: fetching {source} at {reference}"));
    build::fetch_commit(source, reference, commit, what, &repo_dir, step)?;
    std::fs::rename(&repo_dir, &dest).map_err(|s| EngineError::io(&dest, s))?;
    step.log(format!("{what}: checked out {}", short(commit)));
    Ok(CachedTree::new(dest, lock))
}

/// Bring a commit-addressed cache tree back to `commit` with a clean worktree,
/// whatever a previous run left in it:
///
/// - Abort an interrupted `git am`.
/// - Drop any applied patch commits.
/// - Remove untracked leftovers. Files the project ignores are removed even where git
///   calls the tree clean, because a build reads them.
///
/// Unconditionally safe *because* the directory is commit-addressed. Its whole content
/// is one immutable upstream commit that can be re-fetched. Nothing here is ever hand
/// edited, and the path is keyed on the commit being restored. There is no work to
/// lose. This is the opposite of an operator's own `--kernel-path` checkout, where
/// [`crate::patches::verify_tree`] refuses a dirty tree rather than reset it.
///
/// Errors if the tree is still unclean afterwards, which means something outside
/// git's control is in the directory. A stale cache entry must be reported rather than
/// silently patched onto. A directory with no `.git` of its own is refused before any of
/// that: git would act on whichever repository encloses the cache.
pub fn restore_cache_tree(
    tree: &Path,
    commit: &str,
    what: &str,
    step: &Step,
) -> Result<(), EngineError> {
    if !tree.join(".git").exists() {
        return Err(EngineError::GitFailed {
            context: format!("reuse the cached {what} checkout {}", tree.display()),
            status: None,
            stderr: "it is not a git checkout".into(),
        });
    }
    if crate::git::is_clean(tree)? && crate::git::rev_parse_head(tree)? == commit {
        return crate::git::clean_untracked(tree);
    }
    step.log(format!(
        "{what}: cached checkout at {} was left unclean by an earlier run — restoring it",
        short(commit)
    ));
    // Ignore the abort's result: it also returns "false" when there was nothing to
    // abort, so the cleanliness check below is the real verdict.
    crate::git::am_abort(tree);
    crate::git::reset_hard(tree, commit)?;
    crate::git::clean_untracked(tree)?;
    if !crate::git::is_clean(tree)? {
        return Err(EngineError::DirtyCheckout {
            repo: tree.display().to_string(),
        });
    }
    Ok(())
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
    crate::git::am_abort(tree);
    crate::git::reset_hard(tree, base_commit)?;
    crate::patches::apply_tree(patches_root, series, tree, "kernel", target)
}

/// Restore a shared cache tree to its clean `base_commit` after the config gate. The
/// next `verify-patches` reuse then sees a clean base rather than a patched tree.
pub fn restore_tree(tree: &Path, base_commit: &str) -> Result<(), EngineError> {
    crate::git::reset_hard(tree, base_commit)
}

/// First 12 characters of a commit id for a log line. Truncates on a character
/// boundary so a malformed value renders short instead of panicking.
fn short(commit: &str) -> &str {
    match commit.char_indices().nth(12) {
        Some((i, _)) => &commit[..i],
        None => commit,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::Event;
    use std::process::Command;

    /// Run git in `dir`, asserting success.
    fn git_in(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A local origin repo with a tagged commit; returns (repo path, tag, commit).
    fn tagged_origin(dir: &Path) -> (String, String) {
        std::fs::create_dir_all(dir).unwrap();
        git_in(dir, &["init", "-q", "-b", "main"]);
        git_in(dir, &["config", "user.email", "t@t"]);
        git_in(dir, &["config", "user.name", "t"]);
        std::fs::write(dir.join("Makefile"), "all:\n").unwrap();
        git_in(dir, &["add", "-A"]);
        git_in(dir, &["commit", "-q", "-m", "base"]);
        git_in(dir, &["tag", "v1.0"]);
        let commit = git_in(dir, &["rev-parse", "HEAD"]);
        ("v1.0".to_string(), commit)
    }

    #[test]
    fn ensures_a_clean_commit_addressed_checkout_then_reuses_it() {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin");
        let (tag, commit) = tagged_origin(&origin);
        let cache = tmp.path().join("cache");
        let sink = |_e: Event| {};

        let step = Step::start(&sink, "test");
        let tree = ensure_tree(
            origin.to_str().unwrap(),
            &tag,
            &commit,
            "kernel",
            &cache,
            &step,
        )
        .expect("fetch");
        // Commit-addressed, at the pinned commit, worktree clean.
        assert_eq!(tree.path(), cache.join(&commit));
        assert_eq!(git_in(tree.path(), &["rev-parse", "HEAD"]), commit);
        assert_eq!(git_in(tree.path(), &["status", "--porcelain"]), "");
        drop(tree);

        // A file the tree ignores: git calls the checkout clean with it.
        let ignored = cache.join(&commit).join("stale.o");
        std::fs::write(cache.join(&commit).join(".git/info/exclude"), "*.o\n").unwrap();
        std::fs::write(&ignored, "object").unwrap();

        // Remove the origin so a re-fetch would fail: a cache hit must not touch it.
        std::fs::remove_dir_all(&origin).unwrap();
        let step2 = Step::start(&sink, "test");
        let again = ensure_tree("unused://url", &tag, &commit, "kernel", &cache, &step2).unwrap();
        assert_eq!(again.path(), cache.join(&commit));
        assert!(!ignored.exists());
    }

    #[test]
    fn a_tree_belongs_to_one_run_and_the_second_first_fetch_finds_it_there() {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin");
        let (tag, commit) = tagged_origin(&origin);
        let cache = tmp.path().join("cache");
        let using = std::sync::atomic::AtomicUsize::new(0);
        let fetches = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let sink = |e: Event| {
                        if matches!(&e, Event::Log { line, .. } if line.contains("fetching")) {
                            fetches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        }
                    };
                    let step = Step::start(&sink, "test");
                    let source = origin.to_str().unwrap();
                    let tree = ensure_tree(source, &tag, &commit, "kernel", &cache, &step)
                        .expect("every run gets the tree");
                    let others = using.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    assert_eq!(others, 0, "two runs have one tree");
                    // A series left applied while this run has it is this run's alone.
                    std::fs::write(tree.path().join("Makefile"), "patched\n").unwrap();
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    restore_tree(tree.path(), &commit).unwrap();
                    using.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                });
            }
        });
        assert_eq!(fetches.into_inner(), 1);
    }

    #[test]
    fn a_cached_directory_that_is_no_checkout_is_fetched_again() {
        // The enclosing repository stands in for the config tree the cache is in.
        let tmp = tempfile::tempdir().unwrap();
        let (tag, commit) = tagged_origin(tmp.path());
        let cache = tmp.path().join("cache");
        std::fs::create_dir_all(cache.join(&commit)).unwrap();
        std::fs::write(tmp.path().join("Makefile"), "an operator's edit\n").unwrap();
        let sink = |_e: Event| {};
        let step = Step::start(&sink, "test");
        let source = tmp.path().to_str().unwrap();
        let tree = ensure_tree(source, &tag, &commit, "kernel", &cache, &step).unwrap();
        assert_eq!(git_in(tree.path(), &["status", "--porcelain"]), "");
        assert!(tree.path().join(".git").exists());
        let kept = std::fs::read_to_string(tmp.path().join("Makefile")).unwrap();
        assert_eq!(kept, "an operator's edit\n");
    }

    /// A run killed mid-`git am` leaves applied commits, a `.git/rebase-apply`, and
    /// untracked files behind. Because the cache is keyed on the commit and shared
    /// across recipes, a hit must hand back a clean tree at the pin rather than that
    /// wreckage — otherwise one failed gate breaks every later gate on that kernel.
    #[test]
    fn a_cache_hit_restores_a_tree_an_interrupted_run_wedged() {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin");
        let (tag, commit) = tagged_origin(&origin);
        let cache = tmp.path().join("cache");
        let sink = |_e: Event| {};

        let step = Step::start(&sink, "test");
        let tree = ensure_tree(
            origin.to_str().unwrap(),
            &tag,
            &commit,
            "kernel",
            &cache,
            &step,
        )
        .expect("fetch");
        let held = tree;
        let tree = held.path().to_path_buf();

        // Wedge it exactly as a killed `git am` does.
        git_in(&tree, &["config", "user.email", "t@t"]);
        git_in(&tree, &["config", "user.name", "t"]);
        std::fs::write(tree.join("Makefile"), "patched\n").unwrap();
        git_in(&tree, &["commit", "-qam", "half-applied patch"]);
        let wedged_head = git_in(&tree, &["rev-parse", "HEAD"]);
        assert_ne!(wedged_head, commit);
        let git_dir = tree.join(".git");
        std::fs::create_dir_all(git_dir.join("rebase-apply")).unwrap();
        std::fs::write(git_dir.join("rebase-apply").join("next"), "3\n").unwrap();
        std::fs::write(tree.join("untracked-leftover"), "x").unwrap();

        drop(held);

        // The origin is gone, so this cannot be a re-fetch — the hit itself heals it.
        std::fs::remove_dir_all(&origin).unwrap();
        let step2 = Step::start(&sink, "test");
        let healed = ensure_tree("unused://url", &tag, &commit, "kernel", &cache, &step2)
            .expect("a wedged cache tree is recoverable, not fatal");

        assert_eq!(healed.path(), tree);
        assert_eq!(git_in(&tree, &["rev-parse", "HEAD"]), commit);
        assert_eq!(git_in(&tree, &["status", "--porcelain"]), "");
        assert!(
            !git_dir.join("rebase-apply").exists(),
            "the interrupted-am state dir is gone, so is_clean() no longer reports dirty"
        );
        assert!(!tree.join("untracked-leftover").exists());
    }

    #[test]
    fn apply_then_restore_leaves_a_clean_base() {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin");
        let (tag, commit) = tagged_origin(&origin);
        let cache = tmp.path().join("cache");
        // A patches repo with one patch that changes the Makefile.
        let patches = tmp.path().join("patches");
        std::fs::create_dir_all(patches.join("k")).unwrap();
        // Build the patch from a sibling clone so it applies to the base commit.
        let gen = tmp.path().join("gen");
        git_in(
            tmp.path(),
            &[
                "clone",
                "-q",
                origin.to_str().unwrap(),
                gen.to_str().unwrap(),
            ],
        );
        git_in(&gen, &["config", "user.email", "t@t"]);
        git_in(&gen, &["config", "user.name", "t"]);
        std::fs::write(gen.join("Makefile"), "all:\n\techo hi\n").unwrap();
        git_in(&gen, &["commit", "-qam", "change"]);
        git_in(
            &gen,
            &[
                "format-patch",
                "-1",
                "-o",
                patches.join("k").to_str().unwrap(),
            ],
        );
        let label = std::fs::read_dir(patches.join("k"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .file_name()
            .into_string()
            .unwrap();

        let sink = |_e: Event| {};
        let step = Step::start(&sink, "test");
        let tree = ensure_tree(
            origin.to_str().unwrap(),
            &tag,
            &commit,
            "kernel",
            &cache,
            &step,
        )
        .unwrap();
        let tree = tree.path();

        let n = apply_kernel_series(
            tree,
            &commit,
            &patches,
            &[&format!("k/{label}")],
            "test @ v1.0",
        )
        .unwrap();
        assert_eq!(n, 1);
        // Patched: HEAD advanced past the base, the change is in the tree.
        assert_ne!(git_in(tree, &["rev-parse", "HEAD"]), commit);

        restore_tree(tree, &commit).unwrap();
        // Restored: back at the base commit, worktree clean for verify-patches reuse.
        assert_eq!(git_in(tree, &["rev-parse", "HEAD"]), commit);
        assert_eq!(git_in(tree, &["status", "--porcelain"]), "");
    }
}
