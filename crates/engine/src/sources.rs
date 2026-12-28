//! Source-pin durability probe — a read-only network classification of
//! whether a locked git pin is still re-fetchable from its *configured* URL.
//!
//! A commit stays re-fetchable only while a ref of the remote leads to it. A server can
//! serve one by its id after that, as GitHub does for any commit it still stores, until
//! it collects its garbage. So the verdict comes from the refs. This probe
//! reports, per pin, one of `durable | ephemeral | ORPHANED | skipped`:
//!
//! - **`durable`** — the commit is a tag target on the remote (immutable,
//!   shallow-fetchable forever). The target for every shipped pin.
//! - **`ephemeral`** — the commit is fetchable now but not tag-anchored: a current
//!   branch tip, or a past commit still reachable via history. A force-push, rebase
//!   or delete can orphan it, so pin a tag for durability.
//! - **`ORPHANED`** — no tag and no branch contains the commit. Either the server still
//!   serves it by id for now, which the detail says, or it might exist only in a local
//!   checkout (the mpp anti-pattern).
//! - **`skipped`** — the probe could not complete, because of a network error or a timeout.
//!   The bounded ancestry check can time out on a huge-history repo (the FFmpeg base)
//!   that does not serve the commit by id either. Reported, never hung on.
//!
//! The classification of `git ls-remote` output ([`classify_refs`]) is pure and
//! unit-tested. The network (the `ls-remote` and the bounded ancestry fetch) is the
//! side-effecting shell. This never mutates anything and never resolves "latest". It
//! is diagnostic only, alongside `verify-sources` and `update`'s pin-time warning.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Wall-clock cap on the `git ls-remote` ref-advertisement probe.
const LS_REMOTE_TIMEOUT: Duration = Duration::from_secs(30);
/// Wall-clock cap on the cheap fetch-by-sha reachability attempt (one commit).
const FETCH_BY_SHA_TIMEOUT: Duration = Duration::from_secs(30);
/// Wall-clock cap on the full-history ancestry fetch — bounded so a huge-history
/// repo (the FFmpeg base) reports `skipped` rather than hanging. Also the cap on
/// `update`'s ref resolution ([`crate::git::resolve_ref`]).
pub(crate) const HISTORY_TIMEOUT: Duration = Duration::from_secs(60);

/// The re-fetch durability of a source pin, from a network probe of its configured
/// URL. `detail` contains the human explanation (which tag/branch, or
/// why it is orphaned/skipped).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Durability {
    /// The commit is a tag target on the remote — immutable, shallow-fetchable
    /// forever. The durable target for a shipped pin.
    Durable(String),
    /// The commit is fetchable now but not tag-anchored (a branch tip, or a past
    /// commit still reachable via history) — a move upstream can orphan it.
    Ephemeral(String),
    /// No tag and no branch contains the commit. The configured URL either does not have
    /// it at all, or still serves it by id with no ref to keep it there.
    Orphaned(String),
    /// The probe could not complete (network error, or the ancestry check exceeded
    /// its timeout on a huge repo) — durability unconfirmed.
    Skipped(String),
}

impl Durability {
    /// The short status token: `durable` / `ephemeral` / `ORPHANED` / `skipped`.
    /// `ORPHANED` is upper-cased as the one status demanding action.
    pub fn label(&self) -> &'static str {
        match self {
            Durability::Durable(_) => "durable",
            Durability::Ephemeral(_) => "ephemeral",
            Durability::Orphaned(_) => "ORPHANED",
            Durability::Skipped(_) => "skipped",
        }
    }

    /// The human explanation accompanying the status.
    pub fn detail(&self) -> &str {
        match self {
            Durability::Durable(d)
            | Durability::Ephemeral(d)
            | Durability::Orphaned(d)
            | Durability::Skipped(d) => d,
        }
    }

    /// Whether the pin is a durable tag — the only status that needs no follow-up.
    pub fn is_durable(&self) -> bool {
        matches!(self, Durability::Durable(_))
    }
}

/// One advertised ref from `git ls-remote`: its commit and full ref name. A peeled
/// annotated-tag line (`refs/tags/X^{}`) keeps its `^{}` suffix in `name` so
/// [`classify_refs`] can prefer it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LsRef {
    /// The commit (or tag object) sha the ref points at.
    pub sha: String,
    /// The full ref name (`refs/tags/v7.1.1`, `refs/heads/master`, …).
    pub name: String,
}

