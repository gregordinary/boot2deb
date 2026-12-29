//! Compare two build points: what moved between them, section by section.
//!
//! Pure, a deterministic comparison of values the caller has already read. The whole
//! report is therefore unit-testable without a build, a network, or a checkout.
//! Reading the documents is the caller's job ([`Side`] is what it hands over), and
//! deciding what changed is this module's.
//!
//! A side can be described by a [`Lock`], by a [`ProvenanceManifest`], or by both. The two
//! state a build's pins as the same rows, so those compare whichever document they come
//! from. Around them each has facts the other lacks: a lock has no toolchain, and a
//! manifest no captured snapshot. Both are therefore normalized into one [`Side`] first.
//!
//! A section neither side can answer reports itself [`Unavailable`](Section::Unavailable)
//! rather than as "nothing changed". "The blobs are identical" and "neither document
//! records blobs" are different results, and only one of them is evidence. A value one side
//! alone states inside a section both answer is listed as [`Unstated`], for the same reason.
//!
//! Typed rather than a generic TOML-value diff, so a version bump renders as
//! `linux-image-arm64 7.1.5 -> 7.1.6` and not as two opaque lines.

use crate::kconfig::{self, FragmentSet};
use crate::lock::{AppliedSeries, Lock, RootfsPin, SnapshotPin};
use crate::manifest::{self, Moved, Package};
use crate::model::{ExtraDeb, ExtraDebTarget};
use crate::pins::{BlobPin, BlobRole, PinKind, SourcePin};
use crate::provenance::ProvenanceManifest;
use serde::Serialize;
use std::collections::BTreeMap;

/// Everything a comparison can read about one build point, normalized out of
/// whatever document described it.
///
/// Built with [`Side::from_lock`] or [`Side::from_provenance`] — or both, folded
/// together with [`Side::merge`] where a caller has the lock *and* the manifest for
/// one build. The two fields that need I/O to fill,
/// [`packages`](Self::packages) and [`kconfig`](Self::kconfig), are set by the
/// caller afterwards, which is what keeps this module pure.
///
/// Every field is optional because every document supplies a different subset. A `None`
/// means "this document does not say", never "there is none". A lock and a provenance
/// manifest both record the full set of firmware pins. A build that has none therefore
/// arrives here as an empty value, and `None` is a side read from neither.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Side {
    /// What to call this side in the report — a recipe name or a file path.
    pub label: String,
    /// The kernel this build point uses.
    pub kernel: Option<KernelFacts>,
    /// Every source it pins, the kernel and the patch checkouts included. A lock and a
    /// provenance manifest both record the full set. A source absent from one is a source
    /// the build does not have.
    pub pins: Option<Vec<SourcePin>>,
    /// Every prebuilt firmware file its boot chain uses. Empty for a build that uses none.
    pub blobs: Option<Vec<BlobPin>>,
    /// The pre-built `.deb`s it pulls from outside the suite's archive, each pinned by
    /// sha256. A lock and a provenance manifest both record the full set, so an empty
    /// list from either is evidence that the build pulls none.
    pub extra_debs: Option<Vec<ExtraDeb>>,
    /// What its rootfs is built from: the release, the solved package set and the
    /// timestamp every file is clamped to.
    pub rootfs: Option<RootfsFacts>,
    /// The solved package set of its rootfs. The caller fills it, since it is read from
    /// the manifest that the lock or the provenance refers to.
    pub packages: Option<Vec<Package>>,
    /// Its kernel's merged config fragments — read from the config tree, likewise.
    pub kconfig: Option<FragmentSet>,
    /// What built it. Recorded only by a provenance manifest: a lock describes a
    /// build point, and this is a property of a run.
    pub builder: Option<BuilderFacts>,
    /// Every file in its image's rootfs — read from the file manifest that a provenance
    /// manifest refers to, which is why the caller fills it. A lock describes no image,
    /// so a side read from one never has this.
    pub files: Option<crate::files::FileManifest>,
}

/// Which kernel a build point uses. What a compiled one is built from is its row among the
/// [`pins`](Side::pins).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KernelFacts {
    /// Kernel definition id (`rk3588-mainline-7.1`).
    pub id: String,
    /// How it is obtained (`mainline`, `vendor`, `distro-package`). Recorded by a
    /// provenance manifest and by a resolve. A lock states it only implicitly, by
    /// whether it pins a commit at all. A side read from a lock alone leaves it `None`,
    /// which the comparison reads as unstated rather than as a change.
    pub flavor: Option<String>,
    /// The package a distro-package kernel installs. Absent for a compiled one.
    pub package: Option<String>,
}

/// What a rootfs is built from, apart from the packages themselves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootfsFacts {
    /// The distribution.
    pub distro: String,
    /// Its release.
    pub suite: String,
    /// The timestamp every file of the image is clamped to, in seconds since the epoch.
    pub source_date_epoch: u64,
    /// sha256 of the solved package manifest. A lock states it once a build has written
    /// the manifest back, and leaves it `None` before that.
    pub manifest_sha256: Option<String>,
    /// The snapshot a lock captured, as `<timestamp> (<mode>)`, or `none`. Lock-only: a
    /// provenance manifest records the archives a build used, whichever served them.
    pub snapshot: Option<String>,
}

/// One repository, as [`BuilderFacts::archives`] keys it.
///
/// The suite is part of the key. One mirror serves a release and its `-updates` pocket
/// under one URL, and each has a `Release` file of its own.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ArchiveKey {
    /// The mirror URL, or `local pool #<index>` for the build's own pool, whose URL is a
    /// path on the build host and therefore not recorded.
    pub mirror: String,
    /// The suite requested from it.
    pub suite: String,
}

/// What produced a build, as only a provenance manifest records it.
///
/// The section that explains "nothing changed in the config but the output moved". It
/// contains the builder that ran, the host it cross-compiled from, and the archive
/// state the rootfs resolved against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuilderFacts {
    /// boot2deb version that ran the build.
    pub version: String,
    /// Its git commit, where it was built from a checkout.
    pub commit: Option<String>,
    /// Whether that checkout was dirty.
    pub dirty: bool,
    /// The config tree's git commit, where the root was a checkout. Moves independently
    /// of [`commit`](Self::commit): the same binary can build from two config trees, and
    /// two binaries from one.
    pub config_commit: Option<String>,
    /// Whether that config tree was dirty.
    pub config_dirty: bool,
    /// Version of `ferroday-cage`, the sandbox and provisioning library the build ran
    /// on. Moves independently of [`version`](Self::version), so a build whose builder
    /// is unchanged can still have provisioned its rootfs with different code.
    pub ferroday_cage: String,
    /// Build-host architecture.
    pub host_arch: String,
    /// Target architecture.
    pub target_arch: String,
    /// The `CROSS_COMPILE` prefix the compile ran under.
    pub cross_compile: String,
    /// Each configured repository's release digest. The digest is the sharp value: it
    /// identifies the exact archive state a signature vouched for.
    pub archives: BTreeMap<ArchiveKey, String>,
}

/// The places a pre-built deb is staged into, comma-separated in declared order.
pub(crate) fn deb_targets(deb: &ExtraDeb) -> String {
    deb.targets
        .iter()
        .map(|t| match t {
            ExtraDebTarget::Image => "image",
            ExtraDebTarget::Ffmpeg => "ffmpeg",
        })
        .collect::<Vec<_>>()
        .join(",")
}

impl Side {
    /// Normalize a [`Lock`] into a side.
    ///
    /// Fills every section a lock can answer. [`packages`](Self::packages) and
    /// [`kconfig`](Self::kconfig) are left `None` for the caller, and
    /// [`builder`](Self::builder) stays `None` permanently: a lock describes a build
    /// point, not a run of one.
    pub fn from_lock(label: impl Into<String>, lock: &Lock) -> Self {
        Side {
            label: label.into(),
            kernel: lock.kernel.as_ref().map(|k| KernelFacts {
                id: k.id.clone(),
                flavor: None,
                package: None,
            }),
            pins: Some(lock.source_pins()),
            blobs: Some(lock.blob_pins()),
            extra_debs: Some(lock.extra_debs.clone()),
            rootfs: lock.rootfs.as_ref().map(|r| {
                let RootfsPin {
                    distro,
                    suite,
                    manifest_sha256,
                    source_date_epoch,
                } = r;
                RootfsFacts {
                    distro: distro.clone(),
                    suite: suite.clone(),
                    source_date_epoch: *source_date_epoch,
                    manifest_sha256: manifest_sha256.clone(),
                    snapshot: Some(match &lock.snapshot {
                        Some(SnapshotPin { timestamp, mode }) => {
                            format!("{timestamp} ({})", mode.as_str())
                        }
                        None => "none".to_string(),
                    }),
                }
            }),
            ..Side::default()
        }
    }

    /// Normalize a [`ProvenanceManifest`] into a side.
    ///
    /// Fills one section a lock cannot ([`builder`](Self::builder)), and every other one
    /// but the captured snapshot, which arrives as `None`. Comparing a manifest against a
    /// lock lists that as [`Unstated`] rather than as a change.
    pub fn from_provenance(label: impl Into<String>, prov: &ProvenanceManifest) -> Self {
        Side {
            label: label.into(),
            kernel: Some(KernelFacts {
                id: prov.kernel.id.clone(),
                flavor: Some(prov.kernel.flavor.clone()),
                package: prov.kernel.package.clone(),
            }),
            pins: Some(prov.sources.iter().map(|s| s.pin.clone()).collect()),
            blobs: Some(prov.blobs.clone()),
            extra_debs: Some(prov.extra_debs.clone()),
            rootfs: Some(RootfsFacts {
                distro: prov.image.identity.distro.clone(),
                suite: prov.rootfs.suite.clone(),
                source_date_epoch: prov.rootfs.source_date_epoch,
                manifest_sha256: Some(prov.rootfs.manifest_sha256.clone()),
                snapshot: None,
            }),
            builder: Some(BuilderFacts {
                version: prov.built_with.version.clone(),
                commit: prov.built_with.commit.clone(),
                dirty: prov.built_with.dirty,
                config_commit: prov.built_with.config_commit.clone(),
                config_dirty: prov.built_with.config_dirty,
                ferroday_cage: prov.built_with.ferroday_cage.clone(),
                host_arch: prov.toolchain.host_arch.clone(),
                target_arch: prov.toolchain.target_arch.clone(),
                cross_compile: prov.toolchain.cross_compile.clone(),
                archives: prov
                    .archives
                    .iter()
                    .map(|a| {
                        let key = ArchiveKey {
                            mirror: a
                                .mirror
                                .clone()
                                .unwrap_or_else(|| format!("local pool #{}", a.index)),
                            suite: a.suite.clone(),
                        };
                        (key, a.release_sha256.clone())
                    })
                    .collect(),
            }),
            ..Side::default()
        }
    }

