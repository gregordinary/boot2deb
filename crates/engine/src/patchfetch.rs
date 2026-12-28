//! Auto-fetch of the `patches` repo at the lock-pinned commit via `gix`.
//!
//! When a build has no local patches checkout, this materializes the exact
//! `lock.patches.commit` into a durable, commit-addressed cache. The series is then
//! verified and applied like any local checkout, which is the North-Star "selecting a
//! device auto-fetches the right patches".
//!
//! The clone is pure-Rust, `gix` over rustls. It is a full history fetch, with no
//! sparse checkout because the repo is small. Then comes a **detached** worktree
//! checkout of the pinned commit's tree. A later `git rev-parse HEAD` therefore
//! returns that commit and `git status` is clean, which is exactly what the verify
//! gate (`build::verify_patches_pin`) expects of a pinned checkout.
//!
//! A cached checkout is read under a shared lock ([`CachedTree`]) and replaced under an
//! exclusive one.
//!
//! Patches are never silently skipped. An unreachable commit or an offline fetch is a
//! hard [`EngineError::PatchesFetch`]. The caller surfaces the pinned commit, so the
//! user can retry or point `--patches-path` at a local checkout.

use crate::error::EngineError;
use crate::event::Step;
use crate::lockfile::LockFile;
use crate::srcfetch::{tree_lock_path, CachedTree};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long the `gix` fetch can go without any progress before it is given up: the limit
/// every `git` fetch of the engine has. Progress is any count or message `gix` reports,
/// bytes received among them, so a slow link that still delivers is left to finish.
const GIX_STALL_LIMIT: Duration = Duration::from_secs(60);

/// Materialize the `patches` repo at `commit` from `url` into a commit-addressed
/// directory under `cache_root`, returning that checkout.
///
/// The cache is durable and content-addressed by the commit. It lives outside any
/// recipe work dir, so cleaning one leaves it standing, and it is shared across
/// builds. Builds only read it, so any number of them can have the returned
/// [`CachedTree`] at once.
///
/// The fetch stages into a temporary sibling and atomically renames on success. An
/// interrupted clone therefore never leaves a half-materialized tree a later run
/// trusts. A first fetch has the tree's lock to itself, so a second run that needs the
/// same commit waits for it and then uses its result.
///
/// A hit returns without touching the network, once the tree is seen to be a clean
/// checkout at `commit`. An entry that is not is fetched again and replaced. That
/// happens once: a fresh checkout which fails the same test is an error. A miss performs
/// a full pure-Rust `gix` clone (all history, so an arbitrary pinned ancestor is
/// reachable), checks out the pinned commit detached, and renames it into place.
pub fn fetch_series(
    url: &str,
    commit: &str,
    cache_root: &Path,
    step: &Step,
) -> Result<CachedTree, EngineError> {
    // A URL beginning with `-` could be read as an option by a downstream tool
    // (defence in depth, matching the git-source guards).
    crate::build::reject_optionlike("patches-url", url)?;
    let dest = cache_root.join(commit);
    let lock_path = tree_lock_path(cache_root, commit);
    let waiting = || step.log("patches: waiting for another run to fetch this commit");
    let lock = LockFile::shared(&lock_path, waiting)?;
    if is_checkout_at(&dest, commit)? {
        step.log(format!("patches: reusing cached checkout at {commit}"));
        return Ok(CachedTree::new(dest, lock));
    }
    drop(lock);

    let failed = |detail| EngineError::PatchesFetch {
        url: url.to_string(),
        commit: commit.to_string(),
        detail,
    };
    let lock = LockFile::exclusive(&lock_path, || {
        step.log("patches: waiting for other runs to finish with this commit's checkout")
    })?;
    // Asked again: another run can have filled the entry while this one waited.
    if !is_checkout_at(&dest, commit)? {
        if dest.exists() {
            step.log(format!(
                "patches: the cached checkout at {commit} is damaged, fetching it again"
            ));
        }
        // Sweep `.fetch-*` staging dirs a hard-killed clone may have left before starting
        // a fresh one; the patches cache outlives the work dirs that read it, so
        // leftovers would otherwise accrue.
        crate::gc::sweep_stale_temps(cache_root);
        // Stage into a temp sibling on the same filesystem, then rename atomically so
        // `dest` only ever appears fully checked out.
        let staging = tempfile::Builder::new()
            .prefix(".fetch-")
            .tempdir_in(cache_root)
            .map_err(|source| EngineError::io(cache_root, source))?;
        let repo_dir = staging.path().join("repo");
        step.log(format!("patches: fetching {url} at {commit}"));
        clone_at_commit(url, &repo_dir, commit).map_err(failed)?;
        // The damaged entry goes only once its replacement is complete.
        match std::fs::remove_dir_all(&dest) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(EngineError::io(&dest, e))
            }
            _ => {}
        }
        std::fs::rename(&repo_dir, &dest).map_err(|source| EngineError::io(&dest, source))?;
        step.log(format!("patches: checked out {commit}"));
    }
    drop(lock);

    let lock = LockFile::shared(&lock_path, waiting)?;
    if is_checkout_at(&dest, commit)? {
        Ok(CachedTree::new(dest, lock))
    } else {
        Err(failed(format!(
            "the checkout at {} is not a clean tree at that commit, though it was just \
             fetched",
            dest.display()
        )))
    }
}

