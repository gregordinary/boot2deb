//! The archive every bootstrap resolves against: the build's suite, pocket by pocket,
//! with the mirrors each pocket is fetched from.
//!
//! Each provisioned root draws on one [`Archive`]: the cross and packaging roots, the
//! target-arch sandbox, the image rootfs, and the availability queries. The archive is
//! built once from the resolved [distro](boot2deb_core::distro::ResolvedDistro) and
//! the snapshot mode. A build whose compiler and image resolved against different
//! archives therefore cannot be expressed.
//!
//! Every pocket the suite publishes is a source, not only the release pocket. An image
//! therefore ships the fixes published since its release, and the compiler that built
//! its kernel comes from the same archive state.

use crate::archfetch::ArchiveFetch;
use crate::error::{cage_message, EngineError};
use boot2deb_core::distro::{Pocket, ResolvedDistro};
use boot2deb_core::lock::{SnapshotMode, SnapshotPin};
use ferroday_cage::provision::debian::{DebianBuilder, Repository};
use std::path::Path;

/// One pocket of an [`Archive`]: the mirror it is fetched from, and the point-in-time
/// copy that backs that mirror up, as the snapshot mode decides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PocketMirrors {
    /// The suite as the archive calls the pocket: `forky`, `forky-updates`.
    pub suite: String,
    /// The mirror the pocket is fetched from: the live mirror, or its point-in-time
    /// copy when the archive is [pinned](Archive::point_in_time) to one.
    pub mirror: String,
    /// A point-in-time copy of the archive, tried after [`mirror`](Self::mirror). It
    /// serves a file the live mirror does not, such as a version that rotated off its
    /// pool.
    ///
    /// Its release alone is accepted past its `Valid-Until`, and is checked against the
    /// moment in its URL. The live mirror's release is still checked against its own
    /// `Valid-Until`. Neither the live mirror nor whatever responds in its place can
    /// deliver an expired release.
    pub snapshot_fallback: Option<String>,
}

impl PocketMirrors {
    /// Every mirror URL of the pocket, in the order they are tried: the
    /// [`mirror`](Self::mirror), then the [`snapshot_fallback`](Self::snapshot_fallback).
    pub fn mirrors(&self) -> Vec<&str> {
        std::iter::once(self.mirror.as_str())
            .chain(self.snapshot_fallback.as_deref())
            .collect()
    }
}

/// The archive a build's bootstraps resolve against: every pocket its suite
/// publishes, release pocket first, each with its mirrors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Archive {
    /// The pockets, release first. Never empty.
    pub pockets: Vec<PocketMirrors>,
    /// Whether every pocket's [`mirror`](PocketMirrors::mirror) is a point-in-time
    /// copy (snapshot `pin`), whose release is past its `Valid-Until` by design.
    ///
    /// Every provisioner over this archive then accepts a signed but stale release on
    /// every pocket. ferroday-cage checks each release against the moment in its URL. A
    /// copy can therefore serve only the release current when it was taken. A live
    /// archive with a [`snapshot_fallback`](PocketMirrors::snapshot_fallback) is not
    /// point-in-time.
    pub point_in_time: bool,
}

impl Archive {
    /// The archive `distro` describes, under snapshot `mode`.
    ///
    /// `snapshot` is the lock's captured pin, if any. Each pocket's mirrors come from
    /// [`snapshot::pocket_mirrors`](crate::snapshot::pocket_mirrors), so every pocket is
    /// at the same point in time.
    pub fn resolve(
        distro: &ResolvedDistro,
        snapshot: Option<&SnapshotPin>,
        mode: SnapshotMode,
    ) -> Result<Archive, EngineError> {
        let pockets = distro
            .pockets
            .iter()
            .map(|pocket: &Pocket| crate::snapshot::pocket_mirrors(pocket, snapshot, mode))
            .collect::<Result<Vec<_>, EngineError>>()?;
        Ok(Archive {
            pockets,
            point_in_time: mode == SnapshotMode::Pin,
        })
    }

    /// The suite's release pocket, which every bootstrap is configured around.
    pub fn release(&self) -> &PocketMirrors {
        &self.pockets[0]
    }

    /// The suite the archive serves, as its release pocket calls it.
    pub fn suite(&self) -> &str {
        &self.release().suite
    }

    /// One line per pocket, `<suite> <mirror> <mirror>...`, in order.
    ///
    /// The form a root's cache key and a compile node's identity fold. A root
    /// bootstrapped from a different pocket set or a different mirror is a different
    /// root, and a compiler from it a different compiler.
    pub fn identity(&self) -> Vec<String> {
        self.pockets
            .iter()
            .map(|p| format!("{} {}", p.suite, p.mirrors().join(" ")))
            .collect()
    }

    /// The files a bootstrap over this archive writes into its root for the pockets
    /// beside the release one. Each pocket gets a `sources.list.d` entry and a keyring
    /// copy.
    ///
    /// The image's own apt sources replace them, so the customize step removes each
    /// one. A build root keeps them, since it is never shipped.
    pub fn pocket_entries(&self) -> Vec<String> {
        self.pockets[1..]
            .iter()
            .flat_map(|p| {
                [
                    format!("/etc/apt/sources.list.d/{}.list", p.suite),
                    format!("/usr/share/keyrings/{}.gpg", p.suite),
                ]
            })
            .collect()
    }

