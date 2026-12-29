//! Asking the configured archives about a recipe's package set, before a build.
//!
//! [`check`] asks two questions, because they fail differently.
//!
//! The first is whether each name is there at all. A top-level include that matches
//! nothing fails the *whole* resolve. A batch of names would then report that they were
//! not all there, and never which were not. This reads the release and the package
//! indexes and computes no closure, so it costs one index download however many names
//! are asked about.
//!
//! The second is what the names *depend* on. A package can be present while a versioned
//! dependency of its own is absent from the suite. It installs, and nothing in the rootfs
//! can then be configured. Only a resolve sees that, and the resolver reports every
//! refusal it meets rather than the first. One pass therefore reports the whole list a
//! user has to correct.
//!
//! Both questions are put to one provisioner, over one download of the indexes, so both
//! results describe one state of the archive. Both are read-only and network-only, and run
//! before anything is built.

use crate::archfetch::ArchiveFetch;
use crate::bootstrap::Archive;
use crate::error::{cage_message, EngineError};
use crate::rootfs::{feature_repositories, AptRepo};
use boot2deb_core::model::ImageBuild;
use ferroday_cage::provision::debian::{
    Debian, DebianError, DebianEvent, DebianObserver, Priority,
};
use ferroday_cage::provision::{Fetch, FetchError, FetchRequest};
use std::collections::HashMap;
use std::io::Write;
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
    /// Packages the archives do not offer at all, sorted: what the query is for.
    pub missing: Vec<String>,
}

impl AvailabilityReport {
    /// Whether every queried name resolves, directly or as a virtual package.
    pub fn is_complete(&self) -> bool {
        self.missing.is_empty()
    }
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

/// What [`check`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageSetReport {
    /// The names that the archives offer, and those they do not.
    pub availability: AvailabilityReport,
    /// What the names' dependencies resolved to. `None` when a name is missing. That
    /// name would refuse its own dependency group too, so a resolution would report the
    /// same fact twice.
    pub closure: Option<ClosureReport>,
}

/// An [`ArchiveFetch`] that keeps every body it fetched, for a provisioner that is asked
/// two questions and reads the same release and indexes for each.
///
/// What it keeps is as large as the indexes, so it is for a provisioner that downloads no
/// package. Failures are not kept.
#[derive(Default)]
struct RememberingFetch {
    inner: ArchiveFetch,
    bodies: HashMap<String, Vec<u8>>,
}

/// Copies what passes through to `sink` into `kept`.
struct Tee<'a> {
    sink: &'a mut dyn Write,
    kept: Vec<u8>,
}

impl Write for Tee<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        // The sink first: it bounds the length, and what it refuses is not kept.
        let written = self.sink.write(buf)?;
        self.kept.extend_from_slice(&buf[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.sink.flush()
    }
}

impl Fetch for RememberingFetch {
    fn fetch(
        &mut self,
        request: &FetchRequest<'_>,
        sink: &mut dyn Write,
    ) -> Result<(), FetchError> {
        if let Some(body) = self.bodies.get(request.url()) {
            return sink
                .write_all(body)
                .map_err(FetchError::at("reading the body", request.url()));
        }
        let mut tee = Tee {
            sink,
            kept: Vec::new(),
        };
        self.inner.fetch(request, &mut tee)?;
        self.bodies.insert(request.url().to_string(), tee.kept);
        Ok(())
    }
}