/// Whether `dir` is a clean git checkout with its HEAD at `commit`. Anything git cannot
/// read is `false`, since the entry can be fetched again. Only a git that does not run
/// is an error, because that says nothing about the entry.
///
/// The directory needs a `.git` of its own: git would otherwise answer for whichever
/// repository encloses the cache.
fn is_checkout_at(dir: &Path, commit: &str) -> Result<bool, EngineError> {
    if !dir.join(".git").exists() {
        return Ok(false);
    }
    let answer = crate::git::rev_parse_head(dir).and_then(|head| {
        Ok(head == boot2deb_core::sources::normalize_ref(commit) && crate::git::is_clean(dir)?)
    });
    match answer {
        Err(e @ EngineError::GitSpawn { .. }) => Err(e),
        answer => Ok(answer.unwrap_or(false)),
    }
}

/// Full pure-Rust `gix` clone of `url` into `dir`, then a **detached** checkout of
/// `commit`'s tree into the worktree. Errors are flattened to a `String` (gix has
/// many distinct error types) for [`EngineError::PatchesFetch`].
///
/// The fetch is not shallow: a normal clone downloads every branch tip's full
/// history, so any commit reachable from a fetched branch — including an arbitrary
/// ancestor the lock pins — is present in the object database. `want <sha>` is
/// deliberately not used: a commit no branch reaches is one the repository can drop at
/// any time, so a pin on it has to fail here rather than on a later day.
fn clone_at_commit(url: &str, dir: &Path, commit: &str) -> Result<(), String> {
    // Shared interrupt flag: gix polls it during the fetch/checkout, and a watchdog
    // thread trips it once the heartbeat has stood still for GIX_STALL_LIMIT, so a
    // stalled remote aborts rather than hangs. `done` stops the watchdog once the work
    // finishes.
    let interrupt = AtomicBool::new(false);
    let done = AtomicBool::new(false);
    let heartbeat = Heartbeat::default();
    let result = std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut watch = StallWatch::new(GIX_STALL_LIMIT, Instant::now());
            while !done.load(Ordering::Relaxed) {
                if watch.stalled(Instant::now(), heartbeat.beats()) {
                    interrupt.store(true, Ordering::Relaxed);
                    break;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        });
        let result = clone_at_commit_inner(url, dir, commit, &heartbeat, &interrupt);
        done.store(true, Ordering::Relaxed);
        result
    });
    // A tripped interrupt surfaces as a gix error; name the real cause.
    if result.is_err() && interrupt.load(Ordering::Relaxed) {
        return Err(format!(
            "the remote sent nothing for {}s",
            GIX_STALL_LIMIT.as_secs()
        ));
    }
    result
}

/// Decides when a transfer has stalled, from a count that only stands still when nothing
/// happens. The clock is passed in, so the rule is testable without waiting.
struct StallWatch {
    limit: Duration,
    count: usize,
    since: Instant,
}

impl StallWatch {
    fn new(limit: Duration, now: Instant) -> Self {
        StallWatch {
            limit,
            count: 0,
            since: now,
        }
    }

    /// Whether `count` has been the same for the whole limit at `now`.
    fn stalled(&mut self, now: Instant, count: usize) -> bool {
        if count != self.count {
            self.count = count;
            self.since = now;
        }
        now.duration_since(self.since) >= self.limit
    }
}