    /// Normalize a resolved build point's kernel identity into a side.
    ///
    /// Only the kernel, and only its identity — the id, the flavor, and the package a
    /// distro-package kernel installs. That is exactly the gap a lock leaves. A distro
    /// kernel pins no commit, so a lock records no `[kernel]` table at all and two
    /// boards' kernels would compare as absent.
    ///
    /// Everything else in a resolve is a *declaration*. The lock's pins are what a
    /// build used, and those are what the other constructors record.
    ///
    /// Folded onto a lock's side with [`merge`](Self::merge), which keeps the lock's
    /// pinned ref over the declared one.
    pub fn from_resolved(label: impl Into<String>, build: &crate::ResolvedBuild) -> Self {
        Side {
            label: label.into(),
            kernel: build.image.as_ref().map(|i| KernelFacts {
                id: i.kernel.id().to_string(),
                flavor: Some(i.kernel.flavor().to_string()),
                package: i.kernel.package().map(str::to_string),
            }),
            ..Side::default()
        }
    }

    /// Fold `other`'s facts into this side wherever this one has none.
    ///
    /// For the caller that has two accounts of one build. Taking this side's value
    /// wherever it has one makes the merge order the caller's declaration of which
    /// it trusts.
    pub fn merge(mut self, other: Side) -> Self {
        self.kernel = match (self.kernel, other.kernel) {
            (Some(a), Some(b)) => Some(KernelFacts {
                id: a.id,
                flavor: a.flavor.or(b.flavor),
                package: a.package.or(b.package),
            }),
            (a, b) => a.or(b),
        };
        self.pins = self.pins.or(other.pins);
        self.rootfs = match (self.rootfs, other.rootfs) {
            (Some(a), Some(b)) => Some(RootfsFacts {
                manifest_sha256: a.manifest_sha256.or(b.manifest_sha256),
                snapshot: a.snapshot.or(b.snapshot),
                ..a
            }),
            (a, b) => a.or(b),
        };
        self.blobs = self.blobs.or(other.blobs);
        self.extra_debs = self.extra_debs.or(other.extra_debs);
        self.packages = self.packages.or(other.packages);
        self.kconfig = self.kconfig.or(other.kconfig);
        self.builder = self.builder.or(other.builder);
        self.files = self.files.or(other.files);
        self
    }
}

/// One section's result: either both sides could answer it, or they could not.
///
/// The two are kept apart because "identical" and "not recorded" are different results
/// for the same question. Reporting the second as the first would state evidence that
/// does not exist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Section<T> {
    /// One or both sides contain nothing to compare, and why.
    Unavailable {
        /// What is missing, in words, for the report to print in place of a diff.
        why: String,
    },
    /// Both sides recorded it. `changes` is empty when they agree.
    Compared {
        /// What differs. Empty means the two sides state the same thing, apart from what
        /// `unstated` lists.
        changes: T,
        /// The values one side states and the other does not, which were not compared.
        /// Empty when both sides answer the whole section.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        unstated: Vec<Unstated>,
    },
}

/// The values one side's document does not state, in a section both sides answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Unstated {
    /// The label of the side that does not state them.
    pub side: String,
    /// What it does not state, in words (`package revision`), each once.
    pub fields: Vec<String>,
}

/// Collects the [`Unstated`] values of one section while it is compared.
struct Gaps<'a> {
    sides: [(&'a str, Vec<String>); 2],
}

impl<'a> Gaps<'a> {
    fn new(left: &'a Side, right: &'a Side) -> Self {
        Gaps {
            sides: [(&left.label, Vec::new()), (&right.label, Vec::new())],
        }
    }

    /// A change between two values of a field some kind of document does not record, or
    /// `None` when they agree or either side leaves it unstated.
    ///
    /// For the fields whose `None` means "this document does not say" and never "there is
    /// none". A lock records no kernel flavor, and a provenance manifest no captured
    /// snapshot. Where one side alone states the value, there is no change to report, and
    /// the field is noted against the side that is silent.
    fn compare(&mut self, field: &str, from: Option<&str>, to: Option<&str>) -> Option<Change> {
        let silent = match (from, to) {
            (Some(from), Some(to)) => return Change::between(Some(from), Some(to)),
            (None, None) => return None,
            (None, Some(_)) => 0,
            (Some(_), None) => 1,
        };
        let fields = &mut self.sides[silent].1;
        if !fields.iter().any(|f| f == field) {
            fields.push(field.to_string());
        }
        None
    }

    fn finish(self) -> Vec<Unstated> {
        self.sides
            .into_iter()
            .filter(|(_, fields)| !fields.is_empty())
            .map(|(side, fields)| Unstated {
                side: side.to_string(),
                fields,
            })
            .collect()
    }
}

impl<T> Section<T> {
    /// A section both sides answer in full.
    fn compared(changes: T) -> Self {
        Section::Compared {
            changes,
            unstated: Vec::new(),
        }
    }
}

impl<T: IsEmpty> Section<T> {
    /// Whether this section found nothing to report — either because it could not be
    /// compared, or because the two sides agree.
    pub fn is_quiet(&self) -> bool {
        match self {
            Section::Unavailable { .. } => true,
            Section::Compared { changes, .. } => changes.is_empty(),
        }
    }
}

/// A section payload that can be empty — the "both sides agree" case.
pub trait IsEmpty {
    /// Whether the payload contains no differences.
    fn is_empty(&self) -> bool;
}

impl<T> IsEmpty for Vec<T> {
    fn is_empty(&self) -> bool {
        Vec::is_empty(self)
    }
}

/// The value of `get` on both sides, or in words which side lacks `what`.
fn both<'a, T>(
    left: &'a Side,
    right: &'a Side,
    what: &str,
    get: impl Fn(&'a Side) -> Option<&'a T>,
) -> Result<(&'a T, &'a T), String> {
    match (get(left), get(right)) {
        (Some(l), Some(r)) => Ok((l, r)),
        (None, None) => Err(format!("neither side records {what}")),
        (None, Some(_)) => Err(format!("{} does not record {what}", left.label)),
        (Some(_), None) => Err(format!("{} does not record {what}", right.label)),
    }
}

/// The differences between two lists whose rows are matched by `key`: `compare` of each
/// row with its counterpart, or with `None` for a row one side lacks. Listed in the left
/// side's order, then the right side's additions in its order.
fn keyed<T, K: PartialEq, C>(
    left: &[T],
    right: &[T],
    key: impl Fn(&T) -> K,
    compare: impl Fn(Option<&T>, Option<&T>) -> Option<C>,
) -> Vec<C> {
    let find = |rows: &'_ [T], k: &K| rows.iter().position(|row| key(row) == *k);
    let kept = left
        .iter()
        .map(|l| compare(Some(l), find(right, &key(l)).map(|i| &right[i])));
    let gained = right
        .iter()
        .filter(|r| find(left, &key(r)).is_none())
        .map(|r| compare(None, Some(r)));
    kept.chain(gained).flatten().collect()
}

/// One value that moved. `None` on a side means that side does not state the value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Change {
    /// What the value was on the left side.
    pub from: Option<String>,
    /// What it is on the right side.
    pub to: Option<String>,
}

impl Change {
    /// A change between two optional values, or `None` when they agree.
    ///
    /// Two `None`s agree, so a value neither side states is not a change. A value one
    /// side states and the other does not *is* one, and renders with a `-` for the
    /// silent side — a lock that gained a u-boot patch axis really did change.
    fn between(from: Option<&str>, to: Option<&str>) -> Option<Change> {
        (from != to).then(|| Change {
            from: from.map(str::to_string),
            to: to.map(str::to_string),
        })
    }

    /// The same, over a value read out of each row by `get`.
    fn of<T, V: ToString>(
        from: Option<&T>,
        to: Option<&T>,
        get: impl Fn(&T) -> Option<V>,
    ) -> Option<Change> {
        let value = |row: Option<&T>| row.and_then(&get).map(|v| v.to_string());
        Change::between(value(from).as_deref(), value(to).as_deref())
    }
}

/// Every section's comparison, in the order a reader checks them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Report {
    /// The left side's label.
    pub left: String,
    /// The right side's label.
    pub right: String,
    /// Package set: what the image gained, lost, and re-versioned.
    pub packages: Section<PackageChanges>,
    /// Kernel pin and requested kernel configuration.
    pub kernel: Section<KernelChanges>,
    /// The `patches` repository, and what each package was patched with.
    pub patches: Section<PatchesChanges>,
    /// Every other pinned source tree.
    pub sources: Section<Vec<PinChange>>,
    /// rkbin blob pins, matched by their part in the boot chain.
    pub blobs: Section<Vec<BlobChange>>,
    /// GPU firmware file pins, matched by file name.
    pub gpu_firmware: Section<Vec<BlobChange>>,
    /// Pre-built `.deb`s from outside the suite's archive, by where each comes from.
    pub extra_debs: Section<Vec<ExtraDebChange>>,
    /// The release, the package list's digest and the timestamp of the rootfs.
    pub rootfs: Section<RootfsChanges>,
    /// What built each side.
    pub builder: Section<BuilderChanges>,
    /// The files in each image's rootfs, path by path. Every difference is reported,
    /// the per-image password's `/etc/shadow` included, since this compares two images
    /// rather than judging a reproduction.
    pub files: Section<crate::files::FilesDiff>,
}