    /// Point `builder`, a provisioner for [`suite`](Self::suite), at this archive.
    ///
    /// The release pocket becomes the primary repository: its mirrors, `components`,
    /// and `keyring`. Each further pocket joins as a [`Repository`] of its own, named
    /// for its suite and verified against the same keyring.
    ///
    /// A [point-in-time](Archive::point_in_time) archive relaxes the release freshness
    /// check on every one of them. A pocket's
    /// [`snapshot_fallback`](PocketMirrors::snapshot_fallback) joins as the
    /// provisioner's snapshot backstop, which relaxes the check for the backstop alone.
    ///
    /// The transport is [`ArchiveFetch`], for every repository the builder has or gets.
    /// The library's own client refuses `https://`, which the snapshot archives and some
    /// feature repositories use. It is set here because every provisioner passes through
    /// here, so no root can be one that only fetches over plain HTTP.
    pub(crate) fn configure(
        &self,
        builder: DebianBuilder,
        components: &[String],
        keyring: &Path,
    ) -> Result<DebianBuilder, EngineError> {
        let release = self.release();
        let mut builder = builder
            .fetcher(ArchiveFetch::new())
            .mirror(&release.mirror)
            .components(components.iter().cloned())
            .keyring(keyring)
            .allow_stale_release(self.point_in_time);
        if let Some(snapshot) = &release.snapshot_fallback {
            builder = builder.snapshot_fallback(snapshot);
        }
        for pocket in &self.pockets[1..] {
            let mut repo = Repository::builder(&pocket.suite)
                .mirror(&pocket.mirror)
                .components(components.iter().cloned())
                .keyring(keyring)
                .allow_stale_release(self.point_in_time)
                .name(&pocket.suite);
            if let Some(snapshot) = &pocket.snapshot_fallback {
                repo = repo.snapshot_fallback(snapshot);
            }
            let repo = repo.build().map_err(|e| EngineError::Bootstrap {
                context: format!("configure the {} pocket", pocket.suite),
                message: cage_message(&e),
            })?;
            builder = builder.repository(repo);
        }
        Ok(builder)
    }
}

/// The shipped config tree's archive for `suite`, live, with the distribution's full
/// component set: what a test standing in for a build's provisioner configures.
#[cfg(test)]
pub(crate) fn test_archive(suite: &str) -> (Archive, Vec<String>) {
    let distro = test_distro(suite);
    let archive = Archive::resolve(&distro, None, SnapshotMode::Off).expect("a live archive");
    (archive, distro.components)
}

/// The shipped config tree's distribution for `suite` on an arm64 board, resolved.
#[cfg(test)]
pub(crate) fn test_distro(suite: &str) -> ResolvedDistro {
    let root = boot2deb_core::ConfigRoot::new(test_root());
    let (name, layer) = root
        .distro_for_suite(suite, boot2deb_core::Arch::Arm64)
        .expect("a shipped suite");
    layer.resolve(&name, suite)
}

/// The shipped config tree's archive for `suite` on an arm64 board, at snapshot
/// `timestamp` under `mode`: what a test comparing a pinned build's roots with a live
/// one's needs.
#[cfg(test)]
pub(crate) fn test_snapshot_archive(suite: &str, timestamp: &str, mode: SnapshotMode) -> Archive {
    let root = boot2deb_core::ConfigRoot::new(test_root());
    let (name, layer) = root
        .distro_for_suite(suite, boot2deb_core::Arch::Arm64)
        .expect("a shipped suite");
    let pin = SnapshotPin {
        timestamp: timestamp.to_string(),
        mode,
    };
    Archive::resolve(&layer.resolve(&name, suite), Some(&pin), mode).expect("a snapshot archive")
}

/// The shipped Debian archive keyring. A real one, because a provisioner parses the
/// keyring it is configured with and refuses one holding no usable key.
#[cfg(test)]
pub(crate) fn test_keyring() -> std::path::PathBuf {
    test_root()
        .join(boot2deb_core::assets::KEYRING_DIR)
        .join("debian-archive-keyring.gpg")
}

/// [`test_archive`] with every pocket on an `https://` mirror that refuses the connection,
/// for [`assert_fetches_https`].
#[cfg(test)]
pub(crate) fn https_archive(suite: &str) -> (Archive, Vec<String>) {
    let (mut archive, components) = test_archive(suite);
    for pocket in &mut archive.pockets {
        pocket.mirror = "https://127.0.0.1:1/debian".into();
    }
    (archive, components)
}

/// Assert that `debian`, over [`https_archive`], gets as far as a refused connection. The
/// library's own client fails sooner, because it does not speak the scheme. Each place
/// that builds a provisioner has a test that calls this.
#[cfg(test)]
pub(crate) fn assert_fetches_https(debian: &mut ferroday_cage::provision::debian::Debian) {
    let said = match debian.resolve() {
        Ok(_) => panic!("nothing listens at the mirror"),
        Err(e) => cage_message(&e),
    };
    assert!(said.contains("over https"), "{said}");
}

