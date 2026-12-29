//! Fetching one pinned commit of a repository, the one way boot2deb does it.
//!
//! [`fetch_commit`] asks in the order of what an answer costs:
//!
//! 1. The commit by its id, at depth 1. Most servers give out any commit they store.
//! 2. The pinned ref at depth 1, where the lock records a tag or a branch. It is the
//!    commit unless the ref has moved.
//! 3. Every branch and tag with its history, which can be gigabytes.
//!
//! A step is taken only when the server *refused* the one before it. A fetch that failed
//! on the way says nothing about the commit. It is tried again, and then reported as the
//! network failure it is.

use super::run::{failure, network_command, watched};
use super::{checked, stdout_of};
use crate::error::EngineError;
use crate::event::Step;
use boot2deb_core::sources::{is_full_sha, normalize_ref};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

/// One source tree at the commit a lock pins: the arguments of a fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PinnedTree<'a> {
    /// What the source is, for messages: `kernel`, `u-boot`, `ffmpeg base`,
    /// `userspace <name>`, `kmod <name>`. [`EngineError::CommitUnreachable`] chooses the
    /// flag it suggests from these labels.
    pub what: &'a str,
    /// The repository: a URL, or the path of a local checkout.
    pub url: &'a str,
    /// The tag or branch the pin was resolved from, or the commit itself for a source
    /// pinned by a bare commit.
    pub reference: &'a str,
    /// The pinned commit.
    pub commit: &'a str,
}

/// Which commits of a repository a fetch accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reach {
    /// Any commit the server gives out.
    Served,
    /// Only a commit that a branch leads to. A server can drop any other at any time, so
    /// a pin on one has to fail now rather than on a later day.
    Branch,
}

/// How much of each commit a fetch transfers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Contents {
    /// Everything.
    Files,
    /// The commits and their trees. Git asks the remote for a file when it is read.
    Trees,
    /// The commits alone.
    Commits,
}

impl Contents {
    /// The partial-clone filter. A server without support for them sends everything.
    fn filter(self) -> Option<&'static str> {
        match self {
            Contents::Files => None,
            Contents::Trees => Some("--filter=blob:none"),
            Contents::Commits => Some("--filter=tree:0"),
        }
    }
}

/// How long a fetch waits, and how often it tries.
#[derive(Clone, Copy)]
struct Patience {
    /// The silence after which a transfer has stalled. Twice git's own `http` limit, so
    /// that one reports first where it applies.
    silence: Duration,
    /// The attempts in all.
    attempts: u32,
    /// The pause after the first failed attempt. Each later one is twice as long.
    pause: Duration,
}

const PATIENCE: Patience = Patience {
    silence: Duration::from_secs(120),
    attempts: 4,
    pause: Duration::from_secs(2),
};

/// Whether `error` is the server's answer that it does not have, or does not give out,
/// what was asked for. The texts are git's own and JGit's, for a commit the server lacks
/// or hides, a ref it lacks, and a transport that has no shallow fetch.
fn is_refusal(error: &EngineError) -> bool {
    let EngineError::CommandFailed { stderr, .. } = error else {
        return false;
    };
    [
        "not our ref",
        "unadvertised object",
        "couldn't find remote ref",
        "does not support shallow",
    ]
    .iter()
    .any(|text| stderr.contains(text))
        || stderr
            .lines()
            .any(|l| l.contains("want ") && l.trim_end().ends_with("not valid"))
}

/// Whether `error` looks like a network failure that another attempt can get past.
/// A git that does not start, an authentication failure and a missing repository do not.
fn is_transient(error: &EngineError) -> bool {
    /// Texts of a transport that broke.
    const MARKERS: [&str; 23] = [
        "rpc failed",
        "http 5",              // 500/502/503/504 from the git host
        "returned error: 5",   // curl's rendering of an HTTP 5xx
        "returned error: 429", // a rate limit
        "early eof",
        "unexpected disconnect",
        "hung up",
        "could not read from remote", // a connection closed before the first answer
        "transfer closed",
        "sent nothing for", // the stall bound of `run::watched`
        "could not resolve host",
        "name resolution",
        "couldn't connect",
        "failed to connect",
        "unable to connect", // a `git://` server that does not answer
        "timed out",
        "operation too slow",
        "connection reset",
        "gnutls_handshake",
        "ssl_error",
        "ssl connect error",
        "tls connect error",
        "expected 'acknowledgments'", // truncated protocol-v2 response
    ];
    /// What `ssh` or the server says beside "could not read from remote" when it answered.
    const ANSWERED: [&str; 3] = ["permission denied", "host key verification", "not found"];
    let EngineError::CommandFailed { stderr, .. } = error else {
        return false;
    };
    let text = stderr.to_ascii_lowercase();
    !is_refusal(error)
        && !ANSWERED.iter().any(|m| text.contains(m))
        && MARKERS.iter().any(|m| text.contains(m))
}