impl Report {
    /// Whether nothing at all was found to report — every section either agreed or
    /// could not be compared.
    pub fn is_quiet(&self) -> bool {
        self.packages.is_quiet()
            && self.kernel.is_quiet()
            && self.patches.is_quiet()
            && self.sources.is_quiet()
            && self.blobs.is_quiet()
            && self.gpu_firmware.is_quiet()
            && self.extra_debs.is_quiet()
            && self.rootfs.is_quiet()
            && self.builder.is_quiet()
            && self.files.is_quiet()
    }
}

/// How two solved package sets differ.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PackageChanges {
    /// Packages the right side installs and the left does not.
    pub added: Vec<PackageRef>,
    /// Packages the left side installs and the right does not.
    pub removed: Vec<PackageRef>,
    /// Packages both install at different versions. No direction is claimed: Debian
    /// version ordering is its own algorithm, and a downgrade is as real an event as
    /// an upgrade.
    pub changed: Vec<VersionChange>,
    /// Packages both install at the *same* version whose `.deb` bytes differ. A
    /// binNMU rebuilt under one name, or an archive that reissued a version — either
    /// way, the thing a name-and-version comparison would call identical.
    pub rebuilt: Vec<PackageRef>,
}

impl IsEmpty for PackageChanges {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// One package, as a manifest line gives it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PackageRef {
    /// Binary package name.
    pub name: String,
    /// Its version on the side being described.
    pub version: String,
    /// Its Debian architecture.
    pub architecture: String,
}

/// A package installed on both sides at two versions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VersionChange {
    /// Binary package name.
    pub name: String,
    /// The left side's version.
    pub from: String,
    /// The right side's version.
    pub to: String,
}

/// How two kernels differ: which one, what it is built from, and the configuration
/// requested of it.
///
/// No `Default`: [`kconfig`](Self::kconfig) has no default that is not a claim, since
/// "compared, and identical" is evidence and an unbuilt value has none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KernelChanges {
    /// The kernel definition id, when the build points name different kernels.
    pub id: Option<Change>,
    /// How the kernel is obtained.
    pub flavor: Option<Change>,
    /// The package a distro-package kernel installs.
    pub package: Option<Change>,
    /// The kernel tree's pin. Its revision is part of the kernel's release and package
    /// names. Its digest covers the configuration inputs, and moves without a symbol
    /// moving when a comment in a fragment does.
    pub pin: Option<PinChange>,
    /// Symbols whose requested value differs between the two fragment sets. It is a
    /// section of its own, because a side can contain a kernel pin and no fragment set
    /// at all. An empty delta then means "nothing compared" rather than "identical
    /// configuration".
    pub kconfig: Section<Vec<SymbolChange>>,
}

impl IsEmpty for KernelChanges {
    fn is_empty(&self) -> bool {
        let KernelChanges {
            id,
            flavor,
            package,
            pin,
            kconfig,
        } = self;
        id.is_none() && flavor.is_none() && package.is_none() && pin.is_none() && kconfig.is_quiet()
    }
}

/// One `CONFIG_*` symbol requested differently by the two fragment sets, with the
/// fragment that set it on each side.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SymbolChange {
    /// The symbol name.
    pub symbol: String,
    /// Its value on the left, rendered (`y`, `m`, `18`, `(not set)`).
    pub from: String,
    /// Its value on the right.
    pub to: String,
    /// The fragment that last set it on the left, where one did.
    pub from_fragment: Option<String>,
    /// The fragment that last set it on the right, where one did.
    pub to_fragment: Option<String>,
}

/// How one pinned source differs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PinChange {
    /// Which source, as [`PinKind::label`] has it.
    pub axis: PinKind,
    /// The clone URL. A change here reads the commit below in a different repository,
    /// which is why it is its own line.
    pub source: Option<Change>,
    /// The pinned ref.
    pub reference: Option<Change>,
    /// The exact commit.
    pub commit: Option<Change>,
    /// The revision of the packages built from it. Compared only on an axis both sides
    /// have, like the digest below: an axis gained or dropped is stated by its ref.
    pub revision: Option<Change>,
    /// The digest the pin has beside its commit ([`SourcePin::digest`]).
    pub digest: Option<Change>,
}

impl PinChange {
    /// What moved between two pins of one source, or `None` when nothing did. A side that
    /// lacks the source is `None`.
    fn between(left: Option<&SourcePin>, right: Option<&SourcePin>) -> Option<PinChange> {
        let axis = left.or(right)?.kind.clone();
        let of = |get: fn(&SourcePin) -> Option<String>| Change::of(left, right, get);
        let quiet = PinChange {
            axis,
            source: None,
            reference: None,
            commit: None,
            revision: None,
            digest: None,
        };
        let mut change = PinChange {
            source: of(|p| p.source.clone()),
            reference: of(|p| Some(p.reference.clone())),
            commit: of(|p| p.commit.clone()),
            ..quiet.clone()
        };
        if left.is_some() && right.is_some() {
            change.revision = of(|p| p.revision.map(|r| r.to_string()));
            change.digest = of(|p| p.digest.clone());
        }
        (change != quiet).then_some(change)
    }
}

/// How the patches of two builds differ: where they are read from, and what each package
/// was built with.
///
/// The two are separate because the first can move without the second. A commit that
/// changes only patches neither build applies has a [`repository`](Self::repository) row
/// and no [`applied`](Self::applied) one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PatchesChanges {
    /// The `patches` repository's pin. A commit that moved here is what the per-patch file
    /// delta resolves into a list of files.
    pub repository: Option<PinChange>,
    /// Each package whose series or applied patches differ.
    pub applied: Vec<AppliedChange>,
}

impl IsEmpty for PatchesChanges {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// How the patches applied to one source differ.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AppliedChange {
    /// Which source, as [`PinKind::label`] has it.
    pub axis: PinKind,
    /// The digest of the applied patches ([`AppliedSeries::sha256`]). `None` while the
    /// other fields are set means that another list came to the same patches.
    pub sha256: Option<Change>,
    /// Series the right side applies and the left does not.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub series_added: Vec<String>,
    /// Series the left side applies and the right does not.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub series_removed: Vec<String>,
    /// Both lists, comma-separated, when the two sides apply the same series in a
    /// different order. The order decides what a patch applies onto.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub series_order: Option<Change>,
}

impl AppliedChange {
    /// What moved between the patches of one source, or `None` when nothing did. A side
    /// that lacks the source, or applies nothing to it, has the empty list.
    fn between(left: Option<&SourcePin>, right: Option<&SourcePin>) -> Option<AppliedChange> {
        let axis = left.or(right)?.kind.clone();
        let applied = |pin: Option<&SourcePin>| pin.and_then(|p| p.patches.clone());
        let (left, right) = (applied(left), applied(right));
        if left == right {
            return None;
        }
        let sha256 = Change::of(left.as_ref(), right.as_ref(), |a| Some(a.sha256.clone()));
        let series = |side: Option<AppliedSeries>| side.map(|a| a.series).unwrap_or_default();
        let (ls, rs) = (series(left), series(right));
        let only = |a: &[String], b: &[String]| -> Vec<String> {
            a.iter().filter(|s| !b.contains(s)).cloned().collect()
        };
        let (series_added, series_removed) = (only(&rs, &ls), only(&ls, &rs));
        let same_names = series_added.is_empty() && series_removed.is_empty();
        Some(AppliedChange {
            axis,
            sha256,
            series_added,
            series_removed,
            series_order: same_names
                .then(|| Change::between(Some(&ls.join(", ")), Some(&rs.join(", "))))
                .flatten(),
        })
    }
}

/// Every pin that differs between two lists, one row per source.
pub(crate) fn compare_pins(left: &[SourcePin], right: &[SourcePin]) -> Vec<PinChange> {
    keyed(left, right, |p| p.kind.clone(), PinChange::between)
}

/// One prebuilt firmware file that differs, as the lock's `<file>@sha256:<hex>` pins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BlobChange {
    /// Which file, as [`BlobPin::label`] has it.
    pub axis: String,
    /// The pin on each side.
    #[serde(flatten)]
    pub pin: Change,
}

/// How one pre-built `.deb` differs between the two sides.
///
/// Keyed by where the deb comes from, since that is what identifies it in the config. A
/// deb one side pulls and the other does not shows its sha256 against a `-`. A vendored
/// file replaced at the same path, or a URL serving new bytes under the same name, is a
/// sha256 change on one row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExtraDebChange {
    /// The deb's URL, or its path along the config search path.
    pub location: String,
    /// The content pin.
    pub sha256: Option<Change>,
    /// The places its bytes are staged into, comma-separated in declared order.
    pub targets: Option<Change>,
}

/// How the inputs of the two root filesystems differ, apart from their packages.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RootfsChanges {
    /// The distribution.
    pub distro: Option<Change>,
    /// The release.
    pub suite: Option<Change>,
    /// The timestamp every file is clamped to.
    pub source_date_epoch: Option<Change>,
    /// The solved package manifest's digest.
    pub manifest_sha256: Option<Change>,
    /// The captured snapshot and its mode.
    pub snapshot: Option<Change>,
}

impl IsEmpty for RootfsChanges {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// How the two builds' builders and archive states differ.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct BuilderChanges {
    /// The boot2deb version.
    pub version: Option<Change>,
    /// Its git commit.
    pub commit: Option<Change>,
    /// Whether the checkout was dirty.
    pub dirty: Option<Change>,
    /// The config tree's git commit.
    pub config_commit: Option<Change>,
    /// Whether the config tree was dirty.
    pub config_dirty: Option<Change>,
    /// The `ferroday-cage` version the build sandboxed and provisioned with.
    pub ferroday_cage: Option<Change>,
    /// The build host's architecture.
    pub host_arch: Option<Change>,
    /// The target architecture.
    pub target_arch: Option<Change>,
    /// The `CROSS_COMPILE` prefix.
    pub cross_compile: Option<Change>,
    /// Per repository and suite, the release digest that moved. A repository present on
    /// one side only appears with a `-` for the other.
    pub archives: Vec<ArchiveChange>,
}