/// A `gix` progress sink that counts instead of displaying.
///
/// Each item it gives out has a counter of its own, because `gix` reads one back to check
/// that it resolved every object of a pack. The items of one fetch share the list of all
/// their counters, so any part of the fetch that advances changes the total.
#[derive(Default)]
struct Heartbeat {
    /// This item's counter.
    count: Arc<AtomicUsize>,
    shared: Arc<Beats>,
}

/// What the items of one [`Heartbeat`] have in common.
#[derive(Default)]
struct Beats {
    /// Events that advance no counter: a message, a new item, a position set outright.
    events: AtomicUsize,
    /// The counter of every item so far.
    counters: Mutex<Vec<Arc<AtomicUsize>>>,
}

impl Heartbeat {
    /// The total over every item. Only a change of it means anything.
    fn beats(&self) -> usize {
        let counters = self.shared.counters();
        counters.iter().map(|c| c.load(Ordering::Relaxed)).fold(
            self.shared.events.load(Ordering::Relaxed),
            usize::wrapping_add,
        )
    }

    fn event(&self) {
        self.shared.events.fetch_add(1, Ordering::Relaxed);
    }

    /// A new item of the same fetch, with its counter at zero.
    fn child(&self) -> Self {
        self.event();
        let count = Arc::new(AtomicUsize::new(0));
        self.shared.counters().push(Arc::clone(&count));
        Heartbeat {
            count,
            shared: Arc::clone(&self.shared),
        }
    }
}

impl Beats {
    fn counters(&self) -> std::sync::MutexGuard<'_, Vec<Arc<AtomicUsize>>> {
        self.counters
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl gix::Count for Heartbeat {
    fn set(&self, step: gix::progress::Step) {
        self.count.store(step, Ordering::Relaxed);
        self.event();
    }

    fn step(&self) -> gix::progress::Step {
        self.count.load(Ordering::Relaxed)
    }

    fn inc_by(&self, step: gix::progress::Step) {
        self.count.fetch_add(step, Ordering::Relaxed);
    }

    fn counter(&self) -> gix::progress::StepShared {
        Arc::clone(&self.count)
    }
}

impl gix::Progress for Heartbeat {
    /// Starts the item's count again, as `gix` expects of an item it reuses.
    fn init(&mut self, _max: Option<gix::progress::Step>, _unit: Option<gix::progress::Unit>) {
        *self = self.child();
    }

    fn set_name(&mut self, _name: String) {}

    fn name(&self) -> Option<String> {
        None
    }

    fn id(&self) -> gix::progress::Id {
        gix::progress::UNKNOWN
    }

    fn message(&self, _level: gix::progress::MessageLevel, _message: String) {
        self.event();
    }
}

impl gix::NestedProgress for Heartbeat {
    type SubProgress = Self;

    fn add_child(&mut self, _name: impl Into<String>) -> Self {
        self.child()
    }