impl LsRef {
    /// This ref as the pure comparison's borrowed view of it. The upgrade survey
    /// ([`boot2deb_core::outdated`]) then reads the same advertisement the durability
    /// probe classifies, without either side copying it.
    pub fn as_remote_ref(&self) -> boot2deb_core::outdated::RemoteRef<'_> {
        boot2deb_core::outdated::RemoteRef {
            name: &self.name,
            commit: &self.sha,
        }
    }
}

/// The ref-only verdict from the ls-remote advertisement, before any ancestry
/// check. `NotAdvertised` records whether the pin's own `reference` is still a
/// branch, which decides orphaned-vs-historical once ancestry is (or is not) shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefVerdict {
    /// The commit is the target of a tag — durable.
    TagTarget(String),
    /// The commit is the current tip of a branch — ephemeral.
    BranchTip(String),
    /// The commit is advertised by no tag and no current tip. `ref_branch` is the
    /// still-present branch in the pin's `reference` (if any), used to phrase the
    /// result after the ancestry check.
    NotAdvertised {
        /// The branch in the pin's `reference` that is still on the remote, if it exists.
        ref_branch: Option<String>,
    },
}

/// Classify `refs` (parsed `git ls-remote` output) for `commit`, pinned from
/// `reference`. Pure, so the tag/tip precedence is unit-testable without a network.
///
/// The precedence is:
///
/// - A tag pointing at the commit wins, and is `durable`.
/// - Failing that, a branch whose tip is the commit, which is `ephemeral`.
/// - Failing that, the commit is not advertised. The verdict then notes whether the
///   pin's `reference` is itself a still-present branch. That tells a
///   historical-but-reachable commit from a truly orphaned one after the ancestry
///   probe.
pub fn classify_refs(refs: &[LsRef], reference: &str, commit: &str) -> RefVerdict {
    // A tag anchoring the commit is the durable case. Match either the peeled
    // annotated-tag line (`refs/tags/X^{}` → the commit) or a lightweight tag whose
    // object *is* the commit; skip the unpeeled annotated-tag object line (it is the
    // tag object sha, not the commit).
    let mut peeled_tag: Option<String> = None;
    let mut light_tag: Option<String> = None;
    for r in refs {
        if r.sha != commit {
            continue;
        }
        if let Some(tag) = r.name.strip_prefix("refs/tags/") {
            if let Some(base) = tag.strip_suffix("^{}") {
                peeled_tag.get_or_insert_with(|| base.to_string());
            } else {
                light_tag.get_or_insert_with(|| tag.to_string());
            }
        }
    }
    if let Some(tag) = peeled_tag.or(light_tag) {
        return RefVerdict::TagTarget(tag);
    }

    // A branch whose current tip is the commit is fetchable now but ephemeral.
    for r in refs {
        if r.sha == commit {
            if let Some(branch) = r.name.strip_prefix("refs/heads/") {
                return RefVerdict::BranchTip(branch.to_string());
            }
        }
    }

    // Not advertised: note whether the pin's own reference is still a branch, to
    // phrase the post-ancestry result (a deleted branch is the orphaned signal).
    let ref_branch = refs
        .iter()
        .find(|r| r.name == format!("refs/heads/{reference}"))
        .map(|_| reference.to_string());
    RefVerdict::NotAdvertised { ref_branch }
}

/// Parse `git ls-remote` stdout into [`LsRef`]s (`<sha>\t<refname>` lines). Pure.
pub fn parse_ls_remote(stdout: &str) -> Vec<LsRef> {
    stdout
        .lines()
        .filter_map(|line| {
            let (sha, name) = line.split_once('\t')?;
            Some(LsRef {
                sha: sha.trim().to_string(),
                name: name.trim().to_string(),
            })
        })
        .collect()
}

/// The cheap, ls-remote-only durability signal for `update`'s pin-time warning.
/// One round-trip per source, and no ancestry fetch, so `update`, which resolves
/// several sources, stays fast. The deep reachability check is `verify-sources`'
/// [`probe`] job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinWarning {
    /// The commit is a tag target — durable, no warning.
    Durable,
    /// The commit is an ephemeral branch tip, which a force-push or rebase orphans.
    /// The string is the branch name. Warn (pin a tag).
    Ephemeral(String),
    /// The commit is advertised by no tag and no current branch tip, which is a hard
    /// note. It might exist only in a local checkout (the mpp anti-pattern), and is
    /// not reproducible from upstream. `verify-sources` confirms
    /// reachable-vs-orphaned.
    Unadvertised,
    /// The ls-remote could not run (network/timeout) — noted, never blocks `update`.
    Skipped(String),
}