/// The last line git wrote about `error`, for the one-line note of a retry.
fn summary(error: &EngineError) -> String {
    match error {
        EngineError::CommandFailed { stderr, .. } => {
            stderr.lines().last().unwrap_or_default().to_string()
        }
        other => other.to_string(),
    }
}

/// Run `attempt` until it succeeds, fails for good, or has failed
/// [`Patience::attempts`] times. The last error is returned as it is.
fn with_retries<T>(
    patience: Patience,
    context: &str,
    step: &Step,
    mut attempt: impl FnMut() -> Result<T, EngineError>,
) -> Result<T, EngineError> {
    let mut pause = patience.pause;
    for n in 1..patience.attempts {
        match attempt() {
            Err(e) if is_transient(&e) => {
                step.log(format!(
                    "{context}: attempt {n} of {} failed ({}), trying again",
                    patience.attempts,
                    summary(&e)
                ));
                std::thread::sleep(pause);
                pause *= 2;
            }
            done => return done,
        }
    }
    attempt()
}

/// Reject a `git` source/ref that begins with `-`, so it can never be read as a
/// command-line option (`--upload-pack=<cmd>` is remote code execution). `what`
/// labels the argument for the error. Pure, so the guard is unit-testable.
pub(crate) fn reject_optionlike(what: &'static str, value: &str) -> Result<(), EngineError> {
    if value.starts_with('-') {
        Err(EngineError::UnsafeGitArgument {
            what,
            value: value.to_string(),
        })
    } else {
        Ok(())
    }
}

/// Resolve a clone source: an existing local path (possibly relative to the
/// caller's directory) is canonicalized to absolute so `git -C <dir> fetch` finds it; a
/// URL (or a non-existent path) is returned unchanged for git to interpret.
pub(crate) fn resolve_local_source(source: &str) -> String {
    let p = Path::new(source);
    if p.exists() {
        std::fs::canonicalize(p)
            .map(|abs| abs.to_string_lossy().into_owned())
            .unwrap_or_else(|_| source.to_string())
    } else {
        source.to_string()
    }
}

/// `git fetch` into `repo`, for the caller to complete. `output` is `--progress` for a
/// transfer that is [`watched`], and `--quiet` for one with a fixed time.
fn fetch_command(repo: &Path, output: &str, contents: Contents) -> Command {
    let mut cmd = network_command(Some(repo));
    cmd.args(["fetch", output]).args(contents.filter());
    cmd
}

/// The arguments that fetch every branch of `url`, and every tag as well under
/// [`Reach::Served`]. `whole` gives a repository that has shallow history the rest.
fn history_args(url: &str, reach: Reach, whole: bool) -> Vec<&str> {
    let mut args = vec![match reach {
        Reach::Served => "--tags",
        Reach::Branch => "--no-tags",
    }];
    args.extend(whole.then_some("--unshallow"));
    args.extend([
        "--end-of-options",
        url,
        "+refs/heads/*:refs/remotes/origin/*",
    ]);
    args
}

/// The command that fetches the commits of every branch and tag of `url` into the empty
/// repository `repo`, for a caller with a bound of its own ([`super::within`]).
pub(crate) fn commits_command(repo: &Path, url: &str) -> Command {
    let mut cmd = fetch_command(repo, "--quiet", Contents::Commits);
    cmd.args(history_args(url, Reach::Served, false));
    cmd
}