    fn add_child_with_id(&mut self, _name: impl Into<String>, _id: gix::progress::Id) -> Self {
        self.child()
    }
}

/// The fetch + detached checkout itself, cancellable via `interrupt`.
fn clone_at_commit_inner(
    url: &str,
    dir: &Path,
    commit: &str,
    heartbeat: &Heartbeat,
    interrupt: &AtomicBool,
) -> Result<(), String> {
    // Fetch the pack + refs but leave the worktree untouched — `main_worktree`
    // would check out the remote's default HEAD, not our pinned commit.
    //
    // Isolated, not `gix::prepare_clone`: that convenience reads the host's git
    // installation config, and `url.<base>.insteadOf` there would rewrite `url` —
    // fetching the pinned commit from a remote the lock does not name. The shell-git
    // path neutralizes the same config ([`crate::git::command`]); this is the other
    // clone path, under the same rule.
    let mut prepare = gix::clone::PrepareFetch::new(
        url,
        dir,
        gix::create::Kind::WithWorktree,
        gix::create::Options::default(),
        gix::open::Options::isolated(),
    )
    .map_err(|e| format!("clone setup: {e}"))?;
    let (repo, _outcome) = prepare
        .fetch_only(heartbeat.child(), interrupt)
        .map_err(|e| format!("fetch: {e}"))?;

    // Resolve the pinned commit to its tree. A commit not present after a full
    // fetch means the pin is unreachable from any branch (a stray tag/PR ref) —
    // reported so the user knows the URL is wrong or the pin needs a branch.
    let oid = gix::ObjectId::from_hex(commit.as_bytes())
        .map_err(|e| format!("invalid commit '{commit}': {e}"))?;
    let commit_obj = repo
        .find_commit(oid)
        .map_err(|e| format!("commit {commit} not reachable from fetched history: {e}"))?;
    let tree = commit_obj
        .tree_id()
        .map_err(|e| format!("tree of {commit}: {e}"))?
        .detach();

    // Build an index from that tree and materialize it into the (empty) worktree.
    let mut index = repo
        .index_from_tree(&tree)
        .map_err(|e| format!("index from tree: {e}"))?;
    let workdir = repo
        .workdir()
        .ok_or_else(|| "clone has no work dir".to_string())?
        .to_owned();
    // No filter drivers and Git's default line-ending settings. The pipeline takes the
    // repository's hash kind, which it expands `$Id$` with.
    let filters = gix::filter::plumbing::Pipeline::new(
        Default::default(),
        repo.object_hash(),
        Default::default(),
    );
    let opts = gix::worktree::state::checkout::Options {
        destination_is_initially_empty: true,
        ..gix::worktree::state::checkout::Options::new(filters)
    };
    // The checkout parallelizes, so it needs a thread-safe (`Arc`-backed) object
    // store; the default handle is `Rc`-backed and not `Send`.
    let objects = repo
        .objects
        .clone()
        .into_arc()
        .map_err(|e| format!("thread-safe odb: {e}"))?;
    gix::worktree::state::checkout(
        &mut index,
        workdir,
        objects,
        &heartbeat.child(),
        &heartbeat.child(),
        interrupt,
        opts,
    )
    .map_err(|e| format!("checkout: {e}"))?;
    // The clone is a private cache entry, so its index takes the process umask like
    // every other file in it: the default sharing policy, not a `core.sharedRepository`
    // one.
    index
        .write(gix::index::write::Options::default(), Default::default())
        .map_err(|e| format!("write index: {e}"))?;

    // Detach HEAD at the pinned commit: a detached HEAD is just the raw sha in the
    // `HEAD` file, which is what `git rev-parse HEAD` reads. With the worktree and
    // index both built from this commit's tree, `git status` is then clean.
    let git_dir = repo.git_dir();
    std::fs::write(git_dir.join("HEAD"), format!("{commit}\n"))
        .map_err(|e| format!("detach HEAD: {e}"))?;
    Ok(())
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

    /// A local origin repo with two commits; returns (repo path, first-commit sha).
    /// The pinned commit is the *first* one, so the test proves an ancestor (not
    /// just the tip) is checked out.
    fn origin_with_history(dir: &Path) -> String {
        std::fs::create_dir_all(dir).unwrap();
        git_in(dir, &["init", "-q", "-b", "main"]);
        git_in(dir, &["config", "user.email", "t@t"]);
        git_in(dir, &["config", "user.name", "t"]);
        std::fs::create_dir_all(dir.join("kernel")).unwrap();
        std::fs::write(dir.join("kernel/0001-a.patch"), "one\n").unwrap();
        git_in(dir, &["add", "-A"]);
        git_in(dir, &["commit", "-q", "-m", "first"]);
        let first = git_in(dir, &["rev-parse", "HEAD"]);
        std::fs::write(dir.join("kernel/0002-b.patch"), "two\n").unwrap();
        git_in(dir, &["add", "-A"]);
        git_in(dir, &["commit", "-q", "-m", "second"]);
        first
    }

    #[test]
    fn fetches_pinned_ancestor_detached_and_clean() {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin");
        let first = origin_with_history(&origin);
        let cache = tmp.path().join("cache");

        let sink = |_e: Event| {};
        let step = Step::start(&sink, "test");
        let checkout =
            fetch_series(origin.to_str().unwrap(), &first, &cache, &step).expect("fetch");
        let checkout = checkout.path();

        // Commit-addressed: the checkout lives under cache/<commit>.
        assert_eq!(checkout, cache.join(&first));
        // HEAD is the pinned ancestor, detached, worktree clean.
        assert_eq!(git_in(checkout, &["rev-parse", "HEAD"]), first);
        assert_eq!(git_in(checkout, &["status", "--porcelain"]), "");
        // The pinned commit's tree is materialized: file from commit 1 present,
        // file added in commit 2 absent.
        assert!(checkout.join("kernel/0001-a.patch").exists());
        assert!(!checkout.join("kernel/0002-b.patch").exists());
    }

    #[test]
    fn second_call_reuses_cache_without_network() {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin");
        let first = origin_with_history(&origin);
        let cache = tmp.path().join("cache");
        let sink = |_e: Event| {};

        let step = Step::start(&sink, "test");
        let a = fetch_series(origin.to_str().unwrap(), &first, &cache, &step).unwrap();
        // Remove the origin so a re-fetch would fail: a hit must not touch it.
        std::fs::remove_dir_all(&origin).unwrap();
        let step2 = Step::start(&sink, "test");
        let b = fetch_series(origin.to_str().unwrap(), &first, &cache, &step2).unwrap();
        // Both are readers, so the second did not wait for the first.
        assert_eq!(a.path(), b.path());
    }

    #[test]
    fn a_damaged_entry_is_fetched_again_and_kept_when_it_cannot_be() {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin");
        let first = origin_with_history(&origin);
        let cache = tmp.path().join("cache");
        let sink = |_e: Event| {};
        let step = Step::start(&sink, "test");
        let url = origin.to_str().unwrap();
        let entry = cache.join(&first);
        let patch = entry.join("kernel/0001-a.patch");
        drop(fetch_series(url, &first, &cache, &step).unwrap());

        // An edited patch, a deleted repository, and an empty directory.
        std::fs::write(&patch, "edited\n").unwrap();
        drop(fetch_series(url, &first, &cache, &step).unwrap());
        assert_eq!(std::fs::read_to_string(&patch).unwrap(), "one\n");
        std::fs::remove_dir_all(entry.join(".git")).unwrap();
        drop(fetch_series(url, &first, &cache, &step).unwrap());
        assert_eq!(git_in(&entry, &["rev-parse", "HEAD"]), first);
        std::fs::remove_dir_all(&entry).unwrap();
        std::fs::create_dir(&entry).unwrap();
        drop(fetch_series(url, &first, &cache, &step).unwrap());
        assert!(patch.exists());

        // With no remote to fetch it from, the damaged entry is reported and left alone.
        std::fs::write(&patch, "edited\n").unwrap();
        std::fs::remove_dir_all(&origin).unwrap();
        assert!(matches!(
            fetch_series(url, &first, &cache, &step),
            Err(EngineError::PatchesFetch { .. })
        ));
        assert_eq!(std::fs::read_to_string(&patch).unwrap(), "edited\n");
    }

    #[test]
    fn concurrent_first_fetches_of_one_commit_all_succeed() {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin");
        let first = origin_with_history(&origin);
        let cache = tmp.path().join("cache");
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let sink = |_e: Event| {};
                    let step = Step::start(&sink, "test");
                    let tree = fetch_series(origin.to_str().unwrap(), &first, &cache, &step)
                        .expect("every run gets the checkout");
                    assert!(tree.path().join("kernel/0001-a.patch").exists());
                });
            }
        });
    }

    #[test]
    fn a_transfer_stalls_after_the_limit_without_progress_and_never_before() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let mut watch = StallWatch::new(Duration::from_secs(60), start);
        assert!(!watch.stalled(at(59), 0));
        // Any progress starts the limit again, however long the whole transfer takes.
        for minute in 1..20 {
            assert!(!watch.stalled(at(minute * 59), minute as usize));
        }
        assert!(!watch.stalled(at(19 * 59 + 59), 19));
        assert!(watch.stalled(at(19 * 59 + 60), 19));
    }

    #[test]
    fn a_clone_moves_the_heartbeat() {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin");
        let first = origin_with_history(&origin);
        let heartbeat = Heartbeat::default();
        clone_at_commit_inner(
            origin.to_str().unwrap(),
            &tmp.path().join("clone"),
            &first,
            &heartbeat,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(heartbeat.beats() > 0);
    }

    #[test]
    fn option_like_url_is_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let sink = |_e: Event| {};
        let step = Step::start(&sink, "test");
        let err = fetch_series(
            "--upload-pack=touch /tmp/pwn",
            "0000000000000000000000000000000000000000",
            tmp.path(),
            &step,
        )
        .unwrap_err();
        assert!(matches!(err, EngineError::UnsafeGitArgument { .. }));
    }
}