/// Run `git ls-remote <url>` bounded by [`LS_REMOTE_TIMEOUT`] and parse its refs.
/// `Err` contains a human skip reason (network error / timeout / option-like URL).
fn run_ls_remote(url: &str) -> Result<Vec<LsRef>, String> {
    // A URL beginning with `-` could be read as an option by git; refuse it.
    crate::build::reject_optionlike("source", url).map_err(|e| e.to_string())?;
    match run_bounded(ls_remote_cmd(url), LS_REMOTE_TIMEOUT) {
        Bounded::Ok(out) if out.status.success() => {
            Ok(parse_ls_remote(&String::from_utf8_lossy(&out.stdout)))
        }
        Bounded::Ok(out) => Err(format!(
            "ls-remote failed: {}",
            String::from_utf8_lossy(&out.stderr)
                .lines()
                .next()
                .unwrap_or("unknown error")
                .trim()
        )),
        Bounded::TimedOut => Err(format!(
            "ls-remote exceeded {}s",
            LS_REMOTE_TIMEOUT.as_secs()
        )),
        Bounded::Spawn(e) => Err(format!("could not run git: {e}")),
    }
}

/// The refs `url` advertises — one bounded `git ls-remote`, parsed.
///
/// The whole network cost of both read-only surveys over a remote. `verify-sources`
/// incurs it through [`probe`], which can then follow up with an ancestry fetch.
/// `outdated` incurs it here once per *URL*, and compares every pin that uses that
/// URL against the one advertisement. Several recipes commonly share a kernel or
/// patches repo.
///
/// # Errors
///
/// A human skip reason — a network error, the probe's 30-second timeout, or a
/// URL that could be read as a git option. Never a typed error: a survey reports the
/// reason in the row and moves on to the next remote.
pub fn advertised_refs(url: &str) -> Result<Vec<LsRef>, String> {
    run_ls_remote(url)
}

/// The files directly under `dir` at the head of `reference` in `url`, and the commit
/// that head was listed at.
///
/// One bounded, depth-1 fetch that asks for no file contents (`--filter=blob:none`),
/// then a local `ls-tree`. So the cost is a commit and its trees, whatever the files
/// weigh. For the Rockchip firmware repository that is well under a megabyte. A server
/// without partial-clone support sends the blobs of that one commit too, which is
/// slower but gives the same answer.
///
/// # Errors
///
/// A human skip reason: a network error, or the fetch's 60-second timeout. A URL or ref
/// that reads as a git option is refused too, and so is a directory the branch does
/// not have. Never a typed error: a survey reports the reason in the row and
/// continues.
pub fn tree_listing(
    url: &str,
    reference: &str,
    dir: &str,
) -> Result<(String, Vec<String>), String> {
    crate::build::reject_optionlike("source", url).map_err(|e| e.to_string())?;
    crate::build::reject_optionlike("ref", reference).map_err(|e| e.to_string())?;
    let tmp = tempfile::tempdir().map_err(|e| format!("could not create a scratch dir: {e}"))?;
    let repo = tmp.path();
    let first_line = |o: &Output| {
        String::from_utf8_lossy(&o.stderr)
            .lines()
            .next()
            .unwrap_or("unknown error")
            .trim()
            .to_string()
    };
    match run_bounded(git_init_cmd(repo), FETCH_BY_SHA_TIMEOUT) {
        Bounded::Ok(o) if o.status.success() => {}
        _ => return Err("could not init a scratch repo for the listing".into()),
    }
    let mut fetch = crate::git::command(None);
    crate::build::bound_git_network(&mut fetch);
    fetch
        .arg("-C")
        .arg(repo)
        .args([
            "fetch",
            "--quiet",
            "--depth",
            "1",
            "--filter=blob:none",
            "--end-of-options",
        ])
        .arg(url)
        .arg(reference);
    match run_bounded(fetch, HISTORY_TIMEOUT) {
        Bounded::Ok(o) if o.status.success() => {}
        Bounded::Ok(o) => return Err(format!("fetch failed: {}", first_line(&o))),
        Bounded::TimedOut => return Err(format!("fetch exceeded {}s", HISTORY_TIMEOUT.as_secs())),
        Bounded::Spawn(e) => return Err(format!("could not run git: {e}")),
    }
    let local = |args: &[&str]| -> Result<String, String> {
        let mut cmd = crate::git::command(None);
        cmd.arg("-C").arg(repo).args(args);
        match run_bounded(cmd, FETCH_BY_SHA_TIMEOUT) {
            Bounded::Ok(o) if o.status.success() => {
                Ok(String::from_utf8_lossy(&o.stdout).into_owned())
            }
            Bounded::Ok(o) => Err(first_line(&o)),
            _ => Err("git did not answer".into()),
        }
    };
    let commit = local(&["rev-parse", "FETCH_HEAD"])?.trim().to_string();
    let prefix = format!("{}/", dir.trim_end_matches('/'));
    let names: Vec<String> = local(&["ls-tree", "--name-only", "FETCH_HEAD", "--", &prefix])?
        .lines()
        .filter_map(|path| path.strip_prefix(&prefix).map(str::to_owned))
        .collect();
    if names.is_empty() {
        return Err(format!("{reference} has no files under {dir}/"));
    }
    Ok((commit, names))
}