/// The command that fetches `commit` of `url` by its id at depth 1 into `repo`, likewise.
pub(crate) fn by_id_command(repo: &Path, url: &str, commit: &str) -> Command {
    let mut cmd = fetch_command(repo, "--quiet", Contents::Files);
    cmd.args(["--depth", "1", "--end-of-options", url, commit]);
    cmd
}

/// One fetch into `repo`, tried again after a transient failure.
fn fetch(
    repo: &Path,
    contents: Contents,
    args: &[&str],
    context: &str,
    patience: Patience,
    step: &Step,
) -> Result<(), EngineError> {
    with_retries(patience, context, step, || {
        let mut cmd = fetch_command(repo, "--progress", contents);
        cmd.args(args);
        watched(cmd, context, patience.silence, step)
    })
}

/// Fetch the head of `reference` in `url` at depth 1 into `repo` and return its commit,
/// which for a tag is the one it leads to.
///
/// # Errors
///
/// [`EngineError::UnsafeGitArgument`] for a URL or ref git would read as an option, and
/// what [`watched`] returns for a fetch that failed.
pub(crate) fn fetch_ref(
    repo: &Path,
    url: &str,
    reference: &str,
    contents: Contents,
    step: &Step,
) -> Result<String, EngineError> {
    fetch_ref_with(repo, url, reference, contents, PATIENCE, step)
}

fn fetch_ref_with(
    repo: &Path,
    url: &str,
    reference: &str,
    contents: Contents,
    patience: Patience,
    step: &Step,
) -> Result<String, EngineError> {
    reject_optionlike("source", url)?;
    reject_optionlike("ref", reference)?;
    let source = resolve_local_source(url);
    fetch(
        repo,
        contents,
        &["--depth", "1", "--end-of-options", &source, reference],
        &format!("fetch {reference} from {url}"),
        patience,
        step,
    )?;
    let head = ["rev-parse", "--verify", "FETCH_HEAD^{commit}"];
    checked(Some(repo), &head, "read the fetched commit").map(stdout_of)
}

/// Fetch `pin.commit` into the repository `repo`, in the order the
/// [module](self) describes. Under [`Reach::Branch`] the whole history of every branch is
/// fetched at once, since nothing less shows that a branch leads to the commit.
///
/// No ref and no worktree is changed beyond the branches and tags the history fetch
/// records.
///
/// # Errors
///
/// - [`EngineError::CommitUnreachable`] when the repository does not have the commit.
///   That needs both halves of the evidence: the server refused it, and the complete
///   history lacks it.
/// - [`EngineError::CommandFailed`] when a fetch failed for any other reason.
/// - [`EngineError::UnsafeGitArgument`] for a URL or ref git would read as an option.
pub(crate) fn fetch_commit(
    repo: &Path,
    pin: &PinnedTree,
    reach: Reach,
    contents: Contents,
    step: &Step,
) -> Result<(), EngineError> {
    fetch_commit_with(repo, pin, reach, contents, PATIENCE, step)
}

fn fetch_commit_with(
    repo: &Path,
    pin: &PinnedTree,
    reach: Reach,
    contents: Contents,
    patience: Patience,
    step: &Step,
) -> Result<(), EngineError> {
    reject_optionlike("source", pin.url)?;
    reject_optionlike("ref", pin.reference)?;
    reject_optionlike("commit", pin.commit)?;
    let commit = normalize_ref(pin.commit);
    // `git -C <repo>` resolves a relative path against `<repo>`, not the caller's
    // directory, so a local source is made absolute.
    let source = resolve_local_source(pin.url);
    if reach == Reach::Served {
        let by_id = fetch(
            repo,
            contents,
            &["--depth", "1", "--end-of-options", &source, &commit],
            &format!("fetch {commit} from {}", pin.url),
            patience,
            step,
        );
        match by_id {
            Err(e) if is_refusal(&e) => {}
            done => return done,
        }
        if !is_full_sha(pin.reference) {
            match fetch_ref_with(repo, pin.url, pin.reference, contents, patience, step) {
                Ok(head) if head == commit => return Ok(()),
                Ok(_) => {}
                Err(e) if is_refusal(&e) => {}
                Err(e) => return Err(e),
            }
        }
        step.log(format!(
            "{}: {} does not give out the commit by its id, fetching the history of every \
             branch and tag",
            pin.what, pin.url
        ));
    }
    let shallow = checked(
        Some(repo),
        &["rev-parse", "--is-shallow-repository"],
        "ask whether the repository is shallow",
    )
    .map(stdout_of)?;
    fetch(
        repo,
        contents,
        &history_args(&source, reach, shallow == "true"),
        &format!("fetch the history of {}", pin.url),
        patience,
        step,
    )?;
    if refs_reach(repo, &commit)? {
        Ok(())
    } else {
        Err(EngineError::CommitUnreachable {
            what: pin.what.to_string(),
            url: pin.url.to_string(),
            commit,
        })
    }
}

