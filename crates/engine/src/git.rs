//! Thin `git` shell-out helpers shared by the verify gate and the pin resolver.
//!
//! Reimplementing `git am --3way` or remote ref resolution in Rust is not worth
//! it, so these wrap the system `git`. Output parsing that has real logic, such as
//! peeling an annotated tag to its commit, is factored into a pure function
//! (`pick_commit`). That keeps it unit-testable without a network.
//!
//! Every `git` this crate runs is constructed by one `command` helper, which
//! neutralizes the build host's git configuration. See it for why.

use crate::error::{EngineError, PinRelation};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// The variables that point git at a repository, or change what it reads from one.
///
/// Every name `git rev-parse --local-env-vars` prints is here, which a test holds against
/// the host's own git. The last five are not on that list: `GIT_TEMPLATE_DIR` puts hooks
/// into a repository `init` or `clone` creates, `GIT_NAMESPACE` renames a remote's refs,
/// `GIT_ATTR_SOURCE` supplies attributes from another tree, and the other two change
/// what `diff` prints.
const REPOSITORY_ENV: [&str; 20] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
    "GIT_TEMPLATE_DIR",
    "GIT_NAMESPACE",
    "GIT_ATTR_SOURCE",
    "GIT_EXTERNAL_DIFF",
    "GIT_DIFF_OPTS",
];

/// The variables that name a commit's author, its committer and their dates.
const IDENTITY_ENV: [&str; 6] = [
    "GIT_AUTHOR_NAME",
    "GIT_AUTHOR_EMAIL",
    "GIT_AUTHOR_DATE",
    "GIT_COMMITTER_NAME",
    "GIT_COMMITTER_EMAIL",
    "GIT_COMMITTER_DATE",
];

/// A `git` command with the build host's git configuration neutralized: no
/// `/etc/gitconfig`, no `~/.gitconfig`, no `$XDG_CONFIG_HOME/git/config`, no
/// `/etc/gitattributes`, and no config injected through the environment.
///
/// **Every** `git` the engine runs comes from here, because host config is build
/// input. The one that decides it is `url.<base>.insteadOf`: it silently rewrites a
/// remote URL, so a host with one would fetch the pinned commit from a *different
/// remote than the lock records* — the precise input the lock exists to fix, redirected
/// with nothing in the build to report it. `core.hooksPath` (arbitrary code on
/// `clone`/`checkout`), `am.threeWay` and `apply.whitespace` (which decide whether a
/// patch applies and how), `core.attributesFile` and a system `gitattributes` (which
/// can rewrite line endings in a checked-out kernel tree), and `safe.directory` are the
/// same class. This mirrors the build sandbox's `base_env(false)` posture — the
/// environment a build runs in is declared here, not inherited — and the pure-Rust
/// clone in [`crate::patchfetch`] isolates `gix` for the same reason.
///
/// **The files are not the whole of it.** `GIT_CONFIG_COUNT` with its
/// `GIT_CONFIG_KEY_<n>`/`GIT_CONFIG_VALUE_<n>` pairs, and `GIT_CONFIG_PARAMETERS`, are
/// honored regardless of `GIT_CONFIG_NOSYSTEM` and `GIT_CONFIG_GLOBAL` — so a host or a
/// CI wrapper setting either can inject the very `insteadOf` the paragraph above says
/// cannot reach a fetch. Both are removed. Dropping the count is sufficient for the
/// numbered form: git reads the pairs only up to it.
///
/// **Nor is configuration.** Git sets `GIT_DIR` and its companions for a hook and for
/// `rebase --exec` in a linked worktree, and they win over `-C`. A command that inherited
/// them would run in the operator's own repository, and a cache tree's `reset --hard`
/// would discard work there. Every variable in [`REPOSITORY_ENV`] is removed for that
/// reason, and every one in [`IDENTITY_ENV`] because it wins over the `user.*` settings
/// a patched tree's commit takes its identity from.
///
/// `LC_ALL=C` because the engine reads git's output. The clone retry in
/// [`crate::build`] classifies a failure as transient by matching English markers in
/// stderr, and on a localized host every transient network failure would otherwise
/// become a hard one. Nothing that parses git output wants a translated string.
///
/// Transport settings are the deliberate cost. A host whose `~/.gitconfig` contains
/// `http.proxy` must express it as `http_proxy`/`https_proxy` in the environment,
/// which git still reads; credentials for a private source likewise. Config that
/// changes *what is fetched* cannot be honored without giving up the guarantee.
///
/// `repo` roots the command in a checkout via `-C`.
pub(crate) fn command(repo: Option<&Path>) -> Command {
    let mut cmd = Command::new("git");
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("LC_ALL", "C");
    for name in REPOSITORY_ENV.iter().chain(&IDENTITY_ENV) {
        cmd.env_remove(name);
    }
    if let Some(r) = repo {
        cmd.arg("-C").arg(r);
    }
    cmd
}

