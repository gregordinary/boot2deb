//! Thin `git` shell-out helpers shared by the verify gate and the pin resolver.
//!
//! Reimplementing `git am --3way` or a fetch in Rust is not worth it, so these wrap the
//! system `git`.
//!
//! Every `git` this crate runs is constructed by one `command` helper, which
//! neutralizes the build host's git configuration. See it for why. Every commit it takes
//! from a remote comes through one `fetch_commit`. That function decides what to ask for,
//! when to ask again, and when to give up.

mod command;
mod fetch;
mod run;

pub(crate) use command::command;
pub use command::{tracked_changes, untracked_files};
pub use fetch::PinnedTree;
pub(crate) use fetch::{
    by_id_command, clone_commit, commits_command, fetch_commit, fetch_ref, list_files, read_blob,
    refs_reach, reject_optionlike, Contents, Reach,
};
pub(crate) use run::{network_command, within};

use crate::error::{EngineError, PinRelation};
use std::path::{Path, PathBuf};
use std::process::Output;

/// Run `git` and return its raw [`Output`]; does not check the exit status.
fn output(repo: Option<&Path>, args: &[&str], context: &str) -> Result<Output, EngineError> {
    command(repo)
        .args(args)
        .output()
        .map_err(|source| run::spawn_error(context, source))
}

/// Run a `git` that reaches no network, and fail with [`EngineError::CommandFailed`] on a
/// non-zero exit.
pub(crate) fn checked(
    repo: Option<&Path>,
    args: &[&str],
    context: &str,
) -> Result<Output, EngineError> {
    run::success(output(repo, args, context)?, context)
}

