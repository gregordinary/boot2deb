//! Asking the configured archives about a recipe's package set, before a build.
//!
//! Two questions, asked separately because they fail differently.
//!
//! [`available`] is the read half of a resolve and nothing more. It downloads the
//! release and the package indexes, projects the names out of them, and stops. No
//! closure is computed, no `.deb` is fetched, and the answer is served for an
//! architecture the host cannot execute. It therefore costs one index download however
//! many names are asked about, where a resolve per name would re-fetch that index every
//! time.
//!
//! It exists because a top-level include that matches nothing fails the *whole*
//! resolve. A batch of names would otherwise report that they were not all there, and
//! never which were not.
//!
//! [`closure`] then asks what the names *depend* on. A name being in the archive says
//! nothing about its dependencies being there, and that gap is not hypothetical. A
//! package can be present, install, and leave the rootfs unable to configure anything.
//! The cause is a versioned dependency of its own, absent from the suite. Only a
//! resolve sees that, and the resolver reports every refusal it meets rather than the
//! first. One pass therefore reports the whole list a user has to correct.
//!
//! Both are read-only and network-only, and both run before anything is built.

use crate::archfetch::ArchiveFetch;
use crate::bootstrap::Archive;
use crate::error::{cage_message, EngineError};
use crate::rootfs::{feature_repositories, AptRepo};
use boot2deb_core::model::ImageBuild;
use ferroday_cage::provision::debian::{
    Debian, DebianBuilder, DebianError, DebianEvent, DebianObserver, Priority,
};
use std::path::Path;

/// What the configured archives said about one batch of package names.
///
/// [`present`](Self::present) and [`missing`](Self::missing) partition the query set, so
/// the two together are exactly what was asked. [`provided`](Self::provided) annotates
/// some of `present` rather than adding to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailabilityReport {
    /// Every queried name the archives resolve, sorted — as a real package, as a name
    /// something `Provides`, or as both.
    pub present: Vec<String>,
    /// The providers of each resolvable name something `Provides`, sorted by name.
    ///
    /// An annotation over [`present`](Self::present), not a separate class, because the
    /// two are not exclusive. `dhcpcd` in a modern suite is a real package *and* a name
    /// other packages provide. A report that split them would have to pick one and be
    /// wrong either way. What this adds is that apt has a choice here. A name with
    /// providers can be satisfied by something other than the package of that name.
    pub provided: Vec<(String, Vec<String>)>,
    /// Names the archives do not offer at all, sorted — the answer the query is for.
    pub missing: Vec<String>,
}

impl AvailabilityReport {
    /// Whether every queried name resolves, directly or as a virtual package.
    pub fn is_complete(&self) -> bool {
        self.missing.is_empty()
    }
}

/// The `Bootstrap` error a provisioner failure becomes, naming what was being done.
///
/// One definition because both questions here fail into the same variant, and a reader
/// comparing two `context` strings should be comparing the strings rather than two
/// spellings of the same closure.
fn bootstrap_failure() -> impl Fn(&str) -> Box<dyn Fn(DebianError) -> EngineError> {
    |context: &str| {
        let context = context.to_string();
        Box::new(move |e: DebianError| EngineError::Bootstrap {
            context: context.clone(),
            message: cage_message(&e),
        })
    }
}

/// The archives a build would resolve against, configured but not yet read.
///
/// Shared by both questions deliberately: verifying against a different archive than the
/// one the other question asks — or than the build itself resolves from — would not be a
/// verification.
///
/// The build's **local** `.deb` pool is not among them. It contains what a build
/// produces, and nothing has been produced yet.
fn archives<'a>(
    ib: ImageBuild<'a>,
    archive: &Archive,
    keyring: &Path,
    apt_sources: &[AptRepo],
) -> Result<DebianBuilder, EngineError> {
    let ImageBuild { build, image } = ib;
    // No `include`, no `exclude`, no base priority here: what the archives offer is
    // shaped by none of them, and the caller that does resolve a closure adds its own
    // `include`. Nor an identity map or a cache dir — nothing is unpacked, and nothing
    // is downloaded past the indexes.
    let b = Debian::builder(archive.suite())
        .architecture(build.arch.debian_arch())
        // The same transport a build uses, so a feature repository this can reach is
        // one the build can reach and vice versa — see [`ArchiveFetch`].
        .fetcher(ArchiveFetch::new());
    // Every pocket a build resolves against, at the image's own components and with
    // the same stale-release posture, so a package an update pocket contains is found
    // where the build will find it.
    let mut b = archive.configure(b, &image.components, keyring)?;
    for repo in feature_repositories(apt_sources)? {
        b = b.repository(repo);
    }
    Ok(b)
}