/// The shipped config root, two levels above this crate.
#[cfg(test)]
fn test_root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("the workspace root")
        .to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn debian() -> ResolvedDistro {
        let pocket = |suite: &str, mirror: &str, snapshot: &str| Pocket {
            suite: suite.into(),
            mirror: mirror.into(),
            snapshot: Some(snapshot.into()),
        };
        ResolvedDistro {
            name: "debian".into(),
            pockets: vec![
                pocket(
                    "forky",
                    "http://deb.debian.org/debian",
                    "https://snapshot.debian.org/archive/debian",
                ),
                pocket(
                    "forky-updates",
                    "http://deb.debian.org/debian",
                    "https://snapshot.debian.org/archive/debian",
                ),
                pocket(
                    "forky-security",
                    "http://deb.debian.org/debian-security",
                    "https://snapshot.debian.org/archive/debian-security",
                ),
            ],
            components: vec!["main".into()],
            keyring: "debian-archive-keyring.gpg".into(),
            image_keyring: "/usr/share/keyrings/debian-archive-keyring.gpg".into(),
            virt_kernels: Default::default(),
        }
    }

    #[test]
    fn a_live_archive_contains_every_pocket_on_its_own_mirror() {
        let a = Archive::resolve(&debian(), None, SnapshotMode::Off).unwrap();
        assert!(!a.point_in_time);
        assert_eq!(a.suite(), "forky");
        assert_eq!(
            a.identity(),
            [
                "forky http://deb.debian.org/debian",
                "forky-updates http://deb.debian.org/debian",
                "forky-security http://deb.debian.org/debian-security",
            ]
        );
    }

    #[test]
    fn a_pinned_archive_holds_every_pocket_to_the_same_point_in_time() {
        let pin = SnapshotPin {
            timestamp: "20260628T083000Z".into(),
            mode: SnapshotMode::Pin,
        };
        let a = Archive::resolve(&debian(), Some(&pin), SnapshotMode::Pin).unwrap();
        assert!(a.point_in_time);
        assert_eq!(
            a.pockets[2].mirrors(),
            ["https://snapshot.debian.org/archive/debian-security/20260628T083000Z/"]
        );
        assert_eq!(
            a.pockets[1].mirrors(),
            ["https://snapshot.debian.org/archive/debian/20260628T083000Z/"]
        );
    }

    /// A snapshot backstop leaves the archive live: each pocket keeps its own mirror
    /// first, so only the backstop is excused a stale release. The identity still
    /// includes the backstop, since a root that could draw on it is a different root.
    #[test]
    fn a_fallback_archive_stays_live_with_every_pocket_backed_by_its_snapshot() {
        let pin = SnapshotPin {
            timestamp: "20260628T083000Z".into(),
            mode: SnapshotMode::Fallback,
        };
        let a = Archive::resolve(&debian(), Some(&pin), SnapshotMode::Fallback).unwrap();
        assert!(!a.point_in_time);
        assert_eq!(a.pockets[2].mirror, "http://deb.debian.org/debian-security");
        assert_eq!(
            a.pockets[2].snapshot_fallback.as_deref(),
            Some("https://snapshot.debian.org/archive/debian-security/20260628T083000Z/")
        );
        assert_eq!(
            a.identity()[2],
            "forky-security http://deb.debian.org/debian-security \
             https://snapshot.debian.org/archive/debian-security/20260628T083000Z/"
        );
    }

    /// Every mode's archive is one the provisioner accepts: a snapshot backstop on
    /// every pocket, and a stale-release posture on every pocket of a pinned one.
    #[test]
    fn every_snapshot_mode_configures_a_provisioner_the_cage_accepts() {
        use ferroday_cage::provision::debian::Debian;
        for mode in [SnapshotMode::Off, SnapshotMode::Fallback, SnapshotMode::Pin] {
            let archive = test_snapshot_archive("forky", "20260628T083000Z", mode);
            let distro = test_distro("forky");
            let builder = archive
                .configure(
                    Debian::builder(archive.suite()).architecture("arm64"),
                    &distro.components,
                    &test_keyring(),
                )
                .unwrap_or_else(|e| panic!("{mode:?}: {e}"));
            if let Err(e) = builder.build() {
                panic!("{mode:?}: {}", cage_message(&e));
            }
        }
    }

    #[test]
    fn the_bootstrap_entries_name_every_pocket_but_the_release_one() {
        let a = Archive::resolve(&debian(), None, SnapshotMode::Off).unwrap();
        assert_eq!(
            a.pocket_entries(),
            [
                "/etc/apt/sources.list.d/forky-updates.list",
                "/usr/share/keyrings/forky-updates.gpg",
                "/etc/apt/sources.list.d/forky-security.list",
                "/usr/share/keyrings/forky-security.gpg",
            ]
        );
    }
}