/// Classify a pin's durability cheaply (ls-remote only) for `update`'s warning.
pub fn pin_warning(url: &str, reference: &str, commit: &str) -> PinWarning {
    let refs = match run_ls_remote(url) {
        Ok(refs) => refs,
        Err(reason) => return PinWarning::Skipped(reason),
    };
    match classify_refs(&refs, reference, commit) {
        RefVerdict::TagTarget(_) => PinWarning::Durable,
        RefVerdict::BranchTip(branch) => PinWarning::Ephemeral(branch),
        RefVerdict::NotAdvertised { .. } => PinWarning::Unadvertised,
    }
}

/// Probe one pin's durability against its configured `url`.
///
/// One `ls-remote` classifies tag/tip cheaply. A commit that is neither is put
/// through a bounded ancestry check. That is a timeout-bounded fetch of every ref's
/// history, and a fetch of the commit by its id. A reachable-but-untagged commit is thereby told from
/// an orphaned one, while a huge-history repo is reported on its by-id answer rather than
/// hung on.
/// Never mutates the configured remote and never writes the lock.
pub fn probe(url: &str, reference: &str, commit: &str) -> Durability {
    let refs = match run_ls_remote(url) {
        Ok(refs) => refs,
        Err(reason) => return Durability::Skipped(reason),
    };
    match classify_refs(&refs, reference, commit) {
        RefVerdict::TagTarget(tag) => Durability::Durable(format!("tag {tag}")),
        RefVerdict::BranchTip(branch) => {
            Durability::Ephemeral(format!("tip of branch {branch} (pin a tag for durability)"))
        }
        RefVerdict::NotAdvertised { ref_branch } => {
            ancestry_probe(url, reference, commit, ref_branch)
        }
    }
}

/// The bounded ancestry check for a commit no ref advertises: list the history of every
/// branch and tag, then ask for the commit by its id where that history does not settle
/// it. The two answers go to [`ancestry_verdict`].
fn ancestry_probe(
    url: &str,
    reference: &str,
    commit: &str,
    ref_branch: Option<String>,
) -> Durability {
    let Ok(tmp) = tempfile::tempdir() else {
        return Durability::Skipped("could not create a scratch dir for the ancestry probe".into());
    };
    let init = |dir: &Path| {
        std::fs::create_dir(dir).is_ok()
            && matches!(run_bounded(git_init_cmd(dir), FETCH_BY_SHA_TIMEOUT), Bounded::Ok(o) if o.status.success())
    };
    // A repository each: the by-id fetch is shallow, and it must not find the commit in
    // what the history fetch left behind.
    let (history_repo, by_id_repo) = (tmp.path().join("history"), tmp.path().join("by-id"));
    if !init(&history_repo) || !init(&by_id_repo) {
        return Durability::Skipped("could not init a scratch repo for the ancestry probe".into());
    }
    let reached = history_contains(&history_repo, url, commit);
    let served_by_id = reached != Ok(true)
        && matches!(
            run_bounded(fetch_by_sha_cmd(&by_id_repo, url, commit), FETCH_BY_SHA_TIMEOUT),
            Bounded::Ok(o) if o.status.success()
        );
    let ref_gone = ref_branch.is_none() && !boot2deb_core::sources::is_full_sha(reference);
    ancestry_verdict(reached, served_by_id, ref_gone.then_some(reference))
}