impl IsEmpty for BuilderChanges {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// One repository whose release state moved between the two builds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArchiveChange {
    /// The mirror URL, or `local pool #<index>` for the build's own pool.
    pub mirror: String,
    /// The suite requested from it.
    pub suite: String,
    /// The `Release` file's sha256 on each side.
    pub release_sha256: Change,
}

/// Compare two build points.
///
/// Every section is compared independently, so a comparison between documents of
/// different kinds still reports everything they have in common and marks the rest
/// unavailable.
pub fn compare(left: &Side, right: &Side) -> Report {
    Report {
        left: left.label.clone(),
        right: right.label.clone(),
        packages: compare_packages(left, right).into(),
        kernel: compare_kernel(left, right).into(),
        patches: compare_patches(left, right).into(),
        sources: compare_sources(left, right).into(),
        blobs: compare_blobs(left, right, "an rkbin blob", |role| {
            role != BlobRole::GpuFirmware
        })
        .into(),
        gpu_firmware: compare_blobs(left, right, "GPU firmware", |role| {
            role == BlobRole::GpuFirmware
        })
        .into(),
        extra_debs: compare_extra_debs(left, right).into(),
        rootfs: compare_rootfs(left, right).into(),
        builder: compare_builder(left, right).into(),
        files: compare_files(left, right).into(),
    }
}

/// One section's comparison, or in words why there is none.
type Compared<T> = Result<Section<T>, String>;

impl<T> From<Compared<T>> for Section<T> {
    fn from(compared: Compared<T>) -> Self {
        compared.unwrap_or_else(|why| Section::Unavailable { why })
    }
}

/// The pre-built debs each side pulls, matched by location.
fn compare_extra_debs(left: &Side, right: &Side) -> Compared<Vec<ExtraDebChange>> {
    let (l, r) = both(left, right, "its pre-built debs", |s| s.extra_debs.as_ref())?;
    if l.is_empty() && r.is_empty() {
        return Err("neither side pulls a pre-built deb".to_string());
    }
    Ok(Section::compared(keyed(
        l,
        r,
        ExtraDeb::locator_label,
        |ld, rd| {
            let change = ExtraDebChange {
                location: ld.or(rd)?.locator_label(),
                sha256: Change::of(ld, rd, |d| Some(d.sha256.clone())),
                // Targets are compared only for a deb both sides pull: on a deb one side
                // lacks, the sha256 row already says it was added or dropped.
                targets: (ld.is_some() && rd.is_some())
                    .then(|| Change::of(ld, rd, |d| Some(deb_targets(d))))
                    .flatten(),
            };
            (change.sha256.is_some() || change.targets.is_some()).then_some(change)
        },
    )))
}

/// The rootfs inputs each side states.
fn compare_rootfs(left: &Side, right: &Side) -> Compared<RootfsChanges> {
    let (l, r) = both(left, right, "a rootfs pin", |s| s.rootfs.as_ref())?;
    let mut gaps = Gaps::new(left, right);
    let changes = RootfsChanges {
        distro: Change::between(Some(&l.distro), Some(&r.distro)),
        suite: Change::between(Some(&l.suite), Some(&r.suite)),
        source_date_epoch: Change::of(Some(l), Some(r), |f| Some(f.source_date_epoch)),
        manifest_sha256: gaps.compare(
            "package manifest digest",
            l.manifest_sha256.as_deref(),
            r.manifest_sha256.as_deref(),
        ),
        snapshot: gaps.compare(
            "captured snapshot",
            l.snapshot.as_deref(),
            r.snapshot.as_deref(),
        ),
    };
    Ok(Section::Compared {
        changes,
        unstated: gaps.finish(),
    })
}

/// The two images' files, when both sides name a file manifest.
fn compare_files(left: &Side, right: &Side) -> Compared<crate::files::FilesDiff> {
    let (l, r) = both(left, right, "a rootfs file manifest", |s| s.files.as_ref())?;
    Ok(Section::compared(crate::files::compare(l, r)))
}

impl IsEmpty for crate::files::FilesDiff {
    fn is_empty(&self) -> bool {
        crate::files::FilesDiff::is_empty(self)
    }
}

/// The two package sets. A package whose architecture moved from `all` to `arm64` is one
/// package whose build changed, so it is not reported as an addition beside a removal.
fn compare_packages(left: &Side, right: &Side) -> Compared<PackageChanges> {
    let (l, r) = both(left, right, "a solved package manifest", |s| {
        s.packages.as_ref()
    })?;
    let as_ref = |p: &Package| PackageRef {
        name: p.name.clone(),
        version: p.version.clone(),
        architecture: p.architecture.clone(),
    };
    let mut changes = PackageChanges::default();
    for Moved { before, after, .. } in manifest::paired_by_name(manifest::moved(l, r)) {
        match (before, after) {
            (Some(was), Some(now)) if was.version != now.version => {
                changes.changed.push(VersionChange {
                    name: now.name,
                    from: was.version,
                    to: now.version,
                })
            }
            // Same version, different bytes, which is the case a name-and-version
            // comparison calls identical and a content pin does not.
            (Some(_), Some(now)) => changes.rebuilt.push(as_ref(&now)),
            (None, Some(now)) => changes.added.push(as_ref(&now)),
            (Some(was), None) => changes.removed.push(as_ref(&was)),
            (None, None) => {}
        }
    }
    Ok(Section::compared(changes))
}

/// The two kernels, and the configuration requested of each.
fn compare_kernel(left: &Side, right: &Side) -> Compared<KernelChanges> {
    let (l, r) = both(left, right, "a kernel pin", |s| s.kernel.as_ref())?;
    let kernel = |side: &'_ Side| -> Vec<SourcePin> {
        pins_where(side.pins.as_deref().unwrap_or_default(), |p| {
            p.kind == PinKind::Kernel
        })
    };
    let mut gaps = Gaps::new(left, right);
    let changes = KernelChanges {
        id: Change::between(Some(&l.id), Some(&r.id)),
        flavor: gaps.compare("flavor", l.flavor.as_deref(), r.flavor.as_deref()),
        package: Change::between(l.package.as_deref(), r.package.as_deref()),
        pin: compare_pins(&kernel(left), &kernel(right)).pop(),
        kconfig: compare_kconfig(left, right).into(),
    };
    Ok(Section::Compared {
        changes,
        unstated: gaps.finish(),
    })
}

/// The symbols the two fragment sets request differently.
fn compare_kconfig(left: &Side, right: &Side) -> Compared<Vec<SymbolChange>> {
    let (l, r) = both(
        left,
        right,
        "a kernel fragment set (a distro-package kernel merges none, and a fragment set is \
         resolved from the config tree rather than named by any document a build writes)",
        |s| s.kconfig.as_ref(),
    )?;
    Ok(Section::compared(
        kconfig::diff(l.config(), r.config())
            .into_iter()
            .map(|d| SymbolChange {
                from: d.left.to_string(),
                to: d.right.to_string(),
                from_fragment: l.origin(&d.symbol).map(str::to_string),
                to_fragment: r.origin(&d.symbol).map(str::to_string),
                symbol: d.symbol,
            })
            .collect(),
    ))
}

/// The `patches` repository, and the patches applied to each source.
fn compare_patches(left: &Side, right: &Side) -> Compared<PatchesChanges> {
    let (l, r) = both(left, right, "its source pins", |s| s.pins.as_ref())?;
    let (lr, rr) = (
        pins_where(l, |p| p.kind == PinKind::Patches),
        pins_where(r, |p| p.kind == PinKind::Patches),
    );
    if lr.is_empty() && rr.is_empty() {
        return Err("neither side applies a patch series".to_string());
    }
    Ok(Section::compared(PatchesChanges {
        repository: compare_pins(&lr, &rr).pop(),
        applied: compare_applied(l, r),
    }))
}

/// Every source that is patched differently, one row per source.
pub(crate) fn compare_applied(left: &[SourcePin], right: &[SourcePin]) -> Vec<AppliedChange> {
    keyed(left, right, |p| p.kind.clone(), AppliedChange::between)
}

/// The sources that no other section has: the kernel's tree and the `patches` repository
/// each have their own.
fn compare_sources(left: &Side, right: &Side) -> Compared<Vec<PinChange>> {
    let (l, r) = both(left, right, "its source pins", |s| s.pins.as_ref())?;
    let other = |p: &SourcePin| !matches!(p.kind, PinKind::Kernel | PinKind::Patches);
    let (l, r) = (pins_where(l, other), pins_where(r, other));
    if l.is_empty() && r.is_empty() {
        return Err("neither side pins a source outside the kernel".to_string());
    }
    Ok(Section::compared(compare_pins(&l, &r)))
}

/// The pins that `wanted` accepts.
fn pins_where(pins: &[SourcePin], wanted: impl Fn(&SourcePin) -> bool) -> Vec<SourcePin> {
    pins.iter().filter(|p| wanted(p)).cloned().collect()
}

/// The firmware files whose role is `wanted`. `what` is what neither side uses where
/// neither has one.
fn compare_blobs(
    left: &Side,
    right: &Side,
    what: &str,
    wanted: impl Fn(BlobRole) -> bool,
) -> Compared<Vec<BlobChange>> {
    let (l, r) = both(left, right, "its firmware files", |s| s.blobs.as_ref())?;
    let select = |blobs: &[BlobPin]| -> Vec<BlobPin> {
        blobs.iter().filter(|b| wanted(b.role)).cloned().collect()
    };
    let (l, r) = (select(l), select(r));
    if l.is_empty() && r.is_empty() {
        return Err(format!("neither side uses {what}"));
    }
    Ok(Section::compared(keyed(
        &l,
        &r,
        BlobPin::label,
        |lb, rb| {
            Some(BlobChange {
                axis: lb.or(rb)?.label(),
                pin: Change::of(lb, rb, |b| Some(b.pin()))?,
            })
        },
    )))
}