/// Ask the archives a build would resolve against whether they offer `names`, and whether
/// everything the names depend on can be installed.
///
/// The archives are the build's own. They are every pocket of its suite at the image's
/// components, with any snapshot backstop, plus the repositories of the selected
/// features. A package that exists only in a feature's own repository (Jellyfin's, say)
/// is therefore found where the recipe expects it. The build's **local** `.deb` pool is
/// not among them: it contains what a build produces, and nothing has been produced yet.
///
/// The closure is resolved under the settings the rootfs bootstrap uses. The base priority
/// seeds the same essential band. A group whose only satisfier the recipe excluded is
/// refused here as it is in a build. Nothing is downloaded past the indexes.
///
/// `archive` is the build's resolved [`Archive`], and `keyring` the distribution's
/// vendored archive keyring.
///
/// A refused resolution is reported, not raised: the refusals and conflicts *are* the
/// answer, and a caller wants all of them rather than the first.
///
/// # Errors
///
/// [`EngineError::Bootstrap`] when the archives cannot be configured, or when the
/// release or an index cannot be fetched or verified. Also when the resolution is
/// refused without naming a refusal or a conflict, since a report could not tell that
/// from a set that closes.
pub fn check(
    ib: ImageBuild,
    archive: &Archive,
    keyring: &Path,
    apt_sources: &[AptRepo],
    names: &[String],
) -> Result<PackageSetReport, EngineError> {
    let ImageBuild { build, image } = ib;
    let configure = format!("configure the {} {} archives", build.arch, image.suite);
    let mut builder = archive
        .configure(
            Debian::builder(archive.suite()).architecture(build.arch.debian_arch()),
            &image.components,
            keyring,
        )?
        .fetcher(RememberingFetch::default())
        .base_priority(Priority::Important)
        .include(names.iter().cloned())
        .exclude(image.rootfs_exclude.iter().cloned());
    for repo in feature_repositories(apt_sources)? {
        builder = builder.repository(repo);
    }
    let mut debian = builder.build().map_err(failed(&configure))?;
    let availability = available(&mut debian, names)?;
    let closure = if availability.is_complete() {
        Some(closure(&mut debian)?)
    } else {
        None
    };
    Ok(PackageSetReport {
        availability,
        closure,
    })
}

/// The `Bootstrap` error a provisioner failure becomes, naming what was being done.
fn failed(context: &str) -> impl FnOnce(DebianError) -> EngineError + '_ {
    move |e| EngineError::Bootstrap {
        context: context.to_string(),
        message: cage_message(&e),
    }
}

/// Which of `names` the archives `debian` is configured with offer.
fn available(debian: &mut Debian, names: &[String]) -> Result<AvailabilityReport, EngineError> {
    let available = debian
        .available()
        .map_err(failed("read the archive package indexes"))?;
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

/// The refusals and conflicts a resolution reports on its way to failing.
///
/// The events and the error contain the same set, and neither is a summary of the other —
/// but only the events keep the fields apart, so they are what this reads.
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

/// Resolve the closure of the packages `debian` is configured to include.
fn closure(debian: &mut Debian) -> Result<ClosureReport, EngineError> {
    let mut refused = Refused::default();
    let resolved = debian.observe(&mut refused).resolve();
    let Refused {
        refusals,
        conflicts,
    } = refused;
    let installed = match resolved {
        Ok(plan) => Some(plan.packages.len()),
        // The resolver's own refusal, already collected above as events. One that named
        // nothing is raised: as a report it would read as a set that closes.
        Err(DebianError::Resolve { .. }) if !refusals.is_empty() || !conflicts.is_empty() => None,
        Err(other) => return Err(failed("resolve the recipe's package set")(other)),
    };
    Ok(ClosureReport {
        installed,
        refusals,
        conflicts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The two questions read one download: a second fetch of a URL is served from the
    /// first one's bytes, and a failure is asked again.
    #[test]
    fn a_body_is_fetched_once_and_a_failure_is_not_remembered() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("InRelease");
        let url = format!("file://{}", file.display());
        let mut fetch = RememberingFetch::default();
        let mut get = || {
            let mut body = Vec::new();
            fetch
                .fetch(&FetchRequest::new(&url), &mut body)
                .map(|()| body)
        };
        assert!(get().is_err(), "nothing is there yet");
        std::fs::write(&file, b"first").unwrap();
        assert_eq!(get().unwrap(), b"first");
        std::fs::write(&file, b"second").unwrap();
        assert_eq!(get().unwrap(), b"first", "the archive was read twice");
    }

    /// The archives of a check are the build's own, and its transport reaches the ones a
    /// build's does.
    #[test]
    fn a_check_fetches_over_https() {
        let build = crate::test_support::rk1_build();
        let (archive, _) = crate::bootstrap::https_archive("forky");
        let refused = check(
            build.as_image().unwrap(),
            &archive,
            &crate::bootstrap::test_keyring(),
            &[],
            &["dpkg".into()],
        )
        .unwrap_err();
        assert!(refused.to_string().contains("over https"), "{refused}");
    }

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