/// Ask the archives a build would resolve against which of `names` they offer.
///
/// The archives are the build's own: every pocket of its suite with any snapshot
/// backstop, plus every repository the selected features contribute. A package that exists only
/// in a feature's own repository (Jellyfin's, say) is therefore found where the recipe
/// expects it. The build's **local** `.deb` pool is deliberately not among them: it
/// contains what a build produces, and nothing has been produced yet.
///
/// `archive` is the build's resolved [`Archive`], and `keyring` the distribution's
/// vendored archive keyring.
///
/// # Errors
///
/// [`EngineError::Bootstrap`] when the archives cannot be configured, or when the
/// release or an index cannot be fetched or verified. Those are the same failures a
/// resolve's read half has, surfaced before a build rather than during one.
pub fn available(
    ib: ImageBuild,
    archive: &Archive,
    keyring: &Path,
    apt_sources: &[AptRepo],
    names: &[String],
) -> Result<AvailabilityReport, EngineError> {
    let ImageBuild { build, image } = ib;
    let fail = bootstrap_failure();
    let mut debian = archives(ib, archive, keyring, apt_sources)?
        .build()
        .map_err(fail(&format!(
            "configure the {} {} archives",
            build.arch, image.suite
        )))?;

    let available = debian
        .available()
        .map_err(fail("read the archive package indexes"))?;

    let mut report = AvailabilityReport {
        present: Vec::new(),
        provided: Vec::new(),
        missing: Vec::new(),
    };
    for name in names {
        if !available.contains(name) {
            report.missing.push(name.clone());
            continue;
        }
        report.present.push(name.clone());
        // A package that provides its own name — a metapackage over a `-base` split, as
        // `dhcpcd` is — would otherwise be reported as its own alternative, which says
        // nothing. What the annotation is for is the *other* packages that could satisfy
        // the name, so the self-provider is dropped and a name left with none is not
        // annotated at all.
        let providers: Vec<String> = available
            .providers(name)
            .filter(|provider| *provider != name.as_str())
            .map(str::to_string)
            .collect();
        if !providers.is_empty() {
            report.provided.push((name.clone(), providers));
        }
    }
    report.present.sort();
    report.provided.sort();
    report.missing.sort();
    Ok(report)
}

/// One dependency a resolution could not satisfy.
///
/// The three fields are the resolver's own account of the refusal, kept apart rather
/// than pre-formatted into a sentence. A caller rendering JSON wants them separate, and
/// a caller rendering a line wants to join them its own way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// What could not be supplied: a dependency group as the archive declares it,
    /// alternatives included, or a package name the recipe asked for directly.
    pub requirement: String,
    /// Who asked for it — a selected package whose dependency it was, or the install
    /// list, which is the recipe's own `rootfs_packages`.
    pub required_by: String,
    /// Why it could not be: the name is absent, it is excluded, or the archive contains
    /// it only at a version the constraint rules out.
    pub reason: String,
}

/// Two packages a resolution would install together that cannot be installed together:
/// one states a `Conflicts` or `Breaks` entry naming the other.
///
/// Kept apart from a [`Refusal`]: neither package is missing, so there is no
/// requirement to supply. The remedy is to drop one of the two.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    /// The package stating the entry, as `name version`.
    pub stated_by: String,
    /// The entry as its field states it: `Conflicts: mail-transport-agent`, or
    /// `Breaks: libfoo1 (<< 2.0)`.
    pub relation: String,
    /// The package the entry applies to, as `name version`.
    pub against: String,
}

/// What resolving a recipe's package set against the configured archives produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosureReport {
    /// How many packages the closure came to, or `None` where it did not close.
    ///
    /// An `Option` rather than a zero. A resolution that refused something never
    /// finished selecting, so it has no size. A count of nothing would read as a set
    /// that closed empty. The caller renders the two differently because they are
    /// different results.
    pub installed: Option<usize>,
    /// Every dependency the resolution refused, in the order it met them.
    pub refusals: Vec<Refusal>,
    /// Every pair of packages the resolution would select that clash, in the order it
    /// met them.
    pub conflicts: Vec<Conflict>,
}

impl ClosureReport {
    /// Whether the package set closes. Every dependency of everything in it is
    /// satisfiable from the archives this build resolves against. Nothing it would
    /// select clashes with anything else it would select.
    pub fn is_complete(&self) -> bool {
        self.refusals.is_empty() && self.conflicts.is_empty()
    }
}