/// Trimmed stdout of a successful `git` command.
pub(crate) fn stdout_of(out: Output) -> String {
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// The current commit of a checkout.
pub fn rev_parse_head(repo: &Path) -> Result<String, EngineError> {
    let ctx = format!("rev-parse HEAD in {}", repo.display());
    checked(Some(repo), &["rev-parse", "HEAD"], &ctx).map(stdout_of)
}

/// True when the worktree has no staged or unstaged changes (no tracked-file
/// modifications and no untracked files) *and* no `git am`/rebase is in progress —
/// safe to apply and reset around.
///
/// A leftover `rebase-apply` from a failed `am --abort` is **not** reported by
/// `status --porcelain`, so it is checked directly: without this, the next apply
/// would fail deep inside `git am` far from the real cause.
///
/// The state dirs are looked up under `git rev-parse --absolute-git-dir` rather than
/// `<repo>/.git`, because in a linked worktree or a submodule `.git` is a *file*
/// pointing at the real gitdir. Joining onto it would name a path that never exists,
/// and the in-progress check would answer "clean" for every such checkout — the
/// silent half of a check whose whole point is to be loud. A `patches` checkout kept
/// as a worktree is an ordinary way to co-develop two series at once.
pub(crate) fn is_clean(repo: &Path) -> Result<bool, EngineError> {
    let ctx = format!("status in {}", repo.display());
    let out = checked(Some(repo), &["status", "--porcelain"], &ctx)?;
    if !out.stdout.is_empty() {
        return Ok(false);
    }
    let ctx = format!("rev-parse --absolute-git-dir in {}", repo.display());
    let git_dir = PathBuf::from(stdout_of(checked(
        Some(repo),
        &["rev-parse", "--absolute-git-dir"],
        &ctx,
    )?));
    // An in-progress `git am` (`rebase-apply`) or rebase (`rebase-merge`) leaves
    // these state dirs behind; either means the tree is not safe to apply onto.
    let in_progress =
        git_dir.join("rebase-apply").exists() || git_dir.join("rebase-merge").exists();
    Ok(!in_progress)
}

/// Whether `repo` has a file under `paths` that git does not track and does not
/// ignore. `None` is a read that failed.
///
/// The complement of [`tracked_changes`] for a tree whose untracked files are input.
/// A config tree is one. Its loader collects layer files and overlay trees by walking
/// directories. A new file under a device's `overlay/` therefore ships in the image
/// while `git diff` sees nothing. An ignored file is excluded the way `git status`
/// excludes it. That keeps a build's own output under an ignored `build/` out of the
/// answer.
///
/// Three-valued for the reason [`tracked_changes`] is: a listing that failed is not an
/// empty one.
pub fn has_untracked(repo: &Path, paths: &[&str]) -> Option<bool> {
    let ctx = format!("ls-files --others in {}", repo.display());
    let mut args = vec!["ls-files", "--others", "--exclude-standard", "-z", "--"];
    args.extend_from_slice(paths);
    let out = output(Some(repo), &args, &ctx).ok()?;
    out.status.success().then_some(!out.stdout.is_empty())
}

/// Whether `repo` contains `commit` as a commit object.
///
/// The question a read-only query over a *historical* pin has to ask first. A checkout
/// at one commit need not contain another. Asking for a blob under a commit that is not
/// there fails deep inside the read rather than at its premise.
///
/// Best-effort: a path that is not a repository at all returns `false`, since from the
/// caller's side that is the same situation.
pub fn has_commit(repo: &Path, commit: &str) -> bool {
    output(
        Some(repo),
        &["cat-file", "-e", &format!("{commit}^{{commit}}")],
        "cat-file -e",
    )
    .is_ok_and(|out| out.status.success())
}

/// The contents of `path` at `commit`, or `None` when the commit does not contain it.
///
/// Reads out of the object store rather than the worktree. A query about a historical
/// pin therefore does not need a checkout at that commit, and cannot disturb one.
/// A file absent at that commit is `None` rather than an error: for a series that
/// did not exist yet, absence is the answer.
pub fn show_file(repo: &Path, commit: &str, path: &str) -> Option<String> {
    let out = output(
        Some(repo),
        &["show", &format!("{commit}:{path}")],
        "show <commit>:<path>",
    )
    .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The top level of the git work tree `path` is in, or `None` when it is in none.
pub fn toplevel(path: &Path) -> Option<std::path::PathBuf> {
    let out = output(
        Some(path),
        &["rev-parse", "--show-toplevel"],
        "rev-parse --show-toplevel",
    )
    .ok()?;
    out.status
        .success()
        .then(|| std::path::PathBuf::from(stdout_of(out)))
}

/// Every path whose content differs between `rev` and the working tree of `repo`,
/// relative to the repository root, sorted.
///
/// Staged and unstaged edits both count, and so does a file git does not track and does
/// not ignore. A config tree's loader walks directories, so an untracked overlay file
/// is input the moment it exists. A rename is reported as its two paths, a deletion and
/// an addition. A build that read the old path and one that reads the new one were
/// each changed.
///
/// # Errors
///
/// [`EngineError::CommandFailed`] when `rev` matches no commit, or `repo` is not a
/// repository.
pub fn changed_paths(repo: &Path, rev: &str) -> Result<Vec<String>, EngineError> {
    let tracked = checked(
        Some(repo),
        &["diff", "--name-only", "--no-renames", "-z", rev, "--"],
        &format!("diff --name-only {rev} in {}", repo.display()),
    )?;
    let untracked = checked(
        Some(repo),
        &["ls-files", "--others", "--exclude-standard", "-z"],
        &format!("ls-files --others in {}", repo.display()),
    )?;
    let mut paths: Vec<String> = tracked
        .stdout
        .split(|b| *b == 0)
        .chain(untracked.stdout.split(|b| *b == 0))
        .filter(|p| !p.is_empty())
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .collect();
    paths.sort();
    paths.dedup();
    Ok(paths)
}

/// Which of `paths` have different contents at the commits `from` and `to` of `repo`, a
/// path that only one of them has included.
///
/// Read out of the object store with one `git diff`, so the cost does not grow with the
/// number of paths and no checkout is needed.
///
/// # Errors
///
/// [`EngineError::CommandFailed`] when the repository lacks a commit.
pub(crate) fn paths_differing(
    repo: &Path,
    from: &str,
    to: &str,
    paths: &[String],
) -> Result<std::collections::BTreeSet<String>, EngineError> {
    if paths.is_empty() {
        // An empty pathspec is the whole tree.
        return Ok(Default::default());
    }
    let mut args = vec!["--literal-pathspecs", "diff", "--name-only", "--no-renames"];
    args.extend(["-z", from, to, "--"]);
    args.extend(paths.iter().map(String::as_str));
    let context = format!("diff {from} {to} in {}", repo.display());
    let out = checked(Some(repo), &args, &context)?;
    Ok(out
        .stdout
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .collect())
}

/// Whether `ancestor` is an ancestor of (or equal to) `descendant` in `repo`,
/// via `git merge-base --is-ancestor`. `None` when the relationship cannot be
/// determined — e.g. a commit absent from the local object store — so callers
/// decorating an error can degrade to generic wording instead of masking it.
fn is_ancestor(repo: &Path, ancestor: &str, descendant: &str) -> Option<bool> {
    let out = output(
        Some(repo),
        &["merge-base", "--is-ancestor", ancestor, descendant],
        "merge-base --is-ancestor",
    )
    .ok()?;
    match out.status.code() {
        Some(0) => Some(true),
        Some(1) => Some(false),
        _ => None,
    }
}

/// Classify how a checkout's HEAD (`actual`) relates to a locked pin
/// (`expected`), for [`PinRelation`]-driven remedy wording. Best-effort: any
/// git failure resolves to [`PinRelation::Unknown`] rather than replacing the
/// pin-mismatch error this decorates.
pub(crate) fn pin_relation(repo: &Path, expected: &str, actual: &str) -> PinRelation {
    match is_ancestor(repo, expected, actual) {
        Some(true) => PinRelation::Ahead,
        _ => match is_ancestor(repo, actual, expected) {
            Some(true) => PinRelation::Behind,
            _ => PinRelation::Unknown,
        },
    }
}

/// A throwaway committer identity, supplied inline to every `git am` invocation
/// without touching the repo config.
///
/// Needed by `am --abort` as much as by `am --3way`: the abort unwinds the commits an
/// interrupted apply made, and git refuses the whole command without an identity. A
/// host with no global `user.email` would otherwise fail the abort and leave
/// `.git/rebase-apply` behind, which [`is_clean`] reports as dirty forever — so these
/// args belong to one constant rather than to each call site.
const AM_IDENTITY: [&str; 4] = [
    "-c",
    "user.email=build@boot2deb",
    "-c",
    "user.name=boot2deb verify",
];

/// Apply one patch with `git am --3way`, returning the raw [`Output`] so the
/// caller can distinguish a clean apply from a conflict.
///
/// The commit it makes takes its committer date from the patch's own `Date:`, and its
/// committer from [`AM_IDENTITY`]. The patched tree's `HEAD` is therefore the same
/// commit on every build of the same base and series. A build that records its tree's
/// commit, as the .NET SDK does in an assembly's informational version and FFmpeg does
/// in its version string, records the same one each time.
pub(crate) fn am_3way(repo: &Path, patch: &Path) -> Result<Output, EngineError> {
    command(Some(repo))
        .args(AM_IDENTITY)
        .args(["am", "--3way", "--committer-date-is-author-date"])
        .arg(patch)
        .output()
        .map_err(|source| run::spawn_error(&format!("am {}", patch.display()), source))
}

/// Abort an in-progress `git am`, returning whether the abort succeeded.
///
/// Best-effort by design — callers invoke it while already holding the error that
/// matters, and a failed abort must not displace it. The return value lets a caller
/// responsible for the checkout (a commit-addressed cache tree) escalate to a harder
/// cleanup instead of leaving the tree wedged.
/// A `false` return also covers "there was nothing to abort", which is the ordinary
/// answer on a clean tree — so it means "the tree may still be mid-apply", not "the
/// tree is wedged". Ask [`is_clean`] for that.
pub(crate) fn am_abort(repo: &Path) -> bool {
    let mut args: Vec<&str> = AM_IDENTITY.to_vec();
    args.extend(["am", "--abort"]);
    output(Some(repo), &args, "am --abort")
        .map(|out| out.status.success())
        .unwrap_or(false)
}

/// Remove everything the checked-out commit does not contain: untracked files and
/// directories, the ones an ignore rule covers, and nested repositories.
///
/// With [`reset_hard`], the tree is then the commit and nothing else. An ignored file
/// matters as much as any other: a `.config` or an object file that a build left is
/// ignored, and the next build reads it. [`is_clean`] does not see one.
pub(crate) fn clean_untracked(repo: &Path) -> Result<(), EngineError> {
    let ctx = format!("clean -ffdxq in {}", repo.display());
    checked(Some(repo), &["clean", "-ffdxq"], &ctx).map(|_| ())
}

/// Make the directory `dir` of `repo`, relative to its root, what `HEAD` has there: every
/// file of the commit as it was, and nothing else, ignored files included. The rest of the
/// tree is left alone.
pub(crate) fn restore_dir(repo: &Path, dir: &Path) -> Result<(), EngineError> {
    let dir = dir.display().to_string();
    let ctx = format!("restore {dir} in {}", repo.display());
    checked(Some(repo), &["clean", "-ffdxq", "--", &dir], &ctx)?;
    checked(Some(repo), &["checkout", "-q", "HEAD", "--", &dir], &ctx).map(|_| ())
}

/// The committer timestamp (Unix seconds) of `commit` in `repo`, for a
/// deterministic `SOURCE_DATE_EPOCH`.
///
/// Reads the *locked base* commit explicitly — not HEAD, which after `git am`
/// is a patch commit stamped at build time and so differs every run. The base
/// commit object is still reachable by sha after patches apply, so its committer
/// date is a stable per-lock timestamp.
pub(crate) fn commit_epoch(repo: &Path, commit: &str) -> Result<u64, EngineError> {
    let ctx = format!("show -s --format=%ct {commit}");
    let out = checked(Some(repo), &["show", "-s", "--format=%ct", commit], &ctx)?;
    let text = stdout_of(out);
    text.parse::<u64>().map_err(|_| {
        let why = format!("could not parse committer epoch from '{text}'");
        run::failure(&ctx, None, why)
    })
}

/// The repository URL and the commit that `repo`'s `HEAD` records for the submodule at
/// `path`.
///
/// # Errors
///
/// [`EngineError::CommandFailed`] when `HEAD` has no entry at `path`, or `.gitmodules`
/// gives none of its sections that path.
pub(crate) fn submodule(repo: &Path, path: &str) -> Result<(String, String), EngineError> {
    let context = format!("read submodule {path} of {}", repo.display());
    let config = |args: &[&str]| {
        let args = [&["config", "--file", ".gitmodules"], args].concat();
        checked(Some(repo), &args, &context).map(stdout_of)
    };
    let commit = checked(
        Some(repo),
        &["rev-parse", "--verify", &format!("HEAD:{path}")],
        &context,
    )
    .map(stdout_of)?;
    let paths = config(&["--get-regexp", r"^submodule\..*\.path$"])?;
    let section = paths
        .lines()
        .filter_map(|line| line.split_once(' '))
        .find(|(_, value)| *value == path)
        .and_then(|(key, _)| key.strip_suffix(".path"))
        .ok_or_else(|| run::failure(&context, None, "not in .gitmodules".into()))?;
    Ok((config(&["--get", &format!("{section}.url")])?, commit))
}

/// The commits that the tree of `commit` records for its submodules, in path order.
pub(crate) fn gitlinks(repo: &Path, commit: &str) -> Result<Vec<String>, EngineError> {
    let context = format!("list the submodules of {commit} in {}", repo.display());
    let listing = checked(Some(repo), &["ls-tree", "-r", commit], &context).map(stdout_of)?;
    Ok(listing
        .lines()
        .filter_map(|line| line.strip_prefix("160000 commit ")?.split('\t').next())
        .map(str::to_string)
        .collect())
}

/// Reset a checkout hard to `commit`, discarding any applied patches.
pub(crate) fn reset_hard(repo: &Path, commit: &str) -> Result<(), EngineError> {
    let ctx = format!("reset --hard {commit}");
    checked(Some(repo), &["reset", "--hard", commit], &ctx).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testrepo::TestRepo;

    /// An untracked file counts only under the paths asked about, and never when git
    /// ignores it.
    #[test]
    fn an_untracked_file_counts_only_under_the_paths_asked_about() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = TestRepo::init(tmp.path());
        repo.write("devices/board.toml", "x");
        repo.write(".gitignore", "/build\n");
        repo.commit("one");
        assert_eq!(has_untracked(repo.path(), &["devices"]), Some(false));

        // A scratch file elsewhere, and a build's own output under an ignored path.
        repo.write("notes.txt", "x");
        repo.write("build/devices", "x");
        assert_eq!(has_untracked(repo.path(), &["devices"]), Some(false));

        // A new overlay file is input the moment it exists.
        repo.write("devices/board/overlay/etc/motd", "x");
        assert_eq!(has_untracked(repo.path(), &["devices"]), Some(true));
        assert_eq!(
            tracked_changes(repo.path(), &[]),
            Some(false),
            "and git diff alone does not see it"
        );
    }

    /// Every read keeps a failed read apart from a clean tree, and the listing includes
    /// what git ignores under the paths asked about, and only there.
    #[test]
    fn the_reads_answer_none_on_failure_and_the_listing_includes_ignored_files() {
        let tmp = tempfile::tempdir().unwrap();
        let fixture = TestRepo::init(&tmp.path().join("repo"));
        let repo = fixture.path();
        fixture.write("crates/cli/src/main.rs", "fn main() {}");
        fixture.write(".gitignore", "/target\n*.gen.rs\n");
        fixture.commit("one");
        assert_eq!(tracked_changes(repo, &["crates"]), Some(false));
        assert_eq!(untracked_files(repo, &["crates"]), Some(vec![]));

        // Ignored output outside the paths asked about is not listed.
        fixture.write("target/debug/boot2deb", "x");
        assert_eq!(untracked_files(repo, &["crates"]), Some(vec![]));
        // An ignored file under them is, where the ignore-aware form skips it.
        fixture.write("crates/cli/src/table.gen.rs", "x");
        assert_eq!(
            untracked_files(repo, &["crates"]),
            Some(vec!["crates/cli/src/table.gen.rs".to_string()])
        );
        assert_eq!(has_untracked(repo, &["crates"]), Some(false));

        fixture.write("crates/cli/src/main.rs", "fn main() { }");
        assert_eq!(tracked_changes(repo, &["crates"]), Some(true));

        // A `.git` that git cannot read gives no answer, never "clean".
        let broken = tmp.path().join("broken");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join(".git"), "").unwrap();
        assert_eq!(tracked_changes(&broken, &["crates"]), None);
        assert_eq!(untracked_files(&broken, &["crates"]), None);
        assert_eq!(has_untracked(&broken, &["crates"]), None);

        // Nor does a checkout whose `HEAD` reads but whose index does not, which is
        // the case a caller that has already read the commit meets.
        fixture.write(".git/index", "garbage");
        assert_eq!(tracked_changes(repo, &["crates"]), None);
        assert_eq!(has_untracked(repo, &["crates"]), None);
        assert_eq!(untracked_files(repo, &["crates"]), None);
    }

    #[test]
    fn pin_relation_classifies_ahead_behind_and_unknown() {
        // Two commits, parent -> child. HEAD relative to a pin at the parent is Ahead;
        // relative to a pin at the child it is Behind; a commit git does not hold is
        // Unknown.
        let tmp = tempfile::tempdir().unwrap();
        let repo = TestRepo::init(tmp.path());
        let parent = repo.commit("one");
        let child = repo.commit("two");
        let relation = |pin: &str, head: &str| pin_relation(repo.path(), pin, head);

        // HEAD (child) has commits past the pin (parent): the lock is behind the work.
        assert_eq!(relation(&parent, &child), PinRelation::Ahead);
        // HEAD (parent) is an ancestor of the pin (child): a stale checkout.
        assert_eq!(relation(&child, &parent), PinRelation::Behind);
        // A pin the local object store does not hold cannot be classified.
        let absent = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(relation(absent, &child), PinRelation::Unknown);
    }

    /// The in-progress check has to survive a linked worktree, where `.git` is a file
    /// pointing at the real gitdir rather than a directory. Under the naive
    /// `<repo>/.git/rebase-apply` join it silently reports "clean" there, which is the
    /// one result this check exists to prevent.
    #[test]
    fn an_in_progress_am_is_seen_in_a_linked_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let main = TestRepo::init(&tmp.path().join("main"));
        main.write("f", "one\n");
        main.commit("one");

        let linked = tmp.path().join("linked");
        main.git(&["worktree", "add", "-q", "-b", "side", "../linked"]);
        assert!(linked.join(".git").is_file(), "a worktree's .git is a file");
        assert!(is_clean(&linked).unwrap());

        // The state dir a failed `git am` leaves behind, in the worktree's *real*
        // gitdir — which is under the main repo, not at `linked/.git/`.
        let git_dir = main.path().join(".git/worktrees/linked");
        std::fs::create_dir_all(git_dir.join("rebase-apply")).unwrap();
        assert!(
            !is_clean(&linked).unwrap(),
            "an in-progress am in a linked worktree must not read as clean"
        );

        // And the ordinary checkout still works the same way.
        assert!(is_clean(main.path()).unwrap());
        std::fs::create_dir_all(main.path().join(".git/rebase-merge")).unwrap();
        assert!(!is_clean(main.path()).unwrap());
    }

    #[test]
    fn changed_paths_reports_edits_staged_or_not_and_untracked_files() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = TestRepo::init(tmp.path());
        repo.write("devices/a.toml", "a = 1\n");
        repo.write("devices/b.toml", "b = 1\n");
        repo.write(".gitignore", "/build\n");
        let base = repo.commit("c");

        repo.write("devices/a.toml", "a = 2\n");
        repo.git(&["mv", "devices/b.toml", "devices/c.toml"]);
        repo.write("devices/new.toml", "n = 1\n");
        repo.write("build/out.img", "ignored");

        assert_eq!(
            changed_paths(repo.path(), &base).unwrap(),
            [
                "devices/a.toml",
                "devices/b.toml",
                "devices/c.toml",
                "devices/new.toml"
            ]
        );
        assert!(changed_paths(repo.path(), "no-such-rev").is_err());
        assert_eq!(
            toplevel(&repo.path().join("devices"))
                .unwrap()
                .canonicalize()
                .unwrap(),
            repo.path().canonicalize().unwrap()
        );
    }

    #[test]
    fn a_submodule_is_read_from_the_commit_and_the_section_with_its_path() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = TestRepo::init(tmp.path());
        // A section's name need not be its path.
        repo.write(
            ".gitmodules",
            "[submodule \"other\"]\n\tpath = contrib/other\n\turl = https://x.invalid/other\n\
             [submodule \"dtc\"]\n\tpath = contrib/dtc\n\turl = https://x.invalid/dtc.git\n",
        );
        let recorded = "0123456789".repeat(4);
        let entry = format!("160000,{recorded},contrib/dtc");
        repo.git(&["add", ".gitmodules"]);
        repo.git(&["update-index", "--add", "--cacheinfo", &entry]);
        repo.git(&["commit", "-qm", "submodules"]);
        assert_eq!(
            submodule(repo.path(), "contrib/dtc").unwrap(),
            ("https://x.invalid/dtc.git".to_string(), recorded)
        );
        assert!(submodule(repo.path(), "contrib/other").is_err());
        assert!(submodule(repo.path(), "contrib").is_err());
    }

    #[test]
    fn only_the_paths_asked_about_are_compared_between_two_commits() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = TestRepo::init(tmp.path());
        for path in ["a.patch", "b.patch", "gone.patch", "[ab].patch"] {
            repo.write(path, "one");
        }
        let from = repo.commit("one");
        repo.write("a.patch", "two");
        repo.write("b.patch", "two");
        repo.git(&["rm", "-q", "gone.patch"]);
        let to = repo.commit("two");
        let ask = |paths: &[&str]| {
            let paths: Vec<String> = paths.iter().map(|p| p.to_string()).collect();
            let found = paths_differing(repo.path(), &from, &to, &paths).unwrap();
            found.into_iter().collect::<Vec<_>>()
        };
        assert_eq!(ask(&["a.patch", "gone.patch"]), ["a.patch", "gone.patch"]);
        // A name with glob characters is that name.
        assert!(ask(&["[ab].patch"]).is_empty());
        assert!(ask(&[]).is_empty());
    }

    /// A cleaned tree is the committed one: files the repository ignores go too, and a
    /// nested checkout with them. A build's objects are exactly the ignored files.
    #[test]
    fn clean_untracked_removes_ignored_files_and_nested_repositories() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = TestRepo::init(tmp.path());
        repo.write(".gitignore", "*.o\n/out\n");
        repo.write("a.c", "int a;\n");
        repo.commit("base");
        repo.write("a.o", "object");
        repo.write("new.c", "int b;\n");
        TestRepo::init(&repo.path().join("out/nested")).commit("nested");

        clean_untracked(repo.path()).unwrap();
        let mut left: Vec<_> = std::fs::read_dir(repo.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, [".git", ".gitignore", "a.c"]);
    }
}
