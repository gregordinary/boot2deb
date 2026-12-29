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
//! Each remote is asked for its refs once per run ([`RemoteRefs`]). Resolving a ref to
//! the commit an `update` pins, that command's durability warning, and this probe all
//! read the same answer.
//!
//! The classification of a listing ([`classify_refs`]) is pure and unit-tested. The
//! network (the `ls-remote` and the bounded ancestry fetch) is the side-effecting shell.
//! It never mutates anything and never writes a lock.

use crate::error::EngineError;
use crate::git;
use boot2deb_core::sources::{is_full_sha, normalize_ref};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// How long a remote has to list its refs, and to give the history of them. A
/// huge-history repository (the FFmpeg base) is then reported as `skipped` rather than
/// waited for.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a remote has to give one commit by its id.
const BY_ID_TIMEOUT: Duration = Duration::from_secs(30);
/// The most remotes asked at the same time.
pub const MAX_AT_ONCE: usize = 8;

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
/// It needs no request beyond the listing that resolved the ref
/// ([`RemoteRefs::pin_warning`]). `verify-sources` makes the full reachability check
/// ([`RemoteRefs::probe_all`]).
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

/// `f` of every item, up to [`MAX_AT_ONCE`] at a time, in the order of `items`.
///
/// For requests to upstream servers. A request waits for its answer and computes little,
/// so the bound protects the servers rather than this machine.
///
/// # Panics
///
/// When `f` does.
pub fn at_once<T: Sync, R: Send + Sync>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let results: Vec<OnceLock<R>> = items.iter().map(|_| OnceLock::new()).collect();
    std::thread::scope(|scope| {
        for _ in 0..items.len().min(MAX_AT_ONCE) {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(item) = items.get(i) else { break };
                let _ = results[i].set(f(item));
            });
        }
    });
    results
        .into_iter()
        .map(|r| r.into_inner().expect("every item was taken"))
        .collect()
}

/// The refs `url` advertises, from one `git ls-remote` with [`ANSWER_TIMEOUT`] to answer.
fn ls_remote(url: &str, limit: Duration) -> Result<Vec<LsRef>, String> {
    // A URL that starts with `-` could be read as an option by git.
    git::reject_optionlike("source", url).map_err(|e| e.to_string())?;
    let mut cmd = git::network_command(None);
    cmd.args(["ls-remote", "--end-of-options", url]);
    let out = git::within(cmd, &format!("ls-remote {url}"), limit).map_err(reason)?;
    Ok(parse_ls_remote(&String::from_utf8_lossy(&out.stdout)))
}

/// Why git failed, as the one line a survey's row has room for.
fn reason(error: EngineError) -> String {
    match error {
        EngineError::CommandFailed { stderr, .. } if !stderr.is_empty() => {
            stderr.lines().next().unwrap_or_default().to_string()
        }
        other => other.to_string(),
    }
}

/// What one remote answered when asked for its refs.
type Listing = Arc<OnceLock<Result<Vec<LsRef>, String>>>;

/// The refs of the git remotes a command reads, each listed once.
///
/// A command asks one remote about several pins, and `update` asks about each pin twice:
/// to resolve it, and for its durability. The first question lists a remote's refs and
/// the rest are lookups.
///
/// A remote that does not answer is not asked again either. Every question about it has
/// the same error, so a dead server costs one timeout and not one per pin.
#[derive(Debug, Default)]
pub struct RemoteRefs {
    listings: Mutex<BTreeMap<String, Listing>>,
    /// Set once the expected remotes have been asked.
    asked: OnceLock<()>,
}

impl RemoteRefs {
    /// With the remotes the command is going to ask about. The first question asks all of
    /// them at once. A remote that is not among them is asked when a question needs it.
    pub fn expecting(urls: impl IntoIterator<Item = String>) -> Self {
        let listings = urls.into_iter().map(|url| (url, Listing::default()));
        RemoteRefs {
            listings: Mutex::new(listings.collect()),
            asked: OnceLock::new(),
        }
    }