/// Run `git` and return its raw [`Output`]; does not check the exit status.
fn run(repo: Option<&Path>, args: &[&str], context: &str) -> Result<Output, EngineError> {
    command(repo)
        .args(args)
        .output()
        .map_err(|source| EngineError::GitSpawn {
            context: context.to_string(),
            source,
        })
}

/// Run `git` and fail with [`EngineError::GitFailed`] on a non-zero exit.
fn checked(repo: Option<&Path>, args: &[&str], context: &str) -> Result<Output, EngineError> {
    let out = run(repo, args, context)?;
    if out.status.success() {
        Ok(out)
    } else {
        Err(EngineError::GitFailed {
            context: context.to_string(),
            status: out.status.code(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        })
    }
}

/// Trimmed stdout of a successful `git` command.
fn stdout_of(out: Output) -> String {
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

/// Whether `repo`'s tracked content under `paths` differs from `HEAD`, staged or not.
/// `None` is a read that failed.
///
/// This is the *identity* notion of dirty, asking whether a commit still describes what
/// is on disk. It is deliberately narrower than this module's `is_clean`.
///
/// Untracked files are not counted. A caller whose untracked files are input asks
/// [`has_untracked`] or [`untracked_files`] as well, under the paths it reads. A scratch
/// file beside a config tree must not make an otherwise-identified build report itself
/// unidentifiable. `is_clean` is for a different question for a different caller. It
/// refuses untracked files and in-progress `am`/rebase state, because it guards a tree
/// about to be patched and reset.
///
/// `paths` narrows the question to the part of the tree the caller's identity depends
/// on. An empty `paths` asks about the whole checkout. Scoping matters where one repo
/// contains both a program and its data. Editing a device `.toml` does not change a
/// compiled binary. A check about the binary that returned "dirty" for it would fire on
/// ordinary work.
///
/// Three-valued because every caller records an identity, and a stamp that says "clean"
/// because git failed records a commit nobody checked against the tree. `git diff
/// --quiet` exits 1 for differences and 0 for none. Any other exit, such as 128 for
/// "not a repository" or a corrupt index, is `None`, as is a git that does not spawn.
pub fn tracked_changes(repo: &Path, paths: &[&str]) -> Option<bool> {
    let ctx = format!("diff --quiet HEAD in {}", repo.display());
    let mut args = vec!["diff", "--quiet", "HEAD"];
    if !paths.is_empty() {
        args.push("--");
        args.extend_from_slice(paths);
    }
    match run(Some(repo), &args, &ctx).ok()?.status.code() {
        Some(0) => Some(false),
        Some(1) => Some(true),
        _ => None,
    }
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
    let out = run(Some(repo), &args, &ctx).ok()?;
    out.status.success().then_some(!out.stdout.is_empty())
}

/// Every file under `paths` that `repo` does not track, *ignored files included*, as
/// paths relative to the repository root. `None` is a read that failed.
///
/// [`has_untracked`] skips what git ignores, which suits a tree whose ignored files are
/// output. This listing is for a caller that decides for itself which untracked files
/// matter. An ignore rule says what is not committed, never what is not read: an
/// ignored source file still compiles once a tracked module declares it. An empty
/// `paths` lists the whole checkout.
pub fn untracked_files(repo: &Path, paths: &[&str]) -> Option<Vec<String>> {
    let ctx = format!("ls-files --others in {}", repo.display());
    let mut args = vec!["ls-files", "--others", "-z", "--"];
    args.extend_from_slice(paths);
    let out = run(Some(repo), &args, &ctx).ok()?;
    out.status.success().then(|| {
        out.stdout
            .split(|&b| b == 0)
            .filter(|f| !f.is_empty())
            .map(|f| String::from_utf8_lossy(f).into_owned())
            .collect()
    })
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
    run(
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
    let out = run(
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
    let out = run(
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
/// [`EngineError::GitFailed`] when `rev` matches no commit, or `repo` is not a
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

/// The object id of `path` at `commit`, or `None` when the commit does not contain it.
///
/// Comparing two blob ids is how two revisions of one file are told apart without
/// reading either, since git already content-addresses them. Equal ids are equal bytes.
pub fn blob_id(repo: &Path, commit: &str, path: &str) -> Option<String> {
    let out = run(
        Some(repo),
        &["rev-parse", &format!("{commit}:{path}")],
        "rev-parse <commit>:<path>",
    )
    .ok()?;
    out.status.success().then(|| stdout_of(out))
}

/// Whether `ancestor` is an ancestor of (or equal to) `descendant` in `repo`,
/// via `git merge-base --is-ancestor`. `None` when the relationship cannot be
/// determined — e.g. a commit absent from the local object store — so callers
/// decorating an error can degrade to generic wording instead of masking it.
fn is_ancestor(repo: &Path, ancestor: &str, descendant: &str) -> Option<bool> {
    let out = run(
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

/// Resolve a tag/branch/ref on a remote to its exact commit, peeling annotated
/// tags. A value that is already a full 40-hex commit is canonicalized to lowercase
/// and returned. That is the form git's own `rev-parse HEAD` emits, so the build
/// stage's `HEAD == pinned` check passes even for an uppercase sha a user pins.
///
/// The query has 60 seconds to answer. A remote that accepts the connection and then
/// says nothing is therefore an [`EngineError::GitFailed`] rather than a hang. That
/// covers every transport, where git's own low-speed abort covers only http. The command is
/// also told never to
/// prompt, since a prompt would use that time up with nobody to answer it.
pub fn resolve_ref(url: &str, reference: &str) -> Result<String, EngineError> {
    resolve_ref_within(url, reference, crate::sources::HISTORY_TIMEOUT)
}

/// [`resolve_ref`] with its time limit as an argument.
fn resolve_ref_within(
    url: &str,
    reference: &str,
    timeout: std::time::Duration,
) -> Result<String, EngineError> {
    use crate::sources::Bounded;
    if boot2deb_core::sources::is_full_sha(reference) {
        return Ok(boot2deb_core::sources::normalize_ref(reference));
    }
    // A URL beginning with `-` would be read as an option by `git ls-remote`.
    crate::build::reject_optionlike("source", url)?;
    // Query the peeled tag, the tag object, and a branch in one round-trip; the
    // peeled form (`^{}`) is what dereferences an annotated tag to its commit.
    let peeled = format!("refs/tags/{reference}^{{}}");
    let tag = format!("refs/tags/{reference}");
    let head = format!("refs/heads/{reference}");
    let ctx = format!("ls-remote {url} {reference}");
    let mut cmd = command(None);
    crate::build::bound_git_network(&mut cmd);
    // `--end-of-options` keeps the URL positional from being parsed as a flag.
    cmd.args(["ls-remote", "--end-of-options", url, &peeled, &tag, &head])
        .env("GIT_TERMINAL_PROMPT", "0");
    let out = match crate::sources::run_bounded(cmd, timeout) {
        Bounded::Ok(out) if out.status.success() => out,
        Bounded::Ok(out) => {
            return Err(EngineError::GitFailed {
                context: ctx,
                status: out.status.code(),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            })
        }
        Bounded::TimedOut => {
            return Err(EngineError::GitFailed {
                context: ctx,
                status: None,
                stderr: format!("no answer within {}s", timeout.as_secs()),
            })
        }
        Bounded::Spawn(source) => {
            return Err(EngineError::GitSpawn {
                context: ctx,
                source,
            })
        }
    };
    pick_commit(&String::from_utf8_lossy(&out.stdout), reference).ok_or_else(|| {
        EngineError::RefNotFound {
            url: url.to_string(),
            reference: reference.to_string(),
        }
    })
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
        .map_err(|source| EngineError::GitSpawn {
            context: format!("am {}", patch.display()),
            source,
        })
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
    run(Some(repo), &args, "am --abort")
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
    text.parse::<u64>().map_err(|_| EngineError::GitFailed {
        context: ctx,
        status: None,
        stderr: format!("could not parse committer epoch from '{text}'"),
    })
}

/// Reset a checkout hard to `commit`, discarding any applied patches.
pub(crate) fn reset_hard(repo: &Path, commit: &str) -> Result<(), EngineError> {
    let ctx = format!("reset --hard {commit}");
    checked(Some(repo), &["reset", "--hard", commit], &ctx).map(|_| ())
}

/// Pick the commit for `reference` from `git ls-remote` output, preferring the
/// peeled annotated-tag line (`refs/tags/<ref>^{}`) over the tag object, and a
/// tag over a branch of the same name. Pure, so the peel precedence is testable.
fn pick_commit(stdout: &str, reference: &str) -> Option<String> {
    let peeled_ref = format!("refs/tags/{reference}^{{}}");
    let tag_ref = format!("refs/tags/{reference}");
    let head_ref = format!("refs/heads/{reference}");
    let (mut peeled, mut tag, mut head) = (None, None, None);
    for line in stdout.lines() {
        let Some((sha, name)) = line.split_once('\t') else {
            continue;
        };
        match name {
            n if n == peeled_ref => peeled = Some(sha.to_string()),
            n if n == tag_ref => tag = Some(sha.to_string()),
            n if n == head_ref => head = Some(sha.to_string()),
            _ => {}
        }
    }
    peeled.or(tag).or(head)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peels_annotated_tag_over_object() {
        // Annotated tag: ls-remote returns the tag object and the peeled commit.
        let out = "\
1111111111111111111111111111111111111111\trefs/tags/v7.1.1\n\
c9acdc466e9aa96352f658b9276aa8a45b8e817d\trefs/tags/v7.1.1^{}\n";
        assert_eq!(
            pick_commit(out, "v7.1.1").as_deref(),
            Some("c9acdc466e9aa96352f658b9276aa8a45b8e817d")
        );
    }

    #[test]
    fn lightweight_tag_uses_object_line() {
        // Lightweight tag: only the tag line, which already points at the commit.
        let out = "88dc2788777babfd6322fa655df549a019aa1e69\trefs/tags/v2026.04\n";
        assert_eq!(
            pick_commit(out, "v2026.04").as_deref(),
            Some("88dc2788777babfd6322fa655df549a019aa1e69")
        );
    }

    #[test]
    fn falls_back_to_branch() {
        let out = "abc1230000000000000000000000000000000000\trefs/heads/main\n";
        assert_eq!(
            pick_commit(out, "main").as_deref(),
            Some("abc1230000000000000000000000000000000000")
        );
    }

    #[test]
    fn unknown_ref_is_none() {
        assert_eq!(pick_commit("", "v9.9.9"), None);
    }

    #[test]
    fn full_sha_shape_is_recognized() {
        use boot2deb_core::sources::is_full_sha;
        assert!(is_full_sha("c9acdc466e9aa96352f658b9276aa8a45b8e817d"));
        // Uppercase is still sha-shaped; resolve_ref lowercases it before pinning.
        assert!(is_full_sha("C9ACDC466E9AA96352F658B9276AA8A45B8E817D"));
        assert!(!is_full_sha("v7.1.1"));
        assert!(!is_full_sha("c9acdc46")); // short
    }

    /// An untracked file counts only under the paths asked about, and never when git
    /// ignores it.
    #[test]
    fn an_untracked_file_counts_only_under_the_paths_asked_about() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        let git = |args: &[&str]| {
            assert!(Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(args)
                .output()
                .unwrap()
                .status
                .success());
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@boot2deb"]);
        git(&["config", "user.name", "t"]);
        std::fs::create_dir_all(repo.join("devices/board/overlay/etc")).unwrap();
        std::fs::write(repo.join("devices/board.toml"), "x").unwrap();
        std::fs::write(repo.join(".gitignore"), "/build\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "one"]);
        assert_eq!(has_untracked(repo, &["devices"]), Some(false));

        // A scratch file elsewhere, and a build's own output under an ignored path.
        std::fs::write(repo.join("notes.txt"), "x").unwrap();
        std::fs::create_dir_all(repo.join("build")).unwrap();
        std::fs::write(repo.join("build/devices"), "x").unwrap();
        assert_eq!(has_untracked(repo, &["devices"]), Some(false));

        // A new overlay file is input the moment it exists.
        std::fs::write(repo.join("devices/board/overlay/etc/motd"), "x").unwrap();
        assert_eq!(has_untracked(repo, &["devices"]), Some(true));
        assert_eq!(
            tracked_changes(repo, &[]),
            Some(false),
            "and git diff alone does not see it"
        );
    }

    /// Every read keeps a failed read apart from a clean tree, and the listing includes
    /// what git ignores under the paths asked about, and only there.
    #[test]
    fn the_reads_answer_none_on_failure_and_the_listing_includes_ignored_files() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join("crates/cli/src")).unwrap();
        let git = |args: &[&str]| {
            assert!(Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .output()
                .unwrap()
                .status
                .success());
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@boot2deb"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(repo.join("crates/cli/src/main.rs"), "fn main() {}").unwrap();
        std::fs::write(repo.join(".gitignore"), "/target\n*.gen.rs\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "one"]);
        assert_eq!(tracked_changes(&repo, &["crates"]), Some(false));
        assert_eq!(untracked_files(&repo, &["crates"]), Some(vec![]));

        // Ignored output outside the paths asked about is not listed.
        std::fs::create_dir_all(repo.join("target/debug")).unwrap();
        std::fs::write(repo.join("target/debug/boot2deb"), "x").unwrap();
        assert_eq!(untracked_files(&repo, &["crates"]), Some(vec![]));
        // An ignored file under them is, where the ignore-aware form skips it.
        std::fs::write(repo.join("crates/cli/src/table.gen.rs"), "x").unwrap();
        assert_eq!(
            untracked_files(&repo, &["crates"]),
            Some(vec!["crates/cli/src/table.gen.rs".to_string()])
        );
        assert_eq!(has_untracked(&repo, &["crates"]), Some(false));

        std::fs::write(repo.join("crates/cli/src/main.rs"), "fn main() { }").unwrap();
        assert_eq!(tracked_changes(&repo, &["crates"]), Some(true));

        // A `.git` that git cannot read gives no answer, never "clean".
        let broken = tmp.path().join("broken");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join(".git"), "").unwrap();
        assert_eq!(tracked_changes(&broken, &["crates"]), None);
        assert_eq!(untracked_files(&broken, &["crates"]), None);
        assert_eq!(has_untracked(&broken, &["crates"]), None);

        // Nor does a checkout whose `HEAD` reads but whose index does not, which is
        // the case a caller that has already read the commit meets.
        std::fs::write(repo.join(".git/index"), "garbage").unwrap();
        assert_eq!(tracked_changes(&repo, &["crates"]), None);
        assert_eq!(has_untracked(&repo, &["crates"]), None);
        assert_eq!(untracked_files(&repo, &["crates"]), None);
    }

    #[test]
    fn pin_relation_classifies_ahead_behind_and_unknown() {
        // Two commits in a real local repo: parent -> child. HEAD relative to a
        // pin at the parent is Ahead; relative to a pin at the child (after
        // checking out the parent) it is Behind; a commit git does not hold is
        // Unknown.
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        let git = |args: &[&str]| {
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(repo)
                    .args(args)
                    .output()
                    .unwrap()
                    .status
                    .success(),
                "git {args:?} failed"
            );
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@boot2deb"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(repo.join("f"), "one").unwrap();
        git(&["add", "f"]);
        git(&["commit", "-qm", "one"]);
        let parent = rev_parse_head(repo).unwrap();
        std::fs::write(repo.join("f"), "two").unwrap();
        git(&["add", "f"]);
        git(&["commit", "-qm", "two"]);
        let child = rev_parse_head(repo).unwrap();

        // HEAD (child) has commits past the pin (parent): the lock is behind the work.
        assert_eq!(pin_relation(repo, &parent, &child), PinRelation::Ahead);
        // HEAD (parent) is an ancestor of the pin (child): a stale checkout.
        assert_eq!(pin_relation(repo, &child, &parent), PinRelation::Behind);
        // A pin the local object store does not hold cannot be classified.
        let absent = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(pin_relation(repo, absent, &child), PinRelation::Unknown);
    }

    /// The build's `git` must not read the host's git configuration.
    ///
    /// Asserted against `url.<base>.insteadOf`, the setting that decides this: it
    /// rewrites a remote URL, so a host with one would fetch a pinned commit from a
    /// remote the lock does not name. A bare `git` is probed first as the positive
    /// control — without it the assertion below could pass because the fixture never
    /// took effect, not because [`command`] excluded it.
    #[test]
    fn the_host_git_config_does_not_reach_the_build() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join(".gitconfig"),
            "[url \"https://example.invalid/\"]\n\tinsteadOf = https://github.com/\n",
        )
        .unwrap();
        // A HOME with nothing else in it, and no XDG global config to confuse the
        // reading: whether the key is visible then depends only on the command.
        let probe = |mut cmd: Command| {
            cmd.env("HOME", home.path())
                .env_remove("XDG_CONFIG_HOME")
                .args(["config", "--get", "url.https://example.invalid/.insteadOf"])
                .output()
                .expect("spawn git")
        };
        assert!(
            probe(Command::new("git")).status.success(),
            "the fixture ~/.gitconfig was not read at all — the check below would be vacuous"
        );
        assert!(
            !probe(command(None)).status.success(),
            "the engine's git read the host's ~/.gitconfig; a `url.insteadOf` there would \
             redirect a locked source URL with nothing in the build to report it"
        );
    }

    /// The in-progress check has to survive a linked worktree, where `.git` is a file
    /// pointing at the real gitdir rather than a directory. Under the naive
    /// `<repo>/.git/rebase-apply` join it silently reports "clean" there, which is the
    /// one result this check exists to prevent.
    #[test]
    fn an_in_progress_am_is_seen_in_a_linked_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path().join("main");
        std::fs::create_dir_all(&main).unwrap();
        let git = |dir: &Path, args: &[&str]| {
            let out = command(Some(dir))
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
                .output()
                .expect("spawn git");
            assert!(out.status.success(), "git {args:?}: {out:?}");
        };
        git(&main, &["init", "-q", "-b", "main", "."]);
        std::fs::write(main.join("f"), "one\n").unwrap();
        git(&main, &["add", "f"]);
        git(&main, &["commit", "-qm", "one"]);

        let linked = tmp.path().join("linked");
        git(&main, &["worktree", "add", "-q", "-b", "side", "../linked"]);
        assert!(linked.join(".git").is_file(), "a worktree's .git is a file");
        assert!(is_clean(&linked).unwrap());

        // The state dir a failed `git am` leaves behind, in the worktree's *real*
        // gitdir — which is under the main repo, not at `linked/.git/`.
        let git_dir = tmp.path().join("main/.git/worktrees/linked");
        std::fs::create_dir_all(git_dir.join("rebase-apply")).unwrap();
        assert!(
            !is_clean(&linked).unwrap(),
            "an in-progress am in a linked worktree must not read as clean"
        );

        // And the ordinary checkout still works the same way.
        assert!(is_clean(&main).unwrap());
        std::fs::create_dir_all(main.join(".git/rebase-merge")).unwrap();
        assert!(!is_clean(&main).unwrap());
    }

    #[test]
    fn the_host_environment_cannot_configure_or_translate_a_command() {
        // The posture is the whole of `command`'s guarantee, so it is asserted as the
        // child's environment rather than inferred from a run: a host that sets
        // `GIT_CONFIG_COUNT` (honored regardless of `GIT_CONFIG_NOSYSTEM` and
        // `GIT_CONFIG_GLOBAL`) or `GIT_CONFIG_PARAMETERS` can otherwise inject the very
        // `url.<base>.insteadOf` that redirects a pinned fetch away from the lock's
        // own remote — and a localized host turns every transient clone failure into a
        // hard one, since the retry classifier matches English stderr.
        let cmd = command(None);
        let env: Vec<_> = cmd.get_envs().collect();
        let value = |k: &str| {
            env.iter()
                .find(|(key, _)| *key == std::ffi::OsStr::new(k))
                .map(|(_, v)| *v)
        };
        for removed in REPOSITORY_ENV.iter().chain(&IDENTITY_ENV).copied() {
            assert_eq!(
                value(removed),
                Some(None),
                "{removed} must be removed from the child environment"
            );
        }
        for (key, want) in [
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_ATTR_NOSYSTEM", "1"),
            ("LC_ALL", "C"),
        ] {
            assert_eq!(
                value(key),
                Some(Some(std::ffi::OsStr::new(want))),
                "{key} must be declared as {want}"
            );
        }
    }

    /// The list is git's to extend, so the host's git is asked for it.
    #[test]
    fn every_repository_variable_git_names_is_cleared() {
        let out = command(None)
            .args(["rev-parse", "--local-env-vars"])
            .output()
            .expect("spawn git");
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(text.contains("GIT_DIR"), "git listed nothing: {text}");
        let missing: Vec<&str> = text
            .lines()
            .filter(|name| !REPOSITORY_ENV.contains(name))
            .collect();
        assert!(missing.is_empty(), "not cleared: {missing:?}");
    }

    /// Host configuration and an inherited `GIT_DIR` are excluded in [`command`] alone, so
    /// a `git` constructed anywhere else would have neither exclusion.
    #[test]
    fn no_other_code_constructs_a_git_command() {
        fn visit(dir: &Path, found: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    visit(&path, found);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    // Each file's test module comes last, and fixtures run git freely.
                    let code = text.split("#[cfg(test)]\nmod tests").next().unwrap();
                    let allowed = usize::from(path.ends_with("engine/src/git.rs"));
                    if code.matches("Command::new(\"git\")").count() > allowed {
                        found.push(path.display().to_string());
                    }
                }
            }
        }
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let mut found = Vec::new();
        for name in ["core", "engine", "cli"] {
            visit(&crates.join(name).join("src"), &mut found);
        }
        assert!(found.is_empty(), "use `git::command` in {found:?}");
    }

    #[test]
    fn resolve_ref_lowercases_a_full_sha_without_network() {
        // A full sha short-circuits ls-remote, so this hits no network. An uppercase
        // sha is canonicalized to lowercase so the build-stage HEAD check matches.
        let upper = "C9ACDC466E9AA96352F658B9276AA8A45B8E817D";
        assert_eq!(
            resolve_ref("unused://url", upper).unwrap(),
            "c9acdc466e9aa96352f658b9276aa8a45b8e817d"
        );
    }

    #[test]
    fn resolve_ref_gives_up_on_a_remote_that_never_answers() {
        // The connection is accepted by the listener's backlog and nothing is ever sent,
        // over a transport git's http low-speed abort does not cover.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("git://{}/r.git", silent.local_addr().unwrap());
        let start = std::time::Instant::now();
        match resolve_ref_within(&url, "main", std::time::Duration::from_secs(1)) {
            Err(EngineError::GitFailed {
                status: None,
                stderr,
                ..
            }) => assert!(stderr.contains("no answer within 1s"), "{stderr}"),
            other => panic!("expected a timeout, got {other:?}"),
        }
        assert!(start.elapsed() < std::time::Duration::from_secs(20));
    }

    #[test]
    fn changed_paths_reports_edits_staged_or_not_and_untracked_files() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(args)
                .output()
                .unwrap()
        };
        if !git(&["init", "-q"]).status.success() {
            eprintln!("skipping changed_paths test: git unavailable");
            return;
        }
        git(&["config", "user.email", "t@boot2deb"]);
        git(&["config", "user.name", "t"]);
        std::fs::create_dir_all(repo.join("devices")).unwrap();
        std::fs::write(repo.join("devices/a.toml"), "a = 1\n").unwrap();
        std::fs::write(repo.join("devices/b.toml"), "b = 1\n").unwrap();
        std::fs::write(repo.join(".gitignore"), "/build\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "c"]);
        let base = rev_parse_head(repo).unwrap();

        std::fs::write(repo.join("devices/a.toml"), "a = 2\n").unwrap();
        git(&["mv", "devices/b.toml", "devices/c.toml"]);
        std::fs::write(repo.join("devices/new.toml"), "n = 1\n").unwrap();
        std::fs::create_dir_all(repo.join("build")).unwrap();
        std::fs::write(repo.join("build/out.img"), "ignored").unwrap();

        assert_eq!(
            changed_paths(repo, &base).unwrap(),
            [
                "devices/a.toml",
                "devices/b.toml",
                "devices/c.toml",
                "devices/new.toml"
            ]
        );
        assert!(changed_paths(repo, "no-such-rev").is_err());
        assert_eq!(
            toplevel(&repo.join("devices"))
                .unwrap()
                .canonicalize()
                .unwrap(),
            repo.canonicalize().unwrap()
        );
    }

    /// A cleaned tree is the committed one: files the repository ignores go too, and a
    /// nested checkout with them. A build's objects are exactly the ignored files.
    #[test]
    fn clean_untracked_removes_ignored_files_and_nested_repositories() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        std::fs::write(repo.join(".gitignore"), "*.o\n/out\n").unwrap();
        std::fs::write(repo.join("a.c"), "int a;\n").unwrap();
        crate::test_support::git_repo(repo, 1_600_000_000);
        std::fs::write(repo.join("a.o"), "object").unwrap();
        std::fs::write(repo.join("new.c"), "int b;\n").unwrap();
        std::fs::create_dir_all(repo.join("out/nested")).unwrap();
        crate::test_support::git_repo(&repo.join("out/nested"), 1_600_000_000);

        clean_untracked(repo).unwrap();
        let mut left: Vec<_> = std::fs::read_dir(repo)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, [".git", ".gitignore", "a.c"]);
    }
}