/// Whether some ref of `repo` leads to `commit`.
///
/// The history is listed rather than the commit looked up. In a partial clone git answers
/// a lookup of an object it lacks by asking the remote for it by id.
pub(crate) fn refs_reach(repo: &Path, commit: &str) -> Result<bool, EngineError> {
    let context = format!("list the history in {}", repo.display());
    let commits = checked(Some(repo), &["rev-list", "--all"], &context)?;
    let wanted = normalize_ref(commit);
    Ok(commits
        .stdout
        .split(|b| *b == b'\n')
        .any(|line| line == wanted.as_bytes()))
}

/// Make `dir` a repository with a detached `HEAD` at `pin.commit` and no files checked
/// out. [`reset_hard`](super::reset_hard) puts the files there.
///
/// The commit is taken from `pin.url` as [`fetch_commit`] does. The repository records
/// no remote, so nothing a build reads out of it says where it was fetched from.
///
/// A failure leaves `dir` as far as it came. The caller removes it.
///
/// # Errors
///
/// As [`fetch_commit`], and an I/O error when `dir` cannot be created.
pub(crate) fn clone_commit(
    dir: &Path,
    pin: &PinnedTree,
    reach: Reach,
    step: &Step,
) -> Result<(), EngineError> {
    std::fs::create_dir_all(dir).map_err(|e| EngineError::io(dir, e))?;
    let context = format!("init {}", dir.display());
    checked(Some(dir), &["init", "-q"], &context)?;
    fetch_commit(dir, pin, reach, Contents::Files, step)?;
    // Git refuses an id it has no commit for, so a `HEAD` that was set is the proof that
    // the pinned commit is what arrived.
    let commit = normalize_ref(pin.commit);
    let context = format!("set HEAD to {commit}");
    checked(
        Some(dir),
        &["update-ref", "--no-deref", "HEAD", &commit],
        &context,
    )
    .map(|_| ())
}

/// The bytes of `path` at `commit` in a repository fetched as [`Contents::Trees`]. Git
/// fetches the one file from the remote, so the read has the retries of a fetch and a
/// time limit in place of its progress.
pub(crate) fn read_blob(
    repo: &Path,
    commit: &str,
    path: &str,
    step: &Step,
) -> Result<Vec<u8>, EngineError> {
    /// The longest one file can take. The files are firmware of a few MiB.
    const LIMIT: Duration = Duration::from_secs(600);
    let context = format!("read {commit}:{path}");
    with_retries(PATIENCE, &context, step, || {
        let mut cmd = network_command(Some(repo));
        cmd.args(["cat-file", "blob", &format!("{commit}:{path}")]);
        super::within(cmd, &context, LIMIT)
    })
    .map(|out| out.stdout)
}