/// Whether any branch or tag of `url` reaches `commit`, from a bounded fetch of all their
/// commits into the empty repository `dir`. `Err` is the human reason it is not known.
fn history_contains(dir: &Path, url: &str, commit: &str) -> Result<bool, String> {
    let step = |cmd: Command, what: &str| match run_bounded(cmd, HISTORY_TIMEOUT) {
        Bounded::Ok(o) if o.status.success() => Ok(o),
        Bounded::Ok(o) => Err(format!(
            "{what} failed: {}",
            String::from_utf8_lossy(&o.stderr)
                .lines()
                .next()
                .unwrap_or("unknown error")
                .trim()
        )),
        Bounded::TimedOut => Err(format!(
            "{what} exceeded {}s (huge-history repo)",
            HISTORY_TIMEOUT.as_secs()
        )),
        Bounded::Spawn(e) => Err(format!("could not run git: {e}")),
    };
    step(fetch_history_cmd(dir, url), "history fetch")?;
    // Listed, not looked up: this is a partial clone, so git answers a lookup of an
    // object it lacks by asking the remote for it by id.
    let mut list = crate::git::command(None);
    list.arg("-C").arg(dir).args(["rev-list", "--all"]);
    let commits = step(list, "history listing")?;
    let wanted = boot2deb_core::sources::normalize_ref(commit);
    Ok(String::from_utf8_lossy(&commits.stdout)
        .lines()
        .any(|c| c == wanted))
}

/// The verdict on a commit no ref advertises. Pure, so every combination is testable
/// without a network.
///
/// - `reached` is whether a branch or tag reaches it, or why that is not known.
/// - `served_by_id` is whether the server gave it out when asked by id.
/// - `gone_ref` is the pinned ref when the remote no longer has it.
///
/// Being served by id proves only that the commit is there today. It decides nothing
/// when the refs' history is known. When it is not, the commit is at least fetchable.
fn ancestry_verdict(
    reached: Result<bool, String>,
    served_by_id: bool,
    gone_ref: Option<&str>,
) -> Durability {
    match (reached, served_by_id) {
        (Ok(true), _) => Durability::Ephemeral(
            "a past commit still reachable via history, but not tag-anchored \
             (pin a tag for durability)"
                .into(),
        ),
        (Ok(false), served) => {
            let state = if served {
                "the server still serves it by id, until it collects its garbage"
            } else {
                "it might exist only in a local checkout"
            };
            let gone = gone_ref
                .map(|r| format!(" (the pinned ref '{r}' is gone from the remote)"))
                .unwrap_or_default();
            Durability::Orphaned(format!(
                "no tag or branch reaches the commit; {state}{gone}"
            ))
        }
        (Err(reason), true) => Durability::Ephemeral(format!(
            "served by its id, but whether a tag or branch reaches it is not known: \
             {reason}; pin a tag for durability"
        )),
        (Err(reason), false) => {
            Durability::Skipped(format!("{reason}; pin a tag or verify by hand"))
        }
    }
}

/// `git ls-remote --end-of-options <url>` (all advertised refs, peeled tags
/// included by default).
fn ls_remote_cmd(url: &str) -> Command {
    let mut cmd = crate::git::command(None);
    crate::build::bound_git_network(&mut cmd);
    cmd.args(["ls-remote", "--end-of-options"]).arg(url);
    cmd
}

/// `git -C <dir> init -q`.
fn git_init_cmd(dir: &Path) -> Command {
    let mut cmd = crate::git::command(None);
    cmd.arg("-C").arg(dir).args(["init", "-q"]);
    cmd
}

/// `git -C <dir> fetch --depth 1 <url> <commit>` — a shallow fetch of one commit.
fn fetch_by_sha_cmd(dir: &Path, url: &str, commit: &str) -> Command {
    let mut cmd = crate::git::command(None);
    crate::build::bound_git_network(&mut cmd);
    cmd.arg("-C")
        .arg(dir)
        .args(["fetch", "--quiet", "--depth", "1", "--end-of-options"])
        .arg(url)
        .arg(commit);
    cmd
}

/// `git -C <dir> fetch --tags --filter=tree:0 <url> +refs/heads/*:refs/remotes/origin/*`
/// — the commits of every branch and tag and nothing under them, for the ancestry check.
/// A server without partial-clone support sends the whole history instead.
fn fetch_history_cmd(dir: &Path, url: &str) -> Command {
    let mut cmd = crate::git::command(None);
    crate::build::bound_git_network(&mut cmd);
    cmd.arg("-C")
        .arg(dir)
        .args([
            "fetch",
            "--quiet",
            "--tags",
            "--filter=tree:0",
            "--end-of-options",
        ])
        .arg(url)
        .arg("+refs/heads/*:refs/remotes/origin/*");
    cmd
}