/// The builders and the archive states they read.
fn compare_builder(left: &Side, right: &Side) -> Compared<BuilderChanges> {
    let (l, r) = both(
        left,
        right,
        "a provenance manifest, which is where the builder and archive state are recorded",
        |s| s.builder.as_ref(),
    )?;
    let of = |get: fn(&BuilderFacts) -> Option<String>| Change::of(Some(l), Some(r), get);
    let archives = |facts: &BuilderFacts| -> Vec<(ArchiveKey, String)> {
        facts.archives.clone().into_iter().collect()
    };
    Ok(Section::compared(BuilderChanges {
        version: of(|b| Some(b.version.clone())),
        commit: of(|b| b.commit.clone()),
        dirty: of(|b| Some(bool_str(b.dirty).to_string())),
        config_commit: of(|b| b.config_commit.clone()),
        config_dirty: of(|b| Some(bool_str(b.config_dirty).to_string())),
        ferroday_cage: of(|b| Some(b.ferroday_cage.clone())),
        host_arch: of(|b| Some(b.host_arch.clone())),
        target_arch: of(|b| Some(b.target_arch.clone())),
        cross_compile: of(|b| Some(b.cross_compile.clone())),
        archives: keyed(
            &archives(l),
            &archives(r),
            |(key, _)| key.clone(),
            |la, ra| {
                let (key, _) = la.or(ra)?;
                Some(ArchiveChange {
                    mirror: key.mirror.clone(),
                    suite: key.suite.clone(),
                    release_sha256: Change::of(la, ra, |(_, sha256)| Some(sha256.clone()))?,
                })
            },
        ),
    }))
}