/// Resolve the dependency closure of `names` against the archives a build would use.
///
/// This is the question [`available`] does not ask. A name being in the archive says
/// nothing about its dependencies being there. A package whose dependency is absent
/// installs anyway, because dpkg configures with `--force-depends`. That leaves a
/// rootfs that cannot configure packages at all, including unrelated ones. The failure
/// then surfaces long after the build, on hardware, as a broken image.
///
/// Nothing is downloaded past the indexes: the resolution is computed from them and
/// stopped before the first `.deb`. So this costs what [`available`] costs plus the
/// closure, and returns before any node has compiled.
///
/// A refused resolve is reported, not raised: the refusals and conflicts *are* the
/// answer, and a caller wants all of them rather than the first. Anything else that goes
/// wrong is still an error, whether an unreachable mirror or an unverifiable release.
/// That is a failure to ask the question rather than an answer to it.
///
/// # Errors
///
/// [`EngineError::Bootstrap`] when the archives cannot be configured, or when the
/// release or an index cannot be fetched or verified. Also when the resolution is
/// refused without naming a refusal or a conflict, since a report could not tell that
/// from a set that closes.
pub fn closure(
    ib: ImageBuild,
    archive: &Archive,
    keyring: &Path,
    apt_sources: &[AptRepo],
    names: &[String],
) -> Result<ClosureReport, EngineError> {
    /// Collects the refusals and conflicts a resolution reports on its way to failing.
    ///
    /// The events and the error contain the same set, and neither is a summary of the
    /// other — but only the events keep the fields apart, so they are what this reads.
    #[derive(Default)]
    struct Refused {
        refusals: Vec<Refusal>,
        conflicts: Vec<Conflict>,
    }

    impl DebianObserver for Refused {
        fn progress(&mut self, event: DebianEvent<'_>) {
            match event {
                DebianEvent::Unsatisfiable {
                    requirement,
                    required_by,
                    reason,
                    ..
                } => self.refusals.push(Refusal {
                    requirement: requirement.to_string(),
                    required_by: required_by.to_string(),
                    reason: reason.to_string(),
                }),
                DebianEvent::Conflict {
                    stated_by,
                    relation,
                    against,
                    ..
                } => self.conflicts.push(Conflict {
                    stated_by: stated_by.to_string(),
                    relation: relation.to_string(),
                    against: against.to_string(),
                }),
                _ => {}
            }
        }
    }

    let ImageBuild { build, image } = ib;
    let fail = bootstrap_failure();
    // The same three settings the rootfs bootstrap resolves under, because a closure
    // computed under different ones would not be this build's closure. The base priority
    // seeds the same essential band, and `exclude` matters most: a group whose only
    // satisfier the recipe excluded is refused in a build, and a check that did not
    // exclude it would pass and let the build fail later. `extra_packages` is not here —
    // it is a flag on one invocation rather than anything the recipe declares.
    let mut debian = archives(ib, archive, keyring, apt_sources)?
        .base_priority(Priority::Important)
        .include(names.iter().cloned())
        .exclude(image.rootfs_exclude.iter().cloned())
        .build()
        .map_err(fail(&format!(
            "configure the {} {} archives",
            build.arch, image.suite
        )))?;

    let mut refused = Refused::default();
    let resolved = debian.observe(&mut refused).resolve();
    match resolved {
        Ok(plan) => Ok(ClosureReport {
            installed: Some(plan.packages.len()),
            refusals: refused.refusals,
            conflicts: refused.conflicts,
        }),
        // The resolver's own refusal, already collected above as events. Reported rather
        // than raised, so the caller renders the list. One that named nothing is raised:
        // as a report it would read as a set that closes.
        Err(DebianError::Resolve { .. })
            if !refused.refusals.is_empty() || !refused.conflicts.is_empty() =>
        {
            Ok(ClosureReport {
                installed: None,
                refusals: refused.refusals,
                conflicts: refused.conflicts,
            })
        }
        Err(other) => Err(fail("resolve the recipe's package set")(other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A clash between two packages leaves nothing missing, so a report holding one and
    /// no refusal must still read as a set that does not close.
    #[test]
    fn a_conflict_alone_keeps_the_closure_incomplete() {
        let closes = ClosureReport {
            installed: Some(212),
            refusals: Vec::new(),
            conflicts: Vec::new(),
        };
        assert!(closes.is_complete());

        let clashes = ClosureReport {
            installed: None,
            refusals: Vec::new(),
            conflicts: vec![Conflict {
                stated_by: "exim4-daemon-light 4.98-1".into(),
                relation: "Conflicts: mail-transport-agent".into(),
                against: "postfix 3.9.1-1".into(),
            }],
        };
        assert!(!clashes.is_complete());
    }
}