/// The names of the regular files directly under `dir` at `commit`, or an error when git
/// cannot list it. Read from the trees, so no file's contents are fetched.
pub(crate) fn list_files(repo: &Path, commit: &str, dir: &str) -> Result<Vec<String>, EngineError> {
    reject_optionlike("commit", commit)?;
    let prefix = format!("{}/", dir.trim_end_matches('/'));
    let context = format!("list {prefix} at {commit}");
    let out = checked(
        Some(repo),
        &["ls-tree", "-z", "--end-of-options", commit, "--", &prefix],
        &context,
    )?;
    // `<mode> <type> <object>\t<path>`, where a file is a `blob`.
    out.stdout
        .split(|b| *b == 0)
        .filter(|record| !record.is_empty())
        .filter_map(|record| {
            let record = String::from_utf8_lossy(record);
            let Some((meta, path)) = record.split_once('\t') else {
                let why = format!("'{record}' is not an ls-tree record");
                return Some(Err(failure(&context, None, why)));
            };
            let name = path.strip_prefix(&prefix)?;
            (meta.split(' ').nth(1) == Some("blob")).then(|| Ok(name.to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::Event;
    use crate::testrepo::TestRepo;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn git_failed(stderr: &str) -> EngineError {
        failure("fetch", Some(128), stderr.into())
    }

    /// No pause and one attempt, for a test that reaches a server that cannot answer.
    const IMPATIENT: Patience = Patience {
        silence: Duration::from_secs(1),
        attempts: 1,
        pause: Duration::ZERO,
    };

    #[test]
    fn a_refusal_is_told_from_a_failure_on_the_way() {
        for refusal in [
            "fatal: remote error: upload-pack: not our ref 0123",
            // The older protocol also hangs up, which is no reason to ask again.
            "fatal: git upload-pack: not our ref 0123\nfatal: the remote end hung up unexpectedly",
            "error: Server does not allow request for unadvertised object 0123",
            "fatal: couldn't find remote ref v9.9.9",
            "fatal: dumb http transport does not support shallow capabilities",
            "fatal: remote error: want 0123 not valid",
        ] {
            assert!(is_refusal(&git_failed(refusal)), "{refusal}");
            assert!(!is_transient(&git_failed(refusal)), "{refusal}");
        }
        for network in [
            "fatal: unable to access 'https://example.com/': Could not resolve host: example.com",
            "error: RPC failed; HTTP 502 curl 22 The requested URL returned error: 502",
            "error: RPC failed; curl 28 Operation too slow",
            "fatal: expected 'acknowledgments'",
            "fatal: unable to access '…': Failed to connect to host port 443: Connection timed out",
            "fatal: the remote end hung up unexpectedly",
            "fatal: early EOF",
            "fatal: unable to connect to git.example.com:",
            "fatal: Unable to look up git.example.com (port 9418) (Temporary failure in name \
             resolution)",
            "the remote sent nothing for 120s",
        ] {
            assert!(!is_refusal(&git_failed(network)), "{network}");
            assert!(is_transient(&git_failed(network)), "{network}");
        }
        for permanent in [
            git_failed("fatal: Authentication failed for 'https://…'"),
            git_failed("fatal: '/no/such' does not appear to be a git repository"),
            super::super::run::spawn_error("fetch", std::io::ErrorKind::NotFound.into()),
        ] {
            assert!(
                !is_refusal(&permanent) && !is_transient(&permanent),
                "{permanent}"
            );
        }
    }

    #[test]
    fn only_a_transient_failure_is_tried_again() {
        let sink = |_: Event| {};
        let step = Step::start(&sink, "t");
        let patience = Patience {
            attempts: 4,
            ..IMPATIENT
        };
        // The number of attempts taken when the first `failures` of them fail as `text`.
        let run = |failures: u32, text: &str| {
            let mut n = 0;
            let result = with_retries(patience, "t", &step, || {
                n += 1;
                if n <= failures {
                    Err(git_failed(text))
                } else {
                    Ok(())
                }
            });
            (n, result.is_ok())
        };
        assert_eq!(run(0, ""), (1, true));
        assert_eq!(run(2, "fatal: early EOF"), (3, true));
        assert_eq!(run(9, "fatal: early EOF"), (4, false));
        assert_eq!(run(9, "fatal: remote error: not our ref 01"), (1, false));
        assert_eq!(run(9, "fatal: Authentication failed"), (1, false));
    }

    /// A server that drops every connection has said nothing about the commit. The fetch
    /// asks for the commit again and reports the failure. It does not go on to the
    /// history of every branch, and it does not call the commit unreachable.
    #[test]
    fn a_dropped_connection_is_retried_and_never_answered_with_the_whole_history() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("git://{}/r.git", server.local_addr().unwrap());
        let connections = std::sync::Arc::new(AtomicUsize::new(0));
        let count = connections.clone();
        std::thread::spawn(move || {
            for stream in server.incoming() {
                count.fetch_add(1, Ordering::SeqCst);
                // Read the request, so that the close is an end and not a reset.
                let _ = std::io::Read::read(&mut stream.unwrap(), &mut [0; 1024]);
            }
        });
        let tmp = tempfile::tempdir().unwrap();
        let repo = TestRepo::init(tmp.path());
        let sink = |_: Event| {};
        let step = Step::start(&sink, "t");
        let pin = PinnedTree {
            what: "kernel",
            url: &url,
            reference: "v1",
            commit: &"0123456789".repeat(4),
        };
        let patience = Patience {
            silence: Duration::from_secs(20),
            attempts: 3,
            pause: Duration::ZERO,
        };
        let err = fetch_commit_with(
            repo.path(),
            &pin,
            Reach::Served,
            Contents::Files,
            patience,
            &step,
        )
        .unwrap_err();
        assert!(
            matches!(err, EngineError::CommandFailed { .. }),
            "{err:?} is not a failed fetch"
        );
        assert_eq!(connections.load(Ordering::SeqCst), 3);
    }

    /// `git://` has no low-speed abort of git's own.
    #[test]
    fn a_server_that_accepts_and_says_nothing_is_given_up_on_any_transport() {
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("git://{}/r.git", silent.local_addr().unwrap());
        let tmp = tempfile::tempdir().unwrap();
        let repo = TestRepo::init(tmp.path());
        let sink = |_: Event| {};
        let step = Step::start(&sink, "t");
        match fetch_ref_with(repo.path(), &url, "main", Contents::Files, IMPATIENT, &step) {
            Err(EngineError::CommandFailed { stderr, .. }) => {
                assert!(stderr.contains("sent nothing for 1s"), "{stderr}")
            }
            other => panic!("expected a stall, got {other:?}"),
        }
    }

    /// An origin with a past commit on `main`, a commit only a tag leads to, and one that
    /// no ref does.
    struct Origin {
        repo: TestRepo,
        past: String,
        tagged: String,
        dropped: String,
    }

    fn origin(dir: &Path) -> Origin {
        let repo = TestRepo::init(dir);
        let commit = |text: &str| {
            repo.write("f", text);
            repo.commit(text)
        };
        let past = commit("past");
        let tagged = commit("tagged");
        repo.git(&["tag", "-a", "-m", "a release", "v1"]);
        repo.git(&["reset", "-q", "--hard", &past]);
        let dropped = commit("dropped");
        repo.git(&["reset", "-q", "--hard", &past]);
        commit("tip");
        Origin {
            repo,
            past,
            tagged,
            dropped,
        }
    }

    /// Clone `commit` of `origin` as pinned from `reference`, and return the fetches it
    /// took, or the error.
    fn clone(
        origin: &Origin,
        reference: &str,
        commit: &str,
        reach: Reach,
    ) -> Result<TestRepo, EngineError> {
        let dir = origin.repo.path().with_extension(&commit[..12]);
        let _ = std::fs::remove_dir_all(&dir);
        let sink = |_: Event| {};
        let step = Step::start(&sink, "t");
        let url = origin.repo.url();
        let pin = PinnedTree {
            what: "userspace mpp",
            url: &url,
            reference,
            commit,
        };
        clone_commit(&dir, &pin, reach, &step)?;
        super::super::reset_hard(&dir, commit)?;
        Ok(TestRepo::init(&dir))
    }

    #[test]
    fn a_commit_is_fetched_by_id_at_depth_one_and_checked_out_detached() {
        let tmp = tempfile::tempdir().unwrap();
        let o = origin(&tmp.path().join("origin"));
        o.repo.serve_any_commit();
        // An uppercase id is the same commit.
        for commit in [o.past.clone(), o.past.to_uppercase()] {
            let tree = clone(&o, &commit, &commit, Reach::Served).unwrap();
            assert_eq!(tree.head(), o.past);
            assert_eq!(tree.status(), "");
            assert_eq!(std::fs::read(tree.path().join("f")).unwrap(), b"past");
            assert_eq!(tree.git(&["rev-list", "--count", "HEAD"]), "1");
            assert_eq!(tree.git(&["remote"]), "", "no remote is recorded");
        }
        // The commit wins over the ref it was pinned from, wherever that is now.
        let tree = clone(&o, "main", &o.past, Reach::Served).unwrap();
        assert_eq!(tree.head(), o.past);
    }

    /// Protocol v0 gives out only what it advertises, which stands in for a server that
    /// refuses an id. The commit is then found through its ref, or through the history.
    #[test]
    fn a_refused_id_is_found_through_its_ref_and_then_through_the_history() {
        let tmp = tempfile::tempdir().unwrap();
        let o = origin(&tmp.path().join("origin"));
        let sink = |_: Event| {};
        let step = Step::start(&sink, "t");
        let url = o.repo.url();
        let fetched = |dir: &str, reference: &str, commit: &str| {
            let repo = TestRepo::init(&tmp.path().join(dir));
            repo.git(&["config", "protocol.version", "0"]);
            let pin = PinnedTree {
                what: "kernel",
                url: &url,
                reference,
                commit,
            };
            let done = fetch_commit(repo.path(), &pin, Reach::Served, Contents::Files, &step);
            (repo, done)
        };
        // The tag's commit, at depth 1: the history of `main` was not fetched.
        let (repo, done) = fetched("by-ref", "v1", &o.tagged);
        done.unwrap();
        assert!(super::super::has_commit(repo.path(), &o.tagged));
        assert!(!super::super::has_commit(repo.path(), &o.past));
        // `main` has moved on from the pin, so its shallow head is not enough.
        let (repo, done) = fetched("by-history", "main", &o.past);
        done.unwrap();
        assert!(refs_reach(repo.path(), &o.past).unwrap());
        // A ref that is gone does not hide a commit another one leads to.
        let (_, done) = fetched("gone-ref", "v0.9", &o.past);
        done.unwrap();
        // No ref leads to this one, and the server says it will not give it out.
        let (_, done) = fetched("dropped", "main", &o.dropped);
        assert!(matches!(done, Err(EngineError::CommitUnreachable { .. })));
    }

    #[test]
    fn a_commit_the_repository_lacks_is_unreachable_and_says_what_to_do() {
        let tmp = tempfile::tempdir().unwrap();
        let o = origin(&tmp.path().join("origin"));
        let absent = "0123456789".repeat(4);
        let err = clone(&o, &absent, &absent, Reach::Served).unwrap_err();
        assert!(err.to_string().contains("with --userspace-src,"), "{err}");
        assert!(matches!(
            err,
            EngineError::CommitUnreachable { what, commit, .. }
                if what == "userspace mpp" && commit == absent
        ));
    }

    /// A commit the server would give out by its id is still refused when no branch
    /// leads to it, whether a tag does or nothing.
    #[test]
    fn a_branch_only_fetch_refuses_what_no_branch_leads_to() {
        let tmp = tempfile::tempdir().unwrap();
        let o = origin(&tmp.path().join("origin"));
        o.repo.serve_any_commit();
        let tree = clone(&o, "main", &o.past, Reach::Branch).unwrap();
        assert_eq!((tree.head(), tree.status()), (o.past.clone(), "".into()));
        for commit in [&o.dropped, &o.tagged] {
            clone(&o, "main", commit, Reach::Served).unwrap();
            assert!(matches!(
                clone(&o, "main", commit, Reach::Branch),
                Err(EngineError::CommitUnreachable { .. })
            ));
        }
    }

    #[test]
    fn an_option_like_argument_is_refused_before_git_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let sink = |_: Event| {};
        let step = Step::start(&sink, "t");
        let good = PinnedTree {
            what: "t",
            url: "file:///nonexistent",
            reference: "v1",
            commit: "0123",
        };
        let bad = "--upload-pack=touch /tmp/pwn";
        for pin in [
            PinnedTree { url: bad, ..good },
            PinnedTree {
                reference: bad,
                ..good
            },
            PinnedTree {
                commit: bad,
                ..good
            },
        ] {
            assert!(matches!(
                clone_commit(&tmp.path().join("r"), &pin, Reach::Served, &step),
                Err(EngineError::UnsafeGitArgument { .. })
            ));
        }
    }
}