/// The outcome of a wall-clock-bounded subprocess.
pub(crate) enum Bounded {
    /// The process completed within the deadline; its captured output.
    Ok(Output),
    /// The deadline elapsed and the process was killed.
    TimedOut,
    /// The process could not be spawned.
    Spawn(std::io::Error),
}

/// Run `command` with a wall-clock `timeout`, killing it (and reporting
/// [`Bounded::TimedOut`]) if it overruns. stdout/stderr are drained on scoped
/// threads so a chatty child cannot deadlock on a full pipe, and are returned on
/// completion. This is what keeps the ancestry probe from hanging on a huge repo
/// — `git` has no native transfer timeout that bounds every stall.
///
/// The child runs in its **own process group** so that on timeout the whole group
/// is `SIGKILL`ed: `git` fetches over a `git-remote-https` child that inherits the
/// captured pipes, and killing only `git` would leave that helper holding the pipe
/// open — the reader threads would block on it and the "timeout" would not return.
/// Killing the group closes every write end, so the readers hit EOF and join.
pub(crate) fn run_bounded(mut command: Command, timeout: Duration) -> Bounded {
    use std::os::unix::process::CommandExt;
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    // New process group led by the child (pgid == child pid), so a group kill on
    // timeout stops git's transport helpers too.
    command.process_group(0);
    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => return Bounded::Spawn(e),
    };
    let pgid = rustix::process::Pid::from_child(&child);
    let mut stdout = child.stdout.take().expect("stdout piped");
    let mut stderr = child.stderr.take().expect("stderr piped");
    let deadline = Instant::now() + timeout;

    std::thread::scope(|scope| {
        let out_h = scope.spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout.read_to_end(&mut buf);
            buf
        });
        let err_h = scope.spawn(move || {
            let mut buf = Vec::new();
            let _ = stderr.read_to_end(&mut buf);
            buf
        });
        // Poll for exit until the deadline, then kill the whole group. The reader
        // threads drain the pipes throughout and hit EOF once every group member
        // (git + its transport helper) is gone.
        let mut timed_out = false;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        kill_group(pgid);
                        // Reap the killed child so its status is collected (the
                        // reader threads then finish as the pipes close).
                        let status = child.wait();
                        timed_out = true;
                        break status.unwrap_or_else(|_| exit_placeholder());
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(_) => break exit_placeholder(),
            }
        };
        let stdout = out_h.join().unwrap_or_default();
        let stderr = err_h.join().unwrap_or_default();
        if timed_out {
            Bounded::TimedOut
        } else {
            Bounded::Ok(Output {
                status,
                stdout,
                stderr,
            })
        }
    })
}

/// `SIGKILL` an entire process group by its leader pid. Best-effort — an already-exited
/// group yields `ESRCH`, harmless.
///
/// The group is addressed by a [`Pid`](rustix::process::Pid), which cannot be zero, so
/// this cannot reach `kill(0)` and signal boot2deb's own group.
fn kill_group(pgid: rustix::process::Pid) {
    let _ = rustix::process::kill_process_group(pgid, rustix::process::Signal::KILL);
}