/// A bool as the word a report prints for it.
fn bool_str(b: bool) -> &'static str {
    if b {
        "yes"
    } else {
        "no"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lock::*;
    use crate::testsupport::{applied, named_pin};

    fn git(reference: &str, commit: &str) -> GitPin {
        GitPin {
            source: "https://example.invalid/x.git".into(),
            reference: reference.into(),
            commit: commit.repeat(40 / commit.len()),
        }
    }

    fn base_lock() -> Lock {
        Lock {
            kernel: Some(KernelPin {
                id: "rk3588-mainline-7.1".into(),
                source: "https://example.invalid/linux.git".into(),
                reference: "v7.1.5".into(),
                commit: "a".repeat(40),
                revision: 1,
                config_sha256: "d".repeat(64),
                patches: Some(applied(&["rk3588-fixes", "media-accel"], "a1")),
            }),
            patches: Some(GitPin {
                source: "https://example.invalid/patches.git".into(),
                reference: "v1.2.0".into(),
                commit: "b".repeat(40),
            }),
            uboot: Some(UbootPin {
                source: "https://example.invalid/u-boot.git".into(),
                reference: "v2026.04".into(),
                commit: "c".repeat(40),
                revision: 1,
                config_sha256: "9".repeat(64),
                patches: None,
            }),
            userspace: vec![
                named_pin("mpp", git("mainline-cma-fix", "d")),
                named_pin("librga", git("master", "e")),
            ],
            ffmpeg: Some(FfmpegPins {
                revision: 1,
                inputs_sha256: "0".repeat(64),
                patches: None,
                base: git("v4l2-request-n8.1", "f"),
                rockchip: None,
            }),
            rootfs: Some(RootfsPin {
                distro: "debian".into(),
                suite: "forky".into(),
                manifest_sha256: None,
                source_date_epoch: 1_790_347_034,
            }),
            blobs: Some(BlobsPin {
                source: "https://example.invalid/rkbin.git".into(),
                reference: "master".into(),
                commit: "c".repeat(40),
                atf: Some(format!("bl31.elf@sha256:{}", "1".repeat(64))),
                tpl: Some(format!("ddr.bin@sha256:{}", "2".repeat(64))),
                bl32: None,
            }),
            ..Default::default()
        }
    }

    fn pkg(name: &str, version: &str, sha: &str) -> Package {
        Package {
            name: name.into(),
            version: version.into(),
            architecture: "arm64".into(),
            sha256: sha.into(),
        }
    }

    /// The section that explains "why did the image grow" and "what did the snapshot
    /// move" — including the case a name-and-version comparison misses, where the
    /// version held still and the bytes did not.
    #[test]
    fn packages_split_into_added_removed_changed_and_rebuilt() {
        let left = Side {
            packages: Some(vec![
                pkg("libc6", "2.41-1", "aa"),
                pkg("ffmpeg", "8.1-1", "bb"),
                pkg("gone", "1.0", "cc"),
                pkg("stable", "3.0", "dd"),
            ]),
            ..Side::default()
        };
        let right = Side {
            packages: Some(vec![
                pkg("libc6", "2.41-2", "ee"),
                pkg("ffmpeg", "8.1-1", "ff"),
                pkg("brand-new", "0.1", "gg"),
                pkg("stable", "3.0", "dd"),
            ]),
            ..Side::default()
        };
        let Section::Compared { changes, .. } = compare(&left, &right).packages else {
            panic!("both sides have a manifest");
        };
        assert_eq!(
            changes.changed,
            vec![VersionChange {
                name: "libc6".into(),
                from: "2.41-1".into(),
                to: "2.41-2".into()
            }]
        );
        assert_eq!(
            changes.added.iter().map(|p| &p.name).collect::<Vec<_>>(),
            vec!["brand-new"]
        );
        assert_eq!(
            changes.removed.iter().map(|p| &p.name).collect::<Vec<_>>(),
            vec!["gone"]
        );
        // Same version, different `.deb` — the archive reissued it.
        assert_eq!(
            changes.rebuilt.iter().map(|p| &p.name).collect::<Vec<_>>(),
            vec!["ffmpeg"]
        );
        // A package identical on both sides is in no list at all.
        assert!(!changes.added.iter().any(|p| p.name == "stable"));
    }

    /// A lock and a provenance manifest answer overlapping but different questions.
    /// A section neither can answer says so, rather than reporting agreement it has
    /// no evidence for.
    #[test]
    fn a_section_neither_side_records_is_unavailable_not_unchanged() {
        let side = Side::from_lock("turing-rk1/forky", &base_lock());
        let report = compare(&side, &side);
        // Two locks: no manifest was read, and no builder is recorded by either.
        match &report.packages {
            Section::Unavailable { why } => assert!(why.contains("neither side"), "{why}"),
            other => panic!("expected unavailable, got {other:?}"),
        }
        match &report.builder {
            Section::Unavailable { why } => assert!(why.contains("provenance"), "{why}"),
            other => panic!("expected unavailable, got {other:?}"),
        }
        // Everything a lock does answer compares clean against itself.
        assert!(report.is_quiet());
    }

    /// Only one side missing a section names *which* side, so a reader knows whether
    /// to go find the other document or accept that it does not exist.
    #[test]
    fn one_sided_absence_names_the_side_that_is_silent() {
        let mut left = Side::from_lock("old.lock", &base_lock());
        left.packages = Some(vec![pkg("libc6", "2.41-1", "aa")]);
        let right = Side::from_lock("new.lock", &base_lock());
        match compare(&left, &right).packages {
            Section::Unavailable { why } => {
                assert!(why.contains("new.lock"), "{why}");
                assert!(!why.contains("old.lock"), "{why}");
            }
            other => panic!("expected unavailable, got {other:?}"),
        }
    }

    #[test]
    fn a_kernel_bump_reports_the_ref_and_the_commit_but_not_the_repo() {
        let left = Side::from_lock("old", &base_lock());
        let mut newer = base_lock();
        let k = newer.kernel.as_mut().unwrap();
        k.reference = "v7.1.6".into();
        k.commit = "9".repeat(40);
        let right = Side::from_lock("new", &newer);

        let Section::Compared { changes, .. } = compare(&left, &right).kernel else {
            panic!("both sides pin a kernel");
        };
        let pin = changes.pin.as_ref().unwrap();
        assert_eq!(
            pin.reference,
            Some(Change {
                from: Some("v7.1.5".into()),
                to: Some("v7.1.6".into())
            })
        );
        assert!(pin.commit.is_some());
        // The pin moved within the same repository, so the source line stays silent.
        assert!(pin.source.is_none());
        assert!(changes.id.is_none());
        // No fragments were read, which is not the same as their agreeing.
        assert!(matches!(changes.kconfig, Section::Unavailable { .. }));
    }

    /// The kconfig delta gives the fragment behind each symbol, which is what a diff
    /// of two generated `.config` files cannot do.
    #[test]
    fn the_kconfig_delta_attributes_each_symbol_to_its_fragment() {
        let mut left = Side::from_lock("old", &base_lock());
        left.kconfig = Some(FragmentSet::merge([(
            "fragments/rk3588-base.config",
            "CONFIG_A=y\nCONFIG_B=m\n",
        )]));
        let mut right = Side::from_lock("new", &base_lock());
        right.kconfig = Some(FragmentSet::merge([
            ("fragments/rk3588-base.config", "CONFIG_A=y\nCONFIG_B=m\n"),
            ("fragments/rocket-npu.config", "CONFIG_B=y\nCONFIG_C=y\n"),
        ]));

        let Section::Compared { changes, .. } = compare(&left, &right).kernel else {
            panic!("both sides pin a kernel");
        };
        let Section::Compared {
            changes: symbols, ..
        } = &changes.kconfig
        else {
            panic!("both sides resolved a fragment set");
        };
        assert_eq!(symbols.len(), 2);

        let b = &symbols[0];
        assert_eq!(b.symbol, "CONFIG_B");
        assert_eq!((b.from.as_str(), b.to.as_str()), ("m", "y"));
        assert_eq!(
            b.from_fragment.as_deref(),
            Some("fragments/rk3588-base.config")
        );
        assert_eq!(
            b.to_fragment.as_deref(),
            Some("fragments/rocket-npu.config")
        );

        let c = &symbols[1];
        assert_eq!(c.symbol, "CONFIG_C");
        assert_eq!(c.from, "(not set)");
        // No fragment on the left mentions it, so there is no left fragment to name.
        assert_eq!(c.from_fragment, None);
        assert_eq!(
            c.to_fragment.as_deref(),
            Some("fragments/rocket-npu.config")
        );
    }

    #[test]
    fn a_moved_series_and_a_moved_repository_are_reported_apart() {
        let left = Side::from_lock("old", &base_lock());
        let mut newer = base_lock();
        let p = newer.patches.as_mut().unwrap();
        p.reference = "v1.3.0".into();
        p.commit = "7".repeat(40);
        newer.kernel.as_mut().unwrap().patches = Some(applied(&["rk3588-fixes", "rocket"], "b1"));
        // A u-boot series where there was none: a package that began to apply one.
        newer.uboot.as_mut().unwrap().patches = Some(applied(&["rk3588-uboot"], "b2"));
        let right = Side::from_lock("new", &newer);

        let Section::Compared { changes, .. } = compare(&left, &right).patches else {
            panic!("both sides apply series");
        };
        let repository = changes.repository.unwrap();
        assert_eq!(
            repository.reference,
            Some(Change {
                from: Some("v1.2.0".into()),
                to: Some("v1.3.0".into())
            })
        );
        let axes: Vec<_> = changes.applied.iter().map(|c| c.axis.clone()).collect();
        assert_eq!(axes, [PinKind::Kernel, PinKind::Uboot]);
        let kernel = &changes.applied[0];
        assert_eq!(kernel.series_added, vec!["rocket"]);
        assert_eq!(kernel.series_removed, vec!["media-accel"]);
        assert_eq!(
            kernel.sha256.as_ref().unwrap().to.as_deref(),
            Some("b1".repeat(32).as_str())
        );

        // The package that began to apply a series reports its whole list as added.
        let uboot = &changes.applied[1];
        assert_eq!(uboot.series_added, vec!["rk3588-uboot"]);
        assert!(uboot.series_removed.is_empty());
        assert_eq!(uboot.sha256.as_ref().unwrap().from, None);
    }

    #[test]
    fn only_the_source_axes_that_moved_are_reported() {
        let left = Side::from_lock("old", &base_lock());
        let mut newer = base_lock();
        let librga = newer
            .userspace
            .iter_mut()
            .find(|p| p.name == "librga")
            .expect("the fixture pins librga");
        librga.reference = "multicore".into();
        librga.commit = "5".repeat(40);
        let right = Side::from_lock("new", &newer);

        let Section::Compared { changes, .. } = compare(&left, &right).sources else {
            panic!("both sides pin sources");
        };
        assert_eq!(
            changes.iter().map(|c| c.axis.label()).collect::<Vec<_>>(),
            vec!["librga"]
        );
        assert_eq!(
            changes[0].reference,
            Some(Change {
                from: Some("master".into()),
                to: Some("multicore".into())
            })
        );
    }

    /// A re-pin that moved only a blob reads as a revision move on the u-boot axis.
    #[test]
    fn a_uboot_revision_is_compared_on_its_axis() {
        let old_lock = Side::from_lock("old.lock", &base_lock());
        let mut repinned = base_lock();
        repinned.uboot.as_mut().unwrap().revision = 2;
        let Section::Compared { changes, .. } =
            compare(&old_lock, &Side::from_lock("new.lock", &repinned)).sources
        else {
            panic!("both sides pin sources");
        };
        assert_eq!(changes.len(), 1, "{changes:?}");
        assert_eq!(changes[0].axis, PinKind::Uboot);
        assert_eq!((&changes[0].reference, &changes[0].commit), (&None, &None));
        assert_eq!(
            changes[0].revision,
            Some(Change {
                from: Some("1".into()),
                to: Some("2".into()),
            })
        );
    }

    /// A setting that moved with no pin shows in two locks as the revision and the digest
    /// of the package it reaches, on that package's axis.
    #[test]
    fn a_package_revision_and_digest_are_compared_on_its_axis() {
        let at = |revision: u32, digest: &str| {
            let mut lock = base_lock();
            let ffmpeg = lock.ffmpeg.as_mut().unwrap();
            ffmpeg.revision = revision;
            ffmpeg.inputs_sha256 = digest.repeat(64);
            lock.userspace[0].revision = revision;
            lock.userspace[0].inputs_sha256 = digest.repeat(64);
            Side::from_lock("lock", &lock)
        };
        let Section::Compared { changes, .. } = compare(&at(1, "1"), &at(2, "2")).sources else {
            panic!("both sides pin sources");
        };
        let axes: Vec<String> = changes.iter().map(|c| c.axis.label()).collect();
        assert_eq!(axes, ["mpp", "ffmpeg-base"], "{changes:?}");
        for change in &changes {
            assert_eq!((&change.reference, &change.commit), (&None, &None));
            assert_eq!(change.revision.as_ref().unwrap().to.as_deref(), Some("2"));
            assert!(change.digest.is_some());
        }
    }

    /// An app's build pins more than its tree, and each input is its own axis: a new
    /// SDK and the NuGet set it re-resolved read as two changes while the app's commit
    /// stays put.
    #[test]
    fn each_input_of_an_app_build_is_its_own_axis() {
        let app = |sdk: &str, nuget: char| crate::lock::AppPin {
            name: "jellyfin".into(),
            source: "https://example.invalid/jellyfin.git".into(),
            reference: "v12.1".into(),
            commit: "1".repeat(40),
            revision: 1,
            inputs_sha256: "0".repeat(64),
            patches: Some(applied(&["jellyfin"], "a5")),
            dotnet: Some(crate::lock::DotnetPins {
                packaging: crate::lock::GitPin {
                    source: "https://example.invalid/jellyfin-packaging.git".into(),
                    reference: "v12.1-202609142034".into(),
                    commit: "3".repeat(40),
                },
                sdk: crate::model::DotnetSdk {
                    version: sdk.into(),
                    sha512: [("amd64".to_string(), "a".repeat(128))]
                        .into_iter()
                        .collect(),
                },
                nuget: crate::lock::NugetPin {
                    manifest: "x.jellyfin.nuget.lock".into(),
                    manifest_sha256: nuget.to_string().repeat(64),
                },
            }),
        };
        let mut old = base_lock();
        old.apps = vec![app("10.0.401", 'b')];
        let mut new = base_lock();
        new.apps = vec![app("10.0.402", 'c')];
        let (left, right) = (Side::from_lock("old", &old), Side::from_lock("new", &new));
        let Section::Compared { changes, .. } = compare(&left, &right).sources else {
            panic!("both sides pin sources");
        };
        assert_eq!(
            changes.iter().map(|c| c.axis.label()).collect::<Vec<_>>(),
            vec!["app:jellyfin:sdk", "app:jellyfin:nuget"]
        );
    }

    #[test]
    fn a_blob_that_moved_under_a_fixed_name_shows_as_a_digest_change() {
        let left = Side::from_lock("old", &base_lock());
        let mut newer = base_lock();
        newer.blobs.as_mut().unwrap().tpl = Some(format!("ddr.bin@sha256:{}", "3".repeat(64)));
        let right = Side::from_lock("new", &newer);

        let Section::Compared { changes, .. } = compare(&left, &right).blobs else {
            panic!("both sides pin blobs");
        };
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].axis, "rkbin:tpl");
        assert!(changes[0].pin.from.as_ref().unwrap().contains("ddr.bin"));
        assert!(changes[0]
            .pin
            .to
            .as_ref()
            .unwrap()
            .ends_with(&"3".repeat(64)));
    }

    /// A lock as a Raspberry Pi's is: GPU firmware in place of u-boot and rkbin blobs.
    fn rpi_lock(files: &[(&str, char)]) -> Lock {
        let mut lock = base_lock();
        lock.uboot = None;
        lock.blobs = None;
        lock.gpu_firmware = Some(GpuFirmwarePin {
            source: "https://example.invalid/firmware.git".into(),
            reference: "1.20260915".into(),
            commit: "7".repeat(40),
            files: files
                .iter()
                .map(|(file, digest)| format!("{file}@sha256:{}", digest.to_string().repeat(64)))
                .collect(),
        });
        lock
    }

    /// The firmware files are matched by name, so a file whose bytes moved reads as one
    /// digest change, and a file one side has and the other does not reads as an
    /// addition or a removal. The release they came from is the `gpu-firmware` axis of
    /// the sources.
    #[test]
    fn gpu_firmware_files_are_compared_by_name() {
        let left = Side::from_lock(
            "old",
            &rpi_lock(&[
                ("bootcode.bin", '1'),
                ("start.elf", '2'),
                ("fixup.dat", '3'),
            ]),
        );
        let mut newer = rpi_lock(&[
            ("bootcode.bin", '1'),
            ("start.elf", '4'),
            ("start_cd.elf", '5'),
        ]);
        newer.gpu_firmware.as_mut().unwrap().reference = "1.20261101".into();
        let right = Side::from_lock("new", &newer);
        let report = compare(&left, &right);

        let Section::Compared { changes, .. } = &report.gpu_firmware else {
            panic!("both sides pin GPU firmware");
        };
        let file = |side: &Option<String>| {
            side.as_deref()
                .map(|p| p.split_once('@').unwrap().0.to_owned())
        };
        assert_eq!(
            changes
                .iter()
                .map(|c| (file(&c.pin.from), file(&c.pin.to)))
                .collect::<Vec<_>>(),
            [
                (Some("start.elf".into()), Some("start.elf".into())),
                (Some("fixup.dat".into()), None),
                (None, Some("start_cd.elf".into())),
            ]
        );
        assert!(changes[0]
            .pin
            .to
            .as_ref()
            .unwrap()
            .ends_with(&"4".repeat(64)));

        let Section::Compared { changes, .. } = &report.sources else {
            panic!("both sides pin sources");
        };
        let axis = changes
            .iter()
            .find(|c| c.axis == PinKind::GpuFirmware)
            .unwrap();
        assert_eq!(
            axis.reference,
            Some(Change {
                from: Some("1.20260915".into()),
                to: Some("1.20261101".into()),
            })
        );
        assert!(!report.is_quiet());
    }

    /// A lock records its firmware pins in full, so a build that has none is evidence of
    /// none: against a build that has some, every file is a change. Two builds that have
    /// none leave the section with nothing to compare. A side read from no document at
    /// all is the one that does not record them.
    #[test]
    fn a_build_without_firmware_is_compared_against_one_that_has_it() {
        let rpi = Side::from_lock("rpi.lock", &rpi_lock(&[("start.elf", '2')]));
        let rk1 = Side::from_lock("rk1.lock", &base_lock());
        let report = compare(&rk1, &rpi);
        let Section::Compared { changes, .. } = &report.gpu_firmware else {
            panic!("both locks state their GPU firmware");
        };
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].pin.from, None);
        assert!(changes[0]
            .pin
            .to
            .as_ref()
            .unwrap()
            .starts_with("start.elf@"));
        let Section::Compared { changes, .. } = &report.blobs else {
            panic!("both locks state their rkbin blobs");
        };
        assert_eq!(changes.len(), 2, "{changes:?}");
        assert!(changes.iter().all(|c| c.pin.to.is_none()), "{changes:?}");

        assert_eq!(
            compare(&rk1, &rk1).gpu_firmware,
            Section::Unavailable {
                why: "neither side uses GPU firmware".into()
            }
        );
        assert_eq!(
            compare(&rpi, &rpi).blobs,
            Section::Unavailable {
                why: "neither side uses an rkbin blob".into()
            }
        );
        assert_eq!(compare(&rpi, &rpi).gpu_firmware, Section::compared(vec![]));
        let unread = Side {
            label: "bare".into(),
            ..Side::default()
        };
        assert_eq!(
            compare(&unread, &rpi).gpu_firmware,
            Section::Unavailable {
                why: "bare does not record its firmware files".into()
            }
        );
    }

    /// Merging the two documents for one build gives a side that has everything
    /// either of them has: the lock's pins, and the manifest's flavor and builder.
    #[test]
    fn a_side_merged_from_both_documents_answers_more_than_either() {
        let lock_side = Side::from_lock("turing-rk1/forky", &base_lock());
        let prov_side = Side {
            label: "turing-rk1-forky.provenance.toml".into(),
            kernel: Some(KernelFacts {
                id: "rk3588-mainline-7.1".into(),
                flavor: Some("mainline".into()),
                ..KernelFacts::default()
            }),
            builder: Some(BuilderFacts {
                version: "0.4.2".into(),
                commit: None,
                dirty: false,
                config_commit: None,
                config_dirty: false,
                ferroday_cage: "0.4.4".into(),
                host_arch: "x86_64".into(),
                target_arch: "arm64".into(),
                cross_compile: "aarch64-linux-gnu-".into(),
                archives: BTreeMap::new(),
            }),
            ..Side::default()
        };
        let merged = lock_side.merge(prov_side);
        let kernel = merged.kernel.as_ref().unwrap();
        // The lock's value where it has one, the manifest's where it does not.
        assert_eq!(kernel.flavor.as_deref(), Some("mainline"));
        assert_eq!(merged.pins, Some(base_lock().source_pins()));
        assert!(merged.builder.is_some());
        // The label is the left side's: merge folds facts in, it does not rename.
        assert_eq!(merged.label, "turing-rk1/forky");
    }

    /// A lock records no kernel flavor, so an unchanged kernel compared against the
    /// recipe it was written for (whose resolve states the flavor) is unchanged.
    #[test]
    fn a_flavor_one_side_does_not_record_is_not_a_change() {
        let old_lock = Side::from_lock("old.lock", &base_lock());
        let recipe = Side::from_lock("turing-rk1/forky", &base_lock()).merge(Side {
            kernel: Some(KernelFacts {
                id: "rk3588-mainline-7.1".into(),
                flavor: Some("mainline".into()),
                ..KernelFacts::default()
            }),
            ..Side::default()
        });
        let Section::Compared { changes, .. } = compare(&old_lock, &recipe).kernel else {
            panic!("both sides name a kernel");
        };
        assert_eq!(changes.flavor, None);
        assert!(changes.is_empty(), "{changes:?}");

        // The revision is a lock's, so two locks compare it.
        let mut repinned = base_lock();
        repinned.kernel.as_mut().unwrap().revision = 2;
        let Section::Compared { changes, .. } =
            compare(&old_lock, &Side::from_lock("new.lock", &repinned)).kernel
        else {
            panic!("both sides name a kernel");
        };
        assert_eq!(
            changes.pin.unwrap().revision,
            Some(Change {
                from: Some("1".into()),
                to: Some("2".into()),
            })
        );
    }

    /// A build's manifest compared against the lock it was built from: nothing differs in
    /// any section, and every value the manifest does not state is listed against it. The
    /// lock has every table a lock can have, so a pin the manifest drops shows here as one
    /// the build removed.
    #[test]
    fn a_lock_and_the_manifest_of_its_own_build_state_the_same_thing() {
        use crate::testsupport::{full_lock, manifest_of};
        let mut lock = full_lock();
        let prov = manifest_of(&lock);
        lock.rootfs.as_mut().unwrap().manifest_sha256 = Some(prov.rootfs.manifest_sha256.clone());
        let locked = Side::from_lock("forky.lock", &lock);
        let built = Side::from_provenance("forky.provenance.toml", &prov);
        let report = compare(&locked, &built);
        assert!(report.is_quiet(), "{report:#?}");

        fn silent<T>(section: &Section<T>) -> Vec<(&str, Vec<&str>)> {
            let Section::Compared { unstated, .. } = section else {
                panic!("both documents answer the section");
            };
            unstated
                .iter()
                .map(|u| {
                    let fields = u.fields.iter().map(String::as_str).collect();
                    (u.side.as_str(), fields)
                })
                .collect()
        }
        let manifest = "forky.provenance.toml";
        assert_eq!(silent(&report.kernel), [("forky.lock", vec!["flavor"])]);
        assert_eq!(silent(&report.patches), []);
        assert_eq!(silent(&report.sources), []);
        assert_eq!(
            silent(&report.rootfs),
            [(manifest, vec!["captured snapshot"])]
        );
        assert_eq!(silent(&report.blobs), []);
        assert_eq!(silent(&report.gpu_firmware), []);
        assert_eq!(silent(&report.extra_debs), []);

        // The two agree in both directions, and folding them leaves nothing unstated.
        assert!(compare(&built, &locked).is_quiet());
        let whole = built.merge(locked.clone());
        assert!(silent(&compare(&whole, &locked).sources).is_empty());
    }

    /// Two locks that differ in one pin never compare as the same thing, whichever pin it
    /// is: a configuration digest, a clone URL, an SDK digest, the order of a series, the
    /// suite, the timestamp or the captured snapshot.
    #[test]
    fn a_lock_that_differs_in_any_one_pin_is_a_change() {
        let base = crate::testsupport::full_lock();
        type Edit = fn(&mut Lock);
        let edits: [(&str, Edit); 15] = [
            ("kernel config digest", |l| {
                l.kernel.as_mut().unwrap().config_sha256 = "0".repeat(64)
            }),
            ("u-boot config digest", |l| {
                l.uboot.as_mut().unwrap().config_sha256 = "0".repeat(64)
            }),
            ("u-boot source", |l| {
                l.uboot.as_mut().unwrap().source = "https://fork.invalid/u.git".into()
            }),
            ("patches source", |l| {
                l.patches.as_mut().unwrap().source = "https://fork.invalid/p.git".into()
            }),
            ("series order", |l| {
                let uboot = l.uboot.as_mut().unwrap();
                uboot.patches.as_mut().unwrap().series.reverse()
            }),
            ("applied patches", |l| {
                l.apps[0].patches.as_mut().unwrap().sha256 = "0".repeat(64)
            }),
            ("module inputs digest", |l| {
                l.kmods[0].inputs_sha256 = "f".repeat(64)
            }),
            ("module source", |l| {
                l.kmods[0].source = "https://fork.invalid/k.git".into()
            }),
            ("sdk digest", |l| {
                let dotnet = l.apps[0].dotnet.as_mut().unwrap();
                dotnet.sdk.sha512.insert("amd64".into(), "b".repeat(128));
            }),
            ("distro", |l| {
                l.rootfs.as_mut().unwrap().distro = "ubuntu".into()
            }),
            ("suite", |l| l.rootfs.as_mut().unwrap().suite = "sid".into()),
            ("epoch", |l| {
                l.rootfs.as_mut().unwrap().source_date_epoch += 1
            }),
            ("package manifest", |l| {
                l.rootfs.as_mut().unwrap().manifest_sha256 = Some("0".repeat(64))
            }),
            ("snapshot", |l| l.snapshot = None),
            ("firmware", |l| {
                l.gpu_firmware.as_mut().unwrap().files = vec!["start.elf@sha256:3".into()]
            }),
        ];
        let left = Side::from_lock("old", &base);
        assert!(compare(&left, &left).is_quiet());
        for (what, edit) in edits {
            let mut lock = base.clone();
            edit(&mut lock);
            let report = compare(&left, &Side::from_lock("new", &lock));
            assert!(!report.is_quiet(), "{what}: {report:#?}");
        }
    }

    /// A `patches` repository one side alone pins was gained, and reports its ref as
    /// arriving from nothing.
    #[test]
    fn a_gained_patches_repository_reports_its_ref() {
        let gained = base_lock();
        let mut lock = gained.clone();
        lock.patches = None;
        lock.kernel.as_mut().unwrap().patches = None;
        let Section::Compared { changes, unstated } = compare(
            &Side::from_lock("forky.lock", &lock),
            &Side::from_lock("new.lock", &gained),
        )
        .patches
        else {
            panic!("both sides say what they apply");
        };
        let reference = changes.repository.unwrap().reference.unwrap();
        assert_eq!(reference.to.as_deref(), Some("v1.2.0"));
        assert_eq!(reference.from, None);
        assert_eq!(changes.applied[0].axis, PinKind::Kernel);
        assert_eq!(unstated, []);
    }

    /// One mirror serves a release and its `-updates` pocket under one URL. Each has a
    /// release state of its own, and either one moving is a change.
    #[test]
    fn two_suites_of_one_mirror_are_two_archives() {
        let mut prov = crate::testsupport::sample_manifest();
        let mut updates = prov.archives[0].clone();
        updates.suite = "forky-updates".into();
        updates.release_sha256 = "1".repeat(64);
        prov.archives.insert(1, updates);
        let left = Side::from_provenance("july", &prov);
        for (moved, suite) in [(0, "forky"), (1, "forky-updates")] {
            let mut later = prov.clone();
            later.archives[moved].release_sha256 = "2".repeat(64);
            let report = compare(&left, &Side::from_provenance("august", &later));
            let Section::Compared { changes, .. } = &report.builder else {
                panic!("both sides have a provenance manifest");
            };
            assert_eq!(changes.archives.len(), 1);
            assert_eq!(changes.archives[0].suite, suite);
        }
    }

    fn deb(
        location: &str,
        sha: char,
        targets: &[crate::model::ExtraDebTarget],
    ) -> crate::model::ExtraDeb {
        let (url, path) = if location.starts_with("https://") {
            (Some(location.to_string()), None)
        } else {
            (None, Some(location.to_string()))
        };
        crate::model::ExtraDeb {
            url,
            path,
            sha256: sha.to_string().repeat(64),
            targets: targets.to_vec(),
        }
    }

    /// Pre-built debs are matched by where they come from: a vendored file replaced in
    /// place is one sha256 change, and a deb only one side pulls is an addition or a
    /// removal.
    #[test]
    fn extra_debs_are_matched_by_location() {
        use crate::model::ExtraDebTarget::{Ffmpeg, Image};
        let mut old = base_lock();
        old.extra_debs = vec![
            deb("debs/libdavs2.deb", '1', &[Image]),
            deb("debs/libdavs2-dev.deb", '2', &[Ffmpeg]),
            deb("https://example.invalid/gone.deb", '3', &[Image]),
        ];
        let mut new = base_lock();
        new.extra_debs = vec![
            deb("debs/libdavs2.deb", '4', &[Image]),
            deb("debs/libdavs2-dev.deb", '2', &[Image, Ffmpeg]),
            deb("https://example.invalid/new.deb", '5', &[Image]),
        ];
        let Section::Compared { changes, .. } =
            compare(&Side::from_lock("old", &old), &Side::from_lock("new", &new)).extra_debs
        else {
            panic!("both sides pull debs");
        };
        let row = |loc: &str| changes.iter().find(|c| c.location == loc).unwrap();
        assert_eq!(changes.len(), 4);

        let replaced = row("debs/libdavs2.deb");
        assert!(replaced
            .sha256
            .as_ref()
            .unwrap()
            .to
            .as_ref()
            .unwrap()
            .starts_with('4'));
        assert_eq!(replaced.targets, None);

        let retargeted = row("debs/libdavs2-dev.deb");
        assert_eq!(retargeted.sha256, None);
        assert_eq!(
            retargeted.targets,
            Some(Change {
                from: Some("ffmpeg".into()),
                to: Some("image,ffmpeg".into()),
            })
        );

        assert_eq!(
            row("https://example.invalid/gone.deb")
                .sha256
                .as_ref()
                .unwrap()
                .to,
            None
        );
        assert_eq!(
            row("https://example.invalid/new.deb")
                .sha256
                .as_ref()
                .unwrap()
                .from,
            None
        );
    }

    /// Two builds that pull no pre-built deb have nothing to compare, and a side that
    /// does not record its debs at all says so.
    #[test]
    fn extra_debs_neither_side_pulls_are_unavailable() {
        let lock = Side::from_lock("a", &base_lock());
        assert!(matches!(
            compare(&lock, &Side::from_lock("b", &base_lock())).extra_debs,
            Section::Unavailable { .. }
        ));
        let Section::Unavailable { why } = compare(&lock, &Side::default()).extra_debs else {
            panic!("a default side records no debs");
        };
        assert!(why.contains("does not record"), "{why}");
    }

    /// Two images' files compare path by path, the per-image `/etc/shadow` included; a
    /// side with no file manifest makes the section unavailable and names that side.
    #[test]
    fn the_files_section_compares_two_images_and_names_a_side_without_one() {
        use crate::files::{FileEntry, FileManifest, FileType};
        let entry = |name: &str, sha: char| FileEntry {
            name: name.into(),
            file_type: FileType::Reg,
            mode: 0o644,
            uid: 0,
            gid: 0,
            mtime_nsec: 0,
            size: 1,
            sha256: Some(sha.to_string().repeat(64)),
            target: None,
            device: None,
            inode_token: 0,
            xattrs: BTreeMap::new(),
        };
        let root = FileEntry {
            file_type: FileType::Dir,
            mode: 0o755,
            size: 0,
            sha256: None,
            ..entry("", 'a')
        };
        let manifest = |shadow: char| FileManifest {
            root: root.clone(),
            entries: vec![entry("etc", 'a'), entry("etc/shadow", shadow)],
        };
        let left = Side {
            label: "one".into(),
            files: Some(manifest('a')),
            ..Side::default()
        };
        let right = Side {
            label: "two".into(),
            files: Some(manifest('b')),
            ..Side::default()
        };
        let Section::Compared { changes, .. } = compare(&left, &right).files else {
            panic!("both sides have a file manifest");
        };
        assert_eq!(changes.changed.len(), 1);
        assert_eq!(changes.changed[0].path, "/etc/shadow");
        assert_eq!(changes.changed[0].fields, ["sha256"]);

        let bare = Side {
            label: "turing-rk1/forky".into(),
            ..Side::default()
        };
        let Section::Unavailable { why } = compare(&left, &bare).files else {
            panic!("one side has no file manifest");
        };
        assert_eq!(
            why,
            "turing-rk1/forky does not record a rootfs file manifest"
        );
    }

    fn repo(suite: &str) -> ArchiveKey {
        ArchiveKey {
            mirror: "https://deb.debian.org/debian".into(),
            suite: suite.into(),
        }
    }

    /// The case the report exists to make mechanical: the config held still and the
    /// output moved anyway, because the archive underneath it did.
    #[test]
    fn an_archive_that_moved_under_an_unchanged_config_is_its_own_section() {
        let facts = |release: &str| BuilderFacts {
            version: "0.4.2".into(),
            commit: Some("deadbeef".into()),
            dirty: false,
            config_commit: None,
            config_dirty: false,
            ferroday_cage: "0.4.4".into(),
            host_arch: "x86_64".into(),
            target_arch: "arm64".into(),
            cross_compile: "aarch64-linux-gnu-".into(),
            archives: [(repo("forky"), release.into())].into(),
        };
        let left = Side {
            label: "july".into(),
            builder: Some(facts("aaa")),
            ..Side::default()
        };
        let right = Side {
            label: "august".into(),
            builder: Some(facts("bbb")),
            ..Side::default()
        };
        let Section::Compared { changes, .. } = compare(&left, &right).builder else {
            panic!("both sides have a provenance manifest");
        };
        assert!(changes.version.is_none());
        assert_eq!(changes.archives.len(), 1);
        assert_eq!(changes.archives[0].mirror, "https://deb.debian.org/debian");
        assert_eq!(changes.archives[0].suite, "forky");
        assert_eq!(
            changes.archives[0].release_sha256,
            Change {
                from: Some("aaa".into()),
                to: Some("bbb".into())
            }
        );
    }

    /// The builder and the config can both hold still while the library that
    /// sandboxed and provisioned the build moves underneath them, which is a change to
    /// what produced the image and has to read as one.
    #[test]
    fn a_provisioner_that_moved_under_an_unchanged_builder_is_its_own_change() {
        let facts = |cage: &str| BuilderFacts {
            version: "0.4.2".into(),
            commit: Some("deadbeef".into()),
            dirty: false,
            config_commit: None,
            config_dirty: false,
            ferroday_cage: cage.into(),
            host_arch: "x86_64".into(),
            target_arch: "arm64".into(),
            cross_compile: "aarch64-linux-gnu-".into(),
            archives: BTreeMap::new(),
        };
        let left = Side {
            label: "before".into(),
            builder: Some(facts("0.4.3")),
            ..Side::default()
        };
        let right = Side {
            label: "after".into(),
            builder: Some(facts("0.4.4")),
            ..Side::default()
        };
        let Section::Compared { changes, .. } = compare(&left, &right).builder else {
            panic!("both sides have a provenance manifest");
        };
        assert_eq!(
            changes.ferroday_cage,
            Some(Change {
                from: Some("0.4.3".into()),
                to: Some("0.4.4".into())
            })
        );
        // Everything the builder itself states held still, so the report must not
        // suggest otherwise — the whole point is that this moved on its own.
        assert!(changes.version.is_none());
        assert!(changes.commit.is_none());
        assert!(!changes.is_empty());
    }

    #[test]
    fn a_report_over_two_identical_sides_is_quiet() {
        let mut side = Side::from_lock("same", &base_lock());
        side.packages = Some(vec![pkg("libc6", "2.41-1", "aa")]);
        side.kconfig = Some(FragmentSet::merge([("f.config", "CONFIG_A=y\n")]));
        let report = compare(&side, &side);
        assert!(report.is_quiet(), "{report:?}");
        // Quiet is not the same as unavailable: the sections that *were* compared say
        // so, and only the ones neither side records are unavailable.
        assert!(matches!(report.packages, Section::Compared { .. }));
        assert!(matches!(report.kernel, Section::Compared { .. }));
    }
}