    fn known(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Listing>> {
        self.listings.lock().expect("no holder of the map panics")
    }

    /// The listing of `url`, from the remote unless it has been asked before.
    fn listing(&self, url: &str) -> Listing {
        self.asked.get_or_init(|| {
            let expected: Vec<_> = self.known().clone().into_iter().collect();
            at_once(&expected, |(url, listing)| {
                listing.get_or_init(|| ls_remote(url, ANSWER_TIMEOUT));
            });
        });
        let listing = self.known().entry(url.to_string()).or_default().clone();
        listing.get_or_init(|| ls_remote(url, ANSWER_TIMEOUT));
        listing
    }

    /// The refs `url` advertises.
    ///
    /// # Errors
    ///
    /// The reason the remote gave no answer, as one line for a survey to report in its
    /// row. It is a network failure, the time limit, or a URL git could read as an option.
    pub fn advertised(&self, url: &str) -> Result<Vec<LsRef>, String> {
        let listing = self.listing(url);
        listing.get().expect("`listing` fills the cell").clone()
    }

    /// The commit `reference` leads to in `url`, for a lock to pin.
    ///
    /// The ref is a tag or a branch, and a tag wins over a branch of the same name. An
    /// annotated tag gives the commit it is on. A full commit id is returned as it is, in
    /// lowercase and with no question to the remote. Lowercase is the form git prints, so
    /// a build can compare the pin with a checkout's `HEAD`.
    ///
    /// # Errors
    ///
    /// [`EngineError::RefNotFound`] when the remote has no such tag or branch, and
    /// [`EngineError::CommandFailed`] when it did not answer.
    pub fn resolve(&self, url: &str, reference: &str) -> Result<String, EngineError> {
        if is_full_sha(reference) {
            return Ok(normalize_ref(reference));
        }
        let refs = self
            .advertised(url)
            .map_err(|stderr| EngineError::CommandFailed {
                command: "git".into(),
                context: format!("ls-remote {url} for {reference}"),
                status: None,
                stderr,
            })?;
        pick_commit(&refs, reference).ok_or_else(|| EngineError::RefNotFound {
            url: url.to_string(),
            reference: reference.to_string(),
        })
    }

    /// Classify a pin's durability from the refs alone, for `update`'s warning.
    pub fn pin_warning(&self, url: &str, reference: &str, commit: &str) -> PinWarning {
        let refs = match self.advertised(url) {
            Ok(refs) => refs,
            Err(reason) => return PinWarning::Skipped(reason),
        };
        match classify_refs(&refs, reference, commit) {
            RefVerdict::TagTarget(_) => PinWarning::Durable,
            RefVerdict::BranchTip(branch) => PinWarning::Ephemeral(branch),
            RefVerdict::NotAdvertised { .. } => PinWarning::Unadvertised,
        }
    }

    /// The durability of one pin against its configured `url`.
    ///
    /// The listing settles a tag's commit and a branch's tip. A commit that is neither
    /// is put through a bounded ancestry check: a fetch of every ref's history, and a
    /// fetch of the commit by its id. That tells a commit a branch still leads to from an
    /// orphaned one. A repository with too much history to fetch is reported on its by-id
    /// answer.
    fn probe(&self, url: &str, reference: &str, commit: &str) -> Durability {
        let refs = match self.advertised(url) {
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

    /// The durability of every pin, in the order of `pins`: `(url, reference, commit)`.
    ///
    /// Recipes share most of their pins, so each distinct one is probed once, and several
    /// at the same time. No remote is changed and no lock is written.
    pub fn probe_all(&self, pins: &[(&str, &str, &str)]) -> Vec<Durability> {
        let distinct: Vec<_> = pins.iter().collect::<BTreeSet<_>>().into_iter().collect();
        let verdicts = at_once(&distinct, |(url, reference, commit)| {
            self.probe(url, reference, commit)
        });
        let verdicts: BTreeMap<_, _> = distinct.into_iter().zip(verdicts).collect();
        pins.iter().map(|pin| verdicts[pin].clone()).collect()
    }
}

/// The commit of `reference` in a remote's listing: the peeled line of an annotated tag
/// before the tag object, and a tag before a branch of the same name.
fn pick_commit(refs: &[LsRef], reference: &str) -> Option<String> {
    [
        format!("refs/tags/{reference}^{{}}"),
        format!("refs/tags/{reference}"),
        format!("refs/heads/{reference}"),
    ]
    .iter()
    .find_map(|name| refs.iter().find(|r| r.name == *name))
    .map(|r| r.sha.clone())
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
    // A repository each: the by-id fetch is shallow, and it must not find the commit in
    // what the history fetch left behind.
    let (history_repo, by_id_repo) = (tmp.path().join("history"), tmp.path().join("by-id"));
    for dir in [&history_repo, &by_id_repo] {
        let made = std::fs::create_dir(dir)
            .map_err(|e| EngineError::io(dir, e))
            .and_then(|()| git::checked(Some(dir), &["init", "-q"], "init a scratch repository"));
        if let Err(e) = made {
            return Durability::Skipped(reason(e));
        }
    }
    let reached = history_contains(&history_repo, url, commit).map_err(reason);
    let served_by_id = reached != Ok(true)
        && git::within(
            git::by_id_command(&by_id_repo, url, commit),
            "fetch the commit by its id",
            BY_ID_TIMEOUT,
        )
        .is_ok();
    let ref_gone = ref_branch.is_none() && !is_full_sha(reference);
    ancestry_verdict(reached, served_by_id, ref_gone.then_some(reference))
}

/// Whether any branch or tag of `url` reaches `commit`, from a bounded fetch of all their
/// commits into the empty repository `dir`.
fn history_contains(dir: &Path, url: &str, commit: &str) -> Result<bool, EngineError> {
    git::within(
        git::commits_command(dir, url),
        "fetch the history",
        ANSWER_TIMEOUT,
    )?;
    git::refs_reach(dir, commit)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testrepo::TestRepo;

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

    /// A history of `past`, then a commit no branch has any more, then the tip.
    #[test]
    fn a_probe_tells_a_past_commit_from_one_its_server_only_serves_by_id() {
        let tmp = tempfile::tempdir().unwrap();
        let origin = TestRepo::init(tmp.path());
        origin.serve_any_commit();
        let past = origin.commit("past");
        let dropped = origin.commit("dropped");
        origin.git(&["reset", "-q", "--hard", &past]);
        let tip = origin.commit("tip");
        origin.git(&["tag", "v1"]);

        let url = origin.url();
        let absent = "0123456789".repeat(4);
        let pins = [&past, &dropped, &past, &absent, &tip].map(|c| (url.as_str(), "main", &**c));
        let verdicts = RemoteRefs::default().probe_all(&pins);
        let labels: Vec<_> = verdicts.iter().map(Durability::label).collect();
        let expected = ["ephemeral", "ORPHANED", "ephemeral", "ORPHANED", "durable"];
        assert_eq!(labels, expected, "{verdicts:?}");
        assert!(verdicts[1].detail().contains("still serves it by id"));
        assert!(verdicts[3].detail().contains("only in a local checkout"));
    }

    #[test]
    fn a_probe_skips_an_optionlike_url() {
        let commit = "0".repeat(40);
        let pin = ("--upload-pack=touch /tmp/x", "v1", commit.as_str());
        let verdicts = RemoteRefs::default().probe_all(&[pin]);
        assert_eq!(verdicts[0].label(), "skipped");
    }

    #[test]
    fn a_ref_resolves_to_its_tags_commit_before_a_branch() {
        let object = "1111111111111111111111111111111111111111";
        let commit = "c9acdc466e9aa96352f658b9276aa8a45b8e817d";
        let branch = "abc1230000000000000000000000000000000000";
        let refs = [
            r(branch, "refs/heads/v7.1.1"),
            r(branch, "refs/heads/main"),
            r(object, "refs/tags/v7.1.1"),
            r(commit, "refs/tags/v7.1.1^{}"),
            r(object, "refs/tags/light"),
            // Not a ref of the names above, though each ends as one does.
            r(object, "refs/pull/1/main"),
            r(object, "refs/heads/feature/other"),
        ];
        assert_eq!(pick_commit(&refs, "v7.1.1").as_deref(), Some(commit));
        assert_eq!(pick_commit(&refs, "light").as_deref(), Some(object));
        assert_eq!(pick_commit(&refs, "main").as_deref(), Some(branch));
        assert_eq!(pick_commit(&refs, "other"), None);
    }

    #[test]
    fn a_remote_is_listed_once_however_many_questions_are_asked() {
        let tmp = tempfile::tempdir().unwrap();
        let origin = TestRepo::init(tmp.path());
        let first = origin.commit("first");
        origin.git(&["tag", "-a", "-m", "release", "v1"]);
        let url = origin.url();
        let remotes = RemoteRefs::expecting([url.clone()]);
        assert_eq!(remotes.resolve(&url, "v1").unwrap(), first);

        // The answers are the listing's, although the remote is gone.
        std::fs::remove_dir_all(tmp.path().join(".git")).unwrap();
        assert_eq!(remotes.resolve(&url, "main").unwrap(), first);
        assert_eq!(remotes.pin_warning(&url, "v1", &first), PinWarning::Durable);
        assert!(matches!(
            remotes.resolve(&url, "v2"),
            Err(EngineError::RefNotFound { .. })
        ));
        // A remote nobody announced is asked when it is needed.
        let unknown = RemoteRefs::expecting([]).resolve(&url, "main");
        assert!(matches!(unknown, Err(EngineError::CommandFailed { .. })));
    }

    #[test]
    fn a_full_commit_id_resolves_to_its_lowercase_form_without_network() {
        let upper = "C9ACDC466E9AA96352F658B9276AA8A45B8E817D";
        let resolved = RemoteRefs::default().resolve("unused://url", upper);
        assert_eq!(resolved.unwrap(), upper.to_lowercase());
    }

    #[test]
    fn a_remote_that_never_answers_is_given_up_on() {
        // The connection is accepted by the listener's backlog and nothing is ever sent,
        // over a transport git's http low-speed abort does not cover.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("git://{}/r.git", silent.local_addr().unwrap());
        let start = std::time::Instant::now();
        let why = ls_remote(&url, Duration::from_secs(1)).unwrap_err();
        assert!(why.contains("no answer within 1s"), "{why}");
        assert!(start.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn items_are_answered_in_their_order_and_no_more_than_the_limit_at_once() {
        let running = AtomicUsize::new(0);
        let items: Vec<usize> = (0..3 * MAX_AT_ONCE).collect();
        let doubled = at_once(&items, |n| {
            let now = running.fetch_add(1, Ordering::SeqCst) + 1;
            std::thread::sleep(Duration::from_millis(2));
            running.fetch_sub(1, Ordering::SeqCst);
            (now <= MAX_AT_ONCE, n * 2)
        });
        let expected: Vec<_> = items.iter().map(|n| (true, n * 2)).collect();
        assert_eq!(doubled, expected);
        assert!(at_once(&[], |n: &usize| *n).is_empty());
    }
}