/// A placeholder failing exit status for the unreachable-in-practice case where
/// `wait` itself errors after a kill.
///
/// Constructed from the raw wait status rather than by running a failing command: this
/// is the error path of a probe that has already lost its child, and it must not
/// depend on being able to spawn one more process to say so. `1 << 8` is the wait
/// encoding of "exited normally with code 1" — the low byte is the terminating
/// signal, the next the exit code.
fn exit_placeholder() -> std::process::ExitStatus {
    std::os::unix::process::ExitStatusExt::from_raw(1 << 8)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(sha: &str, name: &str) -> LsRef {
        LsRef {
            sha: sha.into(),
            name: name.into(),
        }
    }

    #[test]
    fn parses_ls_remote_lines() {
        let out = "\
c9acdc466e9aa96352f658b9276aa8a45b8e817d\trefs/tags/v7.1.1\n\
c9acdc466e9aa96352f658b9276aa8a45b8e817d\trefs/tags/v7.1.1^{}\n\
abc1230000000000000000000000000000000000\trefs/heads/master\n";
        let refs = parse_ls_remote(out);
        assert_eq!(refs.len(), 3);
        assert_eq!(refs[1].name, "refs/tags/v7.1.1^{}");
    }

    #[test]
    fn tag_target_is_durable() {
        // An annotated tag: the peeled line contains the commit; the unpeeled line is
        // the tag object (different sha) and must not be mistaken for the commit.
        let commit = "c9acdc466e9aa96352f658b9276aa8a45b8e817d";
        let refs = vec![
            r(
                "1111111111111111111111111111111111111111",
                "refs/tags/v7.1.1",
            ),
            r(commit, "refs/tags/v7.1.1^{}"),
            r(
                "abc1230000000000000000000000000000000000",
                "refs/heads/master",
            ),
        ];
        assert_eq!(
            classify_refs(&refs, "v7.1.1", commit),
            RefVerdict::TagTarget("v7.1.1".into())
        );
    }

    #[test]
    fn lightweight_tag_target_is_durable() {
        // The mpp durable tag is lightweight: the tag line points straight at the commit.
        let commit = "750e76ec2d9287babfaf08c8bf395ebc5e8778ea";
        let refs = vec![r(commit, "refs/tags/v1.5.0-1-20260121-750e76e")];
        assert_eq!(
            classify_refs(&refs, "v1.5.0-1-20260121-750e76e", commit),
            RefVerdict::TagTarget("v1.5.0-1-20260121-750e76e".into())
        );
    }

    #[test]
    fn branch_tip_is_ephemeral() {
        let commit = "abc1230000000000000000000000000000000000";
        let refs = vec![
            r("ffff000000000000000000000000000000000000", "refs/tags/v1.0"),
            r(commit, "refs/heads/develop"),
        ];
        assert_eq!(
            classify_refs(&refs, "develop", commit),
            RefVerdict::BranchTip("develop".into())
        );
    }

    #[test]
    fn a_tag_wins_over_a_same_commit_branch_tip() {
        // A commit that is both a tag target and a branch tip is reported durable.
        let commit = "abc1230000000000000000000000000000000000";
        let refs = vec![r(commit, "refs/tags/v2.0"), r(commit, "refs/heads/release")];
        assert_eq!(
            classify_refs(&refs, "v2.0", commit),
            RefVerdict::TagTarget("v2.0".into())
        );
    }

    #[test]
    fn unadvertised_commit_notes_whether_its_branch_survives() {
        let commit = "dead0000000000000000000000000000000000ff";
        // The mpp anti-pattern: pinned by bare commit, its branch deleted → no branch
        // of the reference remains, and the commit is not a tip.
        let refs = vec![r(
            "aaaa000000000000000000000000000000000000",
            "refs/heads/develop",
        )];
        assert_eq!(
            classify_refs(&refs, commit, commit),
            RefVerdict::NotAdvertised { ref_branch: None }
        );
        // A historical commit whose branch still exists (tip moved on): the reference
        // is still a live branch.
        assert_eq!(
            classify_refs(&refs, "develop", commit),
            RefVerdict::NotAdvertised {
                ref_branch: Some("develop".into())
            }
        );
    }

    #[test]
    fn durability_labels_and_detail() {
        assert_eq!(Durability::Durable("tag v1".into()).label(), "durable");
        assert_eq!(Durability::Ephemeral("tip".into()).label(), "ephemeral");
        assert_eq!(Durability::Orphaned("gone".into()).label(), "ORPHANED");
        assert_eq!(Durability::Skipped("timeout".into()).label(), "skipped");
        assert_eq!(Durability::Orphaned("gone".into()).detail(), "gone");
        assert!(Durability::Durable("t".into()).is_durable());
        assert!(!Durability::Ephemeral("t".into()).is_durable());
    }

    #[test]
    fn run_bounded_captures_output_and_enforces_the_deadline() {
        // A fast command completes and its output is captured.
        let mut c = Command::new("sh");
        c.args(["-c", "echo hi; echo err >&2"]);
        match run_bounded(c, Duration::from_secs(5)) {
            Bounded::Ok(out) => {
                assert!(out.status.success());
                assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hi");
                assert_eq!(String::from_utf8_lossy(&out.stderr).trim(), "err");
            }
            _ => panic!("expected completion"),
        }
        // A slow command is killed at the deadline rather than hanging.
        let mut slow = Command::new("sh");
        slow.args(["-c", "sleep 30"]);
        let start = Instant::now();
        assert!(matches!(
            run_bounded(slow, Duration::from_millis(300)),
            Bounded::TimedOut
        ));
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "should not wait for the full sleep"
        );
    }

    #[test]
    fn the_exit_placeholder_is_a_plain_failure() {
        // It stands in for a status `wait` could not report, so it must read as an
        // ordinary non-zero exit — not a signal death, which callers classify
        // differently — and it must be computed, not spawned: this is the path where
        // the probe has already lost a child.
        let status = exit_placeholder();
        assert!(!status.success());
        assert_eq!(status.code(), Some(1));
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&status),
            None::<i32>
        );
    }

    #[test]
    fn a_commit_no_ref_reaches_is_an_orphan_even_where_the_server_gives_it_out() {
        let verdict = |reached, served| ancestry_verdict(reached, served, None);
        assert_eq!(verdict(Ok(true), false).label(), "ephemeral");
        let served = verdict(Ok(false), true);
        assert_eq!(served.label(), "ORPHANED");
        assert!(served.detail().contains("still serves it by id"));
        let lost = verdict(Ok(false), false);
        assert_eq!(lost.label(), "ORPHANED");
        assert!(lost.detail().contains("only in a local checkout"));
        // An unknown history is never evidence of an orphan.
        let unknown = || Err("history fetch exceeded 60s".to_string());
        assert_eq!(verdict(unknown(), true).label(), "ephemeral");
        assert!(verdict(unknown(), true).detail().contains("exceeded 60s"));
        assert_eq!(verdict(unknown(), false).label(), "skipped");
        assert!(ancestry_verdict(Ok(false), false, Some("develop"))
            .detail()
            .contains("the pinned ref 'develop' is gone"));
    }

    #[test]
    fn probe_tells_a_past_commit_from_one_its_server_only_serves_by_id() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("origin");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@boot2deb"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        // GitHub's behavior: any commit it stores, by id, and partial clones.
        git(&["config", "uploadpack.allowAnySHA1InWant", "true"]);
        git(&["config", "uploadpack.allowFilter", "true"]);
        let commit = |message: &str| {
            git(&["commit", "-q", "--allow-empty", "-m", message]);
            git(&["rev-parse", "HEAD"])
        };
        let past = commit("past");
        let dropped = commit("dropped");
        git(&["reset", "-q", "--hard", &past]);
        commit("tip");

        let url = format!("file://{}", repo.display());
        assert_eq!(probe(&url, "main", &past).label(), "ephemeral");
        let orphan = probe(&url, "main", &dropped);
        assert_eq!(orphan.label(), "ORPHANED", "{}", orphan.detail());
        assert!(orphan.detail().contains("still serves it by id"));
        let absent = probe(&url, "main", &"0123456789".repeat(4));
        assert_eq!(absent.label(), "ORPHANED", "{}", absent.detail());
        assert!(absent.detail().contains("only in a local checkout"));
    }

    #[test]
    fn probe_skips_an_optionlike_url() {
        // Defence in depth: a URL that looks like a git option is refused, not run.
        let d = probe("--upload-pack=touch /tmp/x", "v1", "0".repeat(40).as_str());
        assert_eq!(d.label(), "skipped");
    }

    #[test]
    fn tree_listing_names_the_files_of_one_directory_at_the_listed_commit() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("rkbin");
        std::fs::create_dir_all(repo.join("bin/rk35/nested")).unwrap();
        let git = |args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .output()
                .unwrap()
        };
        if !git(&["init", "-q"]).status.success() {
            eprintln!("skipping tree_listing test: git unavailable");
            return;
        }
        git(&["config", "user.email", "t@boot2deb"]);
        git(&["config", "user.name", "t"]);
        for f in [
            "bin/rk35/rk3588_bl31_v1.56.elf",
            "bin/rk35/nested/x",
            "bin/other.bin",
        ] {
            std::fs::write(repo.join(f), "blob").unwrap();
        }
        git(&["add", "."]);
        git(&["commit", "-qm", "c"]);
        let head = crate::git::rev_parse_head(&repo).unwrap();

        let url = format!("file://{}", repo.display());
        let (commit, names) = tree_listing(&url, "HEAD", "bin/rk35").unwrap();
        assert_eq!(commit, head);
        // Entries of that directory only: a subdirectory is a name, its files are not.
        assert_eq!(names, ["nested", "rk3588_bl31_v1.56.elf"]);
        assert!(tree_listing(&url, "HEAD", "bin/rk99")
            .unwrap_err()
            .contains("no files under"));
        assert!(tree_listing("--upload-pack=touch /tmp/x", "HEAD", "bin").is_err());
        assert!(tree_listing(&url, "--upload-pack=touch /tmp/x", "bin").is_err());
    }
}
