//! Compare two build points: what moved between them, section by section.
//!
//! Pure, a deterministic comparison of values the caller has already read. The whole
//! report is therefore unit-testable without a build, a network, or a checkout.
//! Reading the documents is the caller's job ([`Side`] is what it hands over), and
//! deciding what changed is this module's.
//!
//! A side can be described by a [`Lock`], by a [`ProvenanceManifest`], or by both. The
//! two contain overlapping but different facts: a lock has no toolchain, and a manifest
//! has no package revision. So both are normalized into one [`Side`] first, and a
//! section neither side can answer reports itself [`Unavailable`](Section::Unavailable)
//! rather than as "nothing changed". The distinction matters: "the blobs are identical"
//! and "neither document records blobs" are different results, and only one of them is
//! evidence. A value one side alone states inside a section both answer is listed as
//! [`Unstated`], for the same reason.
//!
//! [`Side::from_lock`] takes a [`Lock`] and its tables apart field by field. A pin the
//! lock gains does not compile until this module compares it or says why it does not.
//!
//! Typed rather than a generic TOML-value diff, so a version bump renders as
//! `linux-image-arm64 7.1.5 -> 7.1.6` and not as two opaque lines.

use crate::kconfig::{self, FragmentSet};
use crate::lock::{
    AppPin, BlobsPin, DotnetPins, FfmpegPins, GitPin, GpuFirmwarePin, KernelPin, KmodPin, Lock,
    NugetPin, PatchesPin, RootfsPin, SnapshotPin, TfaPin, UbootPin, UserspacePin,
};
use crate::manifest::Package;
use crate::model::{DotnetSdk, ExtraDeb, ExtraDebTarget};
use crate::provenance::{
    AppSourceProvenance, KmodSourceProvenance, MediaAccelProvenance, ProvenanceManifest,
    SourcesProvenance, UserspaceSourceProvenance,
};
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
    /// The patch axes it pins, at most one per axis (`kernel`, `uboot`).
    pub patches: Vec<PatchAxis>,
    /// Every non-kernel source axis it pins, in a stable order.
    pub sources: Vec<SourcePin>,
    /// The rkbin blobs its boot chain consumes. Every pin inside is `None` for a build
    /// that consumes none.
    pub blobs: Option<BlobFacts>,
    /// The GPU firmware a Raspberry Pi's boot ROM loads from its boot volume, one
    /// `"<file>@sha256:<hex>"` pin per file in the SoC layer's order. The commit they
    /// are fetched at is the `gpu-firmware` axis of [`sources`](Self::sources). Empty for
    /// a build that has none.
    pub gpu_firmware: Option<Vec<String>>,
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

/// The kernel a build point uses.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KernelFacts {
    /// Kernel definition id (`rk3588-mainline-7.1`).
    pub id: String,
    /// How it is obtained (`mainline`, `vendor`, `distro-package`). Recorded by a
    /// provenance manifest and by a resolve. A lock states it only implicitly, by
    /// whether it pins a commit at all. A side read from a lock alone leaves it `None`,
    /// which the comparison reads as unstated rather than as a change.
    pub flavor: Option<String>,
    /// The clone URL the commit was pinned from. Lock-only: a commit id means
    /// nothing outside its repo, so a source that moved reinterprets every pin under
    /// it. A side read from a provenance manifest leaves it `None`, which the
    /// comparison reads as unstated.
    pub source: Option<String>,
    /// The pinned ref. Absent for a distro-package kernel, which is not fetched.
    pub reference: Option<String>,
    /// The exact commit that ref pointed at.
    pub commit: Option<String>,
    /// The package revision a lock gives a compiled kernel
    /// ([`KernelPin::revision`](crate::lock::KernelPin::revision)). Lock-only, so a side
    /// read from a provenance manifest leaves it unstated.
    pub revision: Option<String>,
    /// Digest over the configuration inputs of a compiled kernel
    /// ([`KernelPin::config_sha256`](crate::lock::KernelPin::config_sha256)). Lock-only,
    /// like the revision.
    pub config_sha256: Option<String>,
    /// The package a distro-package kernel installs. Absent for a compiled one.
    pub package: Option<String>,
}

/// One patch axis's pin: which series, from which commit of the patches repo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchAxis {
    /// Which axis (`kernel` or `uboot`) — the two pin independently.
    pub axis: String,
    /// The series, in application order.
    pub series: Vec<String>,
    /// Clone URL of the patches repo. A provenance manifest leaves it, and the ref below,
    /// unstated for an app's series.
    pub source: Option<String>,
    /// The patches-repo ref.
    pub reference: Option<String>,
    /// The patches-repo commit.
    pub commit: Option<String>,
}

/// One pinned source tree outside the kernel and patch axes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourcePin {
    /// Axis name. One of:
    ///
    /// - `uboot`.
    /// - `tfa`, when the BL31 is built from Trusted Firmware-A.
    /// - `rkbin`, the commit the boot chain's rkbin blobs are fetched at.
    /// - `gpu-firmware`, the release a Raspberry Pi's GPU firmware is fetched at.
    /// - `mpp`, `librga`, or `libmali`.
    /// - `ffmpeg-base` or `ffmpeg-rockchip`.
    /// - `kmod:<name>`, for a board's out-of-tree module.
    /// - `app:<name>`, and `app:<name>:packaging`, `:sdk` and `:nuget` beside it.
    pub axis: String,
    /// The clone URL. A lock states it for every axis, a provenance manifest for the
    /// firmware and module axes alone.
    pub source: Option<String>,
    /// The pinned ref.
    pub reference: Option<String>,
    /// The exact commit.
    pub commit: Option<String>,
    /// The package revision a lock gives what this axis builds: u-boot
    /// ([`UbootPin::revision`](crate::lock::UbootPin::revision)), a userspace tree,
    /// `ffmpeg-base`, a module or an app. It is lock-only, like the kernel's
    /// ([`KernelFacts::revision`]).
    pub revision: Option<String>,
    /// A digest the axis pins beside its commit. That is the u-boot configuration inputs,
    /// what another package is built from, or an SDK's tarballs as comma-separated
    /// `arch:sha512` pairs. Lock-only.
    pub digest: Option<String>,
}

impl SourcePin {
    /// A pin that is one commit of one repository, with no revision and no digest.
    fn git(axis: impl Into<String>, source: &str, reference: &str, commit: &str) -> Self {
        SourcePin {
            source: Some(source.to_string()),
            ..SourcePin::commit(axis, Some(reference), Some(commit))
        }
    }

    /// This pin with the `revision` of the package it is built into, and the `digest` a
    /// lock records of that package's inputs.
    fn package(self, revision: u32, digest: &str) -> Self {
        SourcePin {
            revision: Some(revision.to_string()),
            digest: Some(digest.to_string()),
            ..self
        }
    }

    /// A pin whose document states a ref and a commit and no more.
    fn commit(axis: impl Into<String>, reference: Option<&str>, commit: Option<&str>) -> Self {
        SourcePin {
            axis: axis.into(),
            source: None,
            reference: reference.map(str::to_string),
            commit: commit.map(str::to_string),
            revision: None,
            digest: None,
        }
    }
}

/// The rkbin blob pins a boot chain consumes, each `"<file>@sha256:<hex>"`. All of them
/// `None` for a boot chain that consumes none.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BlobFacts {
    /// rkbin BL31 pin, `None` when the BL31 is built from TF-A.
    pub atf: Option<String>,
    /// DDR TPL pin, `None` when u-boot builds its own.
    pub tpl: Option<String>,
    /// Optional BL32 (OP-TEE) pin.
    pub bl32: Option<String>,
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

/// The axis names of the inputs a `dotnet-deb` app pins beside its tree.
///
/// The SDK has a release and no commit, and the NuGet sidecar has a file and a digest.
/// Both use the ref-and-commit pair, so a moved one reads as a moved pin.
fn app_axis(app: &str, input: &str) -> String {
    format!("app:{app}:{input}")
}

/// Where a pre-built deb comes from: the url or the path, whichever it was declared with.
/// Validation guarantees exactly one.
pub(crate) fn deb_location(deb: &ExtraDeb) -> String {
    deb.url
        .clone()
        .or_else(|| deb.path.clone())
        .unwrap_or_default()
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

/// An SDK's tarball digests, as comma-separated `arch:sha512` pairs in architecture order.
pub(crate) fn sdk_digest(sdk: &DotnetSdk) -> String {
    sdk.sha512
        .iter()
        .map(|(arch, sha)| format!("{arch}:{sha}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// A lock's patches pin as the axis of that name.
fn patch_axis(axis: String, pin: &PatchesPin) -> PatchAxis {
    let PatchesPin {
        series,
        source,
        reference,
        commit,
    } = pin;
    PatchAxis {
        axis,
        series: series.clone(),
        source: Some(source.clone()),
        reference: Some(reference.clone()),
        commit: Some(commit.clone()),
    }
}

/// The source axes and the patch axis one app of a lock contributes.
fn app_pins(app: &AppPin, sources: &mut Vec<SourcePin>, patch_axes: &mut Vec<PatchAxis>) {
    let AppPin {
        name,
        source,
        reference,
        commit,
        revision,
        inputs_sha256,
        patches,
        dotnet,
    } = app;
    sources.push(
        SourcePin::git(format!("app:{name}"), source, reference, commit)
            .package(*revision, inputs_sha256),
    );
    if let Some(p) = patches {
        patch_axes.push(patch_axis(format!("app:{name}"), p));
    }
    let Some(DotnetPins {
        packaging,
        sdk,
        nuget: NugetPin {
            manifest,
            manifest_sha256,
        },
    }) = dotnet
    else {
        return;
    };
    let GitPin {
        source,
        reference,
        commit,
    } = packaging;
    sources.push(SourcePin::git(
        app_axis(name, "packaging"),
        source,
        reference,
        commit,
    ));
    let DotnetSdk { version, sha512: _ } = sdk;
    sources.push(SourcePin {
        digest: Some(sdk_digest(sdk)),
        ..SourcePin::commit(app_axis(name, "sdk"), Some(version), None)
    });
    sources.push(SourcePin::commit(
        app_axis(name, "nuget"),
        Some(manifest),
        Some(manifest_sha256),
    ));
}

impl Side {
    /// Normalize a [`Lock`] into a side.
    ///
    /// Fills every section a lock can answer. [`packages`](Self::packages) and
    /// [`kconfig`](Self::kconfig) are left `None` for the caller, and
    /// [`builder`](Self::builder) stays `None` permanently: a lock describes a build
    /// point, not a run of one.
    pub fn from_lock(label: impl Into<String>, lock: &Lock) -> Self {
        // Exhaustive here and in every table below, so a pin the lock gains does not
        // compile until it is compared or named as one that is not.
        let Lock {
            kernel,
            patches,
            uboot,
            uboot_patches,
            tfa,
            userspace,
            ffmpeg,
            kmods,
            apps,
            rootfs,
            blobs,
            gpu_firmware,
            extra_debs,
            snapshot,
        } = lock;
        let mut sources = Vec::new();
        let mut patch_axes = Vec::new();
        if let Some(p) = patches {
            patch_axes.push(patch_axis("kernel".into(), p));
        }
        if let Some(p) = uboot_patches {
            patch_axes.push(patch_axis("uboot".into(), p));
        }
        if let Some(UbootPin {
            source,
            reference,
            commit,
            revision,
            config_sha256,
        }) = uboot
        {
            sources.push(
                SourcePin::git("uboot", source, reference, commit)
                    .package(*revision, config_sha256),
            );
        }
        if let Some(TfaPin {
            source,
            reference,
            commit,
        }) = tfa
        {
            sources.push(SourcePin::git("tfa", source, reference, commit));
        }
        let blob_facts = match blobs {
            Some(BlobsPin {
                source,
                reference,
                commit,
                atf,
                tpl,
                bl32,
            }) => {
                sources.push(SourcePin::git("rkbin", source, reference, commit));
                BlobFacts {
                    atf: atf.clone(),
                    tpl: tpl.clone(),
                    bl32: bl32.clone(),
                }
            }
            None => BlobFacts::default(),
        };
        let gpu_files = match gpu_firmware {
            Some(GpuFirmwarePin {
                source,
                reference,
                commit,
                files,
            }) => {
                sources.push(SourcePin::git("gpu-firmware", source, reference, commit));
                files.clone()
            }
            None => Vec::new(),
        };
        for pin in userspace {
            let UserspacePin {
                name,
                source,
                reference,
                commit,
                revision,
                inputs_sha256,
            } = pin;
            sources.push(
                SourcePin::git(name, source, reference, commit).package(*revision, inputs_sha256),
            );
        }
        if let Some(FfmpegPins {
            revision,
            inputs_sha256,
            base,
            rockchip,
        }) = ffmpeg
        {
            let git = |axis, pin: &GitPin| {
                let GitPin {
                    source,
                    reference,
                    commit,
                } = pin;
                SourcePin::git(axis, source, reference, commit)
            };
            // The package is built from the base, and the provenance pin reaches nothing.
            sources.push(git("ffmpeg-base", base).package(*revision, inputs_sha256));
            sources.extend(rockchip.iter().map(|pin| git("ffmpeg-rockchip", pin)));
        }
        for pin in kmods {
            let KmodPin {
                name,
                source,
                reference,
                commit,
                revision,
                inputs_sha256,
            } = pin;
            sources.push(
                SourcePin::git(format!("kmod:{name}"), source, reference, commit)
                    .package(*revision, inputs_sha256),
            );
        }
        for app in apps {
            app_pins(app, &mut sources, &mut patch_axes);
        }
        Side {
            label: label.into(),
            kernel: kernel.as_ref().map(|k| {
                let KernelPin {
                    id,
                    source,
                    reference,
                    commit,
                    revision,
                    config_sha256,
                } = k;
                KernelFacts {
                    id: id.clone(),
                    flavor: None,
                    source: Some(source.clone()),
                    reference: Some(reference.clone()),
                    commit: Some(commit.clone()),
                    revision: Some(revision.to_string()),
                    config_sha256: Some(config_sha256.clone()),
                    package: None,
                }
            }),
            patches: patch_axes,
            sources,
            blobs: Some(blob_facts),
            gpu_firmware: Some(gpu_files),
            extra_debs: Some(extra_debs.clone()),
            rootfs: rootfs.as_ref().map(|r| {
                let RootfsPin {
                    distro,
                    suite,
                    // Where the package list is. What is in it is the digest below.
                    manifest: _,
                    manifest_sha256,
                    source_date_epoch,
                } = r;
                RootfsFacts {
                    distro: distro.clone(),
                    suite: suite.clone(),
                    source_date_epoch: *source_date_epoch,
                    manifest_sha256: manifest_sha256.clone(),
                    snapshot: Some(match snapshot {
                        Some(SnapshotPin { timestamp, mode }) => {
                            format!("{timestamp} ({})", mode.as_str())
                        }
                        None => "none".to_string(),
                    }),
                }
            }),
            packages: None,
            kconfig: None,
            builder: None,
            files: None,
        }
    }

    /// Normalize a [`ProvenanceManifest`] into a side.
    ///
    /// Fills one section a lock cannot ([`builder`](Self::builder)), and the others with
    /// less detail. It records no package revision, no configuration digest and no
    /// captured snapshot. It records a clone URL only for the patch series, the firmware
    /// and the modules. Each value it lacks arrives as `None`. Comparing a manifest against a lock
    /// lists those as [`Unstated`] rather than as changes.
    pub fn from_provenance(label: impl Into<String>, prov: &ProvenanceManifest) -> Self {
        let SourcesProvenance {
            kernel_id,
            kernel_flavor,
            kernel_ref,
            kernel_commit,
            kernel_package,
            patch_series,
            patches_source,
            patches_ref,
            patches_commit,
            uboot_ref,
            uboot_commit,
            uboot_patch_series,
            uboot_patches_source,
            uboot_patches_ref,
            uboot_patches_commit,
            tfa_ref,
            tfa_commit,
            media_accel,
        } = &prov.sources;
        let mut sources = Vec::new();
        let mut patches = Vec::new();
        for (axis, series, source, reference, commit) in [
            (
                "kernel",
                patch_series,
                patches_source,
                patches_ref,
                patches_commit,
            ),
            (
                "uboot",
                uboot_patch_series,
                uboot_patches_source,
                uboot_patches_ref,
                uboot_patches_commit,
            ),
        ] {
            if !series.is_empty() || commit.is_some() {
                patches.push(PatchAxis {
                    axis: axis.into(),
                    series: series.clone(),
                    source: source.clone(),
                    reference: reference.clone(),
                    commit: commit.clone(),
                });
            }
        }
        for (axis, reference, commit) in [
            ("uboot", uboot_ref, uboot_commit),
            ("tfa", tfa_ref, tfa_commit),
        ] {
            if reference.is_some() || commit.is_some() {
                sources.push(SourcePin::commit(
                    axis,
                    reference.as_deref(),
                    commit.as_deref(),
                ));
            }
        }
        if let Some(b) = &prov.blobs {
            sources.push(SourcePin::git("rkbin", &b.source, &b.reference, &b.commit));
        }
        if let Some(g) = &prov.gpu_firmware {
            sources.push(SourcePin::git(
                "gpu-firmware",
                &g.source,
                &g.reference,
                &g.commit,
            ));
        }
        for row in &prov.kmods {
            let KmodSourceProvenance {
                name,
                source,
                reference,
                commit,
            } = row;
            sources.push(SourcePin::git(
                format!("kmod:{name}"),
                source,
                reference,
                commit,
            ));
        }
        for row in &prov.userspace {
            let UserspaceSourceProvenance {
                name,
                reference,
                commit,
            } = row;
            sources.push(SourcePin::commit(name, Some(reference), Some(commit)));
        }
        if let Some(MediaAccelProvenance {
            ffmpeg_base_ref,
            ffmpeg_base_commit,
            ffmpeg_rockchip_ref,
            ffmpeg_rockchip_commit,
        }) = media_accel
        {
            sources.push(SourcePin::commit(
                "ffmpeg-base",
                Some(ffmpeg_base_ref),
                Some(ffmpeg_base_commit),
            ));
            if ffmpeg_rockchip_ref.is_some() || ffmpeg_rockchip_commit.is_some() {
                sources.push(SourcePin::commit(
                    "ffmpeg-rockchip",
                    ffmpeg_rockchip_ref.as_deref(),
                    ffmpeg_rockchip_commit.as_deref(),
                ));
            }
        }
        for row in &prov.apps {
            let AppSourceProvenance {
                name,
                reference,
                commit,
                patch_series,
                patches_commit,
                packaging_ref,
                packaging_commit,
                sdk_version,
                nuget_manifest,
                nuget_manifest_sha256,
            } = row;
            sources.push(SourcePin::commit(
                format!("app:{name}"),
                Some(reference),
                Some(commit),
            ));
            if patches_commit.is_some() {
                patches.push(PatchAxis {
                    axis: format!("app:{name}"),
                    series: patch_series.clone(),
                    source: None,
                    reference: None,
                    commit: patches_commit.clone(),
                });
            }
            for (input, reference, commit) in [
                ("packaging", packaging_ref, packaging_commit),
                ("sdk", sdk_version, &None),
                ("nuget", nuget_manifest, nuget_manifest_sha256),
            ] {
                if reference.is_some() || commit.is_some() {
                    sources.push(SourcePin::commit(
                        app_axis(name, input),
                        reference.as_deref(),
                        commit.as_deref(),
                    ));
                }
            }
        }
        Side {
            label: label.into(),
            kernel: Some(KernelFacts {
                id: kernel_id.clone(),
                flavor: Some(kernel_flavor.clone()),
                source: None,
                reference: kernel_ref.clone(),
                commit: kernel_commit.clone(),
                revision: None,
                config_sha256: None,
                package: kernel_package.clone(),
            }),
            patches,
            sources,
            blobs: Some(
                prov.blobs
                    .as_ref()
                    .map(|b| BlobFacts {
                        atf: b.atf.clone(),
                        tpl: b.tpl.clone(),
                        bl32: b.bl32.clone(),
                    })
                    .unwrap_or_default(),
            ),
            gpu_firmware: Some(
                prov.gpu_firmware
                    .as_ref()
                    .map(|g| g.files.clone())
                    .unwrap_or_default(),
            ),
            extra_debs: Some(prov.extra_debs.clone()),
            rootfs: Some(RootfsFacts {
                distro: prov.image.distro.clone(),
                suite: prov.rootfs.suite.clone(),
                source_date_epoch: prov.rootfs.source_date_epoch,
                manifest_sha256: Some(prov.rootfs.manifest_sha256.clone()),
                snapshot: None,
            }),
            packages: None,
            kconfig: None,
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
            files: None,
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
                package: match &i.kernel {
                    crate::ResolvedKernel::Distro(d) => Some(d.package.clone()),
                    crate::ResolvedKernel::Compiled(_) => None,
                },
                ..KernelFacts::default()
            }),
            ..Side::default()
        }
    }

    /// Fold `other`'s facts into this side wherever this one has none.
    ///
    /// For the caller that has both documents for one build. The lock supplies the
    /// clone URLs, the package revisions and the configuration digests. The manifest
    /// supplies the flavor and the builder. Taking this side's value
    /// wherever it has one makes the merge order the caller's declaration of which
    /// document it trusts.
    pub fn merge(mut self, other: Side) -> Self {
        self.kernel = match (self.kernel, other.kernel) {
            (Some(a), Some(b)) => Some(KernelFacts {
                id: a.id,
                flavor: a.flavor.or(b.flavor),
                source: a.source.or(b.source),
                reference: a.reference.or(b.reference),
                commit: a.commit.or(b.commit),
                revision: a.revision.or(b.revision),
                config_sha256: a.config_sha256.or(b.config_sha256),
                package: a.package.or(b.package),
            }),
            (a, b) => a.or(b),
        };
        for axis in other.patches {
            match self.patches.iter_mut().find(|p| p.axis == axis.axis) {
                Some(own) => {
                    own.source = own.source.take().or(axis.source);
                    own.reference = own.reference.take().or(axis.reference);
                    own.commit = own.commit.take().or(axis.commit);
                }
                None => self.patches.push(axis),
            }
        }
        for pin in other.sources {
            match self.sources.iter_mut().find(|s| s.axis == pin.axis) {
                Some(own) => {
                    own.source = own.source.take().or(pin.source);
                    own.reference = own.reference.take().or(pin.reference);
                    own.commit = own.commit.take().or(pin.commit);
                    own.revision = own.revision.take().or(pin.revision);
                    own.digest = own.digest.take().or(pin.digest);
                }
                None => self.sources.push(pin),
            }
        }
        self.rootfs = match (self.rootfs, other.rootfs) {
            (Some(a), Some(b)) => Some(RootfsFacts {
                manifest_sha256: a.manifest_sha256.or(b.manifest_sha256),
                snapshot: a.snapshot.or(b.snapshot),
                ..a
            }),
            (a, b) => a.or(b),
        };
        self.blobs = self.blobs.or(other.blobs);
        self.gpu_firmware = self.gpu_firmware.or(other.gpu_firmware);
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
    /// none". A lock records no kernel flavor, and a provenance manifest no package
    /// revision. Where one side alone states the value, there is no change to report, and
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

    /// Whether the two sides were compared at all.
    pub fn is_compared(&self) -> bool {
        matches!(self, Section::Compared { .. })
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
    /// Patch series membership and pins.
    pub patches: Section<Vec<PatchAxisChange>>,
    /// Every other pinned source tree.
    pub sources: Section<Vec<SourceChange>>,
    /// rkbin blob pins.
    pub blobs: Section<Vec<Change>>,
    /// GPU firmware file pins, matched by file name.
    pub gpu_firmware: Section<Vec<Change>>,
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
        self.added.is_empty()
            && self.removed.is_empty()
            && self.changed.is_empty()
            && self.rebuilt.is_empty()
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

/// How two kernels differ: the pin, and the configuration requested of it.
///
/// No `Default`: [`kconfig`](Self::kconfig) has no default that is not a claim, since
/// "compared, and identical" is evidence and an unbuilt value has none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KernelChanges {
    /// The kernel definition id, when the build points name different kernels.
    pub id: Option<Change>,
    /// How the kernel is obtained.
    pub flavor: Option<Change>,
    /// The clone URL the commit was pinned from. A change here reinterprets the
    /// commit below in a different repository, which is why it is its own line.
    pub source: Option<Change>,
    /// The pinned ref.
    pub reference: Option<Change>,
    /// The exact commit.
    pub commit: Option<Change>,
    /// The package revision, which is part of the kernel's release and package names.
    pub revision: Option<Change>,
    /// The digest over the kernel's configuration inputs. It moves without a symbol
    /// moving when a comment in a fragment does.
    pub config_sha256: Option<Change>,
    /// The package a distro-package kernel installs.
    pub package: Option<Change>,
    /// Symbols whose requested value differs between the two fragment sets. It is a
    /// section of its own, because a side can contain a kernel pin and no fragment set
    /// at all. An empty delta then means "nothing compared" rather than "identical
    /// configuration".
    pub kconfig: Section<Vec<SymbolChange>>,
}

impl IsEmpty for KernelChanges {
    fn is_empty(&self) -> bool {
        self.id.is_none()
            && self.flavor.is_none()
            && self.source.is_none()
            && self.reference.is_none()
            && self.commit.is_none()
            && self.revision.is_none()
            && self.config_sha256.is_none()
            && self.package.is_none()
            && self.kconfig.is_quiet()
    }
}

impl IsEmpty for Vec<SymbolChange> {
    fn is_empty(&self) -> bool {
        Vec::is_empty(self)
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

/// How one patch axis differs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PatchAxisChange {
    /// Which axis (`kernel`, `uboot`).
    pub axis: String,
    /// Series the right side applies and the left does not.
    pub series_added: Vec<String>,
    /// Series the left side applies and the right does not.
    pub series_removed: Vec<String>,
    /// Both lists, comma-separated, when the two sides apply the same series in a
    /// different order. The order decides what a patch applies onto.
    pub series_order: Option<Change>,
    /// The patches-repo clone URL.
    pub source: Option<Change>,
    /// The patches-repo ref.
    pub reference: Option<Change>,
    /// The patches-repo commit. A move here is what the per-patch file delta resolves
    /// into a list of files.
    pub commit: Option<Change>,
}

impl IsEmpty for Vec<PatchAxisChange> {
    fn is_empty(&self) -> bool {
        Vec::is_empty(self)
    }
}

/// How one source axis's pin differs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SourceChange {
    /// Axis name.
    pub axis: String,
    /// The clone URL. Compared only where both sides state one.
    pub source: Option<Change>,
    /// The pinned ref.
    pub reference: Option<Change>,
    /// The exact commit.
    pub commit: Option<Change>,
    /// The package revision, which with the ref makes up the `u-boot` package's
    /// version. Compared only where both sides state one.
    pub revision: Option<Change>,
    /// The digest the axis pins beside its commit ([`SourcePin::digest`]). Compared only
    /// where both sides state one.
    pub digest: Option<Change>,
}

impl IsEmpty for Vec<SourceChange> {
    fn is_empty(&self) -> bool {
        Vec::is_empty(self)
    }
}

impl IsEmpty for Vec<Change> {
    fn is_empty(&self) -> bool {
        Vec::is_empty(self)
    }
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

impl IsEmpty for Vec<ExtraDebChange> {
    fn is_empty(&self) -> bool {
        Vec::is_empty(self)
    }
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
        self.distro.is_none()
            && self.suite.is_none()
            && self.source_date_epoch.is_none()
            && self.manifest_sha256.is_none()
            && self.snapshot.is_none()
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
        self.version.is_none()
            && self.commit.is_none()
            && self.dirty.is_none()
            && self.config_commit.is_none()
            && self.config_dirty.is_none()
            && self.ferroday_cage.is_none()
            && self.host_arch.is_none()
            && self.target_arch.is_none()
            && self.cross_compile.is_none()
            && self.archives.is_empty()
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
        packages: compare_packages(left, right),
        kernel: compare_kernel(left, right),
        patches: compare_patches(left, right),
        sources: compare_sources(left, right),
        blobs: compare_blobs(left, right),
        gpu_firmware: compare_gpu_firmware(left, right),
        extra_debs: compare_extra_debs(left, right),
        rootfs: compare_rootfs(left, right),
        builder: compare_builder(left, right),
        files: compare_files(left, right),
    }
}

/// The pre-built debs each side pulls, matched by location.
fn compare_extra_debs(left: &Side, right: &Side) -> Section<Vec<ExtraDebChange>> {
    let (Some(l), Some(r)) = (&left.extra_debs, &right.extra_debs) else {
        return Section::Unavailable {
            why: missing(
                left,
                right,
                left.extra_debs.is_some(),
                right.extra_debs.is_some(),
                "its pre-built debs",
            ),
        };
    };
    if l.is_empty() && r.is_empty() {
        return Section::Unavailable {
            why: "neither side pulls a pre-built deb".to_string(),
        };
    }
    let index = |debs: &[ExtraDeb]| -> BTreeMap<String, (String, String)> {
        debs.iter()
            .map(|d| (deb_location(d), (d.sha256.clone(), deb_targets(d))))
            .collect()
    };
    let (l, r) = (index(l), index(r));
    let mut locations: Vec<&String> = l.keys().chain(r.keys()).collect();
    locations.sort();
    locations.dedup();
    let changes = locations
        .into_iter()
        .filter_map(|loc| {
            let (ld, rd) = (l.get(loc), r.get(loc));
            let change = ExtraDebChange {
                location: loc.clone(),
                sha256: Change::between(
                    ld.map(|(sha, _)| sha.as_str()),
                    rd.map(|(sha, _)| sha.as_str()),
                ),
                // Targets are compared only for a deb both sides pull: on a deb one side
                // lacks, the sha256 row already says it was added or dropped.
                targets: match (ld, rd) {
                    (Some((_, lt)), Some((_, rt))) => Change::between(Some(lt), Some(rt)),
                    _ => None,
                },
            };
            (change.sha256.is_some() || change.targets.is_some()).then_some(change)
        })
        .collect();
    Section::compared(changes)
}

/// The rootfs inputs each side states.
fn compare_rootfs(left: &Side, right: &Side) -> Section<RootfsChanges> {
    let (Some(l), Some(r)) = (&left.rootfs, &right.rootfs) else {
        return Section::Unavailable {
            why: missing(
                left,
                right,
                left.rootfs.is_some(),
                right.rootfs.is_some(),
                "a rootfs pin",
            ),
        };
    };
    let mut gaps = Gaps::new(left, right);
    let changes = RootfsChanges {
        distro: Change::between(Some(&l.distro), Some(&r.distro)),
        suite: Change::between(Some(&l.suite), Some(&r.suite)),
        source_date_epoch: Change::between(
            Some(&l.source_date_epoch.to_string()),
            Some(&r.source_date_epoch.to_string()),
        ),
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
    Section::Compared {
        changes,
        unstated: gaps.finish(),
    }
}

/// The two images' files, when both sides name a file manifest.
fn compare_files(left: &Side, right: &Side) -> Section<crate::files::FilesDiff> {
    match (&left.files, &right.files) {
        (Some(l), Some(r)) => Section::compared(crate::files::compare(l, r)),
        (l, r) => Section::Unavailable {
            why: missing(
                left,
                right,
                l.is_some(),
                r.is_some(),
                "a rootfs file manifest",
            ),
        },
    }
}

impl IsEmpty for crate::files::FilesDiff {
    fn is_empty(&self) -> bool {
        crate::files::FilesDiff::is_empty(self)
    }
}

/// Which side (or sides) is missing a section, in words, for an
/// [`Unavailable`](Section::Unavailable) reason.
fn missing(left: &Side, right: &Side, has_left: bool, has_right: bool, what: &str) -> String {
    match (has_left, has_right) {
        (false, false) => format!("neither side records {what}"),
        (false, true) => format!("{} does not record {what}", left.label),
        (true, false) => format!("{} does not record {what}", right.label),
        (true, true) => unreachable!("both sides have it, so nothing is missing"),
    }
}

fn compare_packages(left: &Side, right: &Side) -> Section<PackageChanges> {
    let (Some(l), Some(r)) = (&left.packages, &right.packages) else {
        return Section::Unavailable {
            why: missing(
                left,
                right,
                left.packages.is_some(),
                right.packages.is_some(),
                "a solved package manifest",
            ),
        };
    };
    // Keyed by name alone, not by (name, architecture): a package that moved from
    // `all` to `arm64` is one package whose build changed, and reporting it as an
    // addition beside a removal would hide that.
    let index = |ps: &[Package]| -> BTreeMap<String, Package> {
        ps.iter().map(|p| (p.name.clone(), p.clone())).collect()
    };
    let (l, r) = (index(l), index(r));
    let as_ref = |p: &Package| PackageRef {
        name: p.name.clone(),
        version: p.version.clone(),
        architecture: p.architecture.clone(),
    };
    let mut changes = PackageChanges::default();
    for (name, pkg) in &r {
        match l.get(name) {
            None => changes.added.push(as_ref(pkg)),
            Some(was) if was.version != pkg.version => changes.changed.push(VersionChange {
                name: name.clone(),
                from: was.version.clone(),
                to: pkg.version.clone(),
            }),
            // Same version, different bytes — which is the case a name-and-version
            // comparison calls identical and a content pin does not.
            Some(was) if was.sha256 != pkg.sha256 => changes.rebuilt.push(as_ref(pkg)),
            Some(_) => {}
        }
    }
    for (name, pkg) in &l {
        if !r.contains_key(name) {
            changes.removed.push(as_ref(pkg));
        }
    }
    Section::compared(changes)
}

fn compare_kernel(left: &Side, right: &Side) -> Section<KernelChanges> {
    let (Some(l), Some(r)) = (&left.kernel, &right.kernel) else {
        return Section::Unavailable {
            why: missing(
                left,
                right,
                left.kernel.is_some(),
                right.kernel.is_some(),
                "a kernel pin",
            ),
        };
    };
    let kconfig = match (&left.kconfig, &right.kconfig) {
        (Some(lc), Some(rc)) => Section::compared(
            kconfig::diff(lc.config(), rc.config())
                .into_iter()
                .map(|d| SymbolChange {
                    from: d.left.to_string(),
                    to: d.right.to_string(),
                    from_fragment: lc.origin(&d.symbol).map(str::to_string),
                    to_fragment: rc.origin(&d.symbol).map(str::to_string),
                    symbol: d.symbol,
                })
                .collect(),
        ),
        _ => Section::Unavailable {
            why: missing(
                left,
                right,
                left.kconfig.is_some(),
                right.kconfig.is_some(),
                "a kernel fragment set (a distro-package kernel merges none, and a \
                 fragment set is resolved from the config tree rather than named by \
                 any document a build writes)",
            ),
        },
    };
    let mut gaps = Gaps::new(left, right);
    let changes = KernelChanges {
        id: Change::between(Some(&l.id), Some(&r.id)),
        flavor: gaps.compare("flavor", l.flavor.as_deref(), r.flavor.as_deref()),
        source: gaps.compare("clone URL", l.source.as_deref(), r.source.as_deref()),
        reference: Change::between(l.reference.as_deref(), r.reference.as_deref()),
        commit: Change::between(l.commit.as_deref(), r.commit.as_deref()),
        revision: gaps.compare(
            "package revision",
            l.revision.as_deref(),
            r.revision.as_deref(),
        ),
        config_sha256: gaps.compare(
            "configuration digest",
            l.config_sha256.as_deref(),
            r.config_sha256.as_deref(),
        ),
        package: Change::between(l.package.as_deref(), r.package.as_deref()),
        kconfig,
    };
    Section::Compared {
        changes,
        unstated: gaps.finish(),
    }
}

fn compare_patches(left: &Side, right: &Side) -> Section<Vec<PatchAxisChange>> {
    if left.patches.is_empty() && right.patches.is_empty() {
        return Section::Unavailable {
            why: "neither side applies a patch series".to_string(),
        };
    }
    let find = |side: &[PatchAxis], axis: &str| side.iter().find(|p| p.axis == axis).cloned();
    let mut axes: Vec<String> = left
        .patches
        .iter()
        .chain(&right.patches)
        .map(|p| p.axis.clone())
        .collect();
    axes.sort();
    axes.dedup();
    let mut gaps = Gaps::new(left, right);
    let changes = axes
        .into_iter()
        .filter_map(|axis| {
            let (l, r) = (find(&left.patches, &axis), find(&right.patches, &axis));
            // An axis one side does not have is the empty series at no commit, so a
            // build that gained or dropped one reports its whole series list.
            let ls = l.as_ref().map(|p| p.series.as_slice()).unwrap_or(&[]);
            let rs = r.as_ref().map(|p| p.series.as_slice()).unwrap_or(&[]);
            let series_added: Vec<String> =
                rs.iter().filter(|s| !ls.contains(s)).cloned().collect();
            let series_removed: Vec<String> =
                ls.iter().filter(|s| !rs.contains(s)).cloned().collect();
            let same_set = series_added.is_empty() && series_removed.is_empty();
            // An axis only one side pins really was gained or dropped, URL, ref and all.
            // On an axis both pin, a provenance manifest leaves an app's unstated.
            let mut value = |field, get: fn(&PatchAxis) -> Option<&str>| match (&l, &r) {
                (Some(lp), Some(rp)) => gaps.compare(field, get(lp), get(rp)),
                _ => Change::between(l.as_ref().and_then(get), r.as_ref().and_then(get)),
            };
            let change = PatchAxisChange {
                series_order: same_set
                    .then(|| Change::between(Some(&ls.join(", ")), Some(&rs.join(", "))))
                    .flatten(),
                series_added,
                series_removed,
                source: value("clone URL", |p| p.source.as_deref()),
                reference: value("ref", |p| p.reference.as_deref()),
                commit: Change::between(
                    l.as_ref().and_then(|p| p.commit.as_deref()),
                    r.as_ref().and_then(|p| p.commit.as_deref()),
                ),
                axis,
            };
            let quiet = change.series_added.is_empty()
                && change.series_removed.is_empty()
                && change.series_order.is_none()
                && change.source.is_none()
                && change.reference.is_none()
                && change.commit.is_none();
            (!quiet).then_some(change)
        })
        .collect();
    Section::Compared {
        changes,
        unstated: gaps.finish(),
    }
}

fn compare_sources(left: &Side, right: &Side) -> Section<Vec<SourceChange>> {
    if left.sources.is_empty() && right.sources.is_empty() {
        return Section::Unavailable {
            why: "neither side pins a source outside the kernel".to_string(),
        };
    }
    let mut axes: Vec<String> = left
        .sources
        .iter()
        .chain(&right.sources)
        .map(|s| s.axis.clone())
        .collect();
    axes.sort();
    axes.dedup();
    fn find<'a>(side: &'a [SourcePin], axis: &str) -> Option<&'a SourcePin> {
        side.iter().find(|s| s.axis == axis)
    }
    let mut gaps = Gaps::new(left, right);
    let changes = axes
        .into_iter()
        .filter_map(|axis| {
            let (l, r) = (find(&left.sources, &axis), find(&right.sources, &axis));
            // The three values a document can leave unstated are compared on an axis both
            // sides pin. An axis one side lacks is reported whole by its ref and commit.
            let mut value = |field, get: fn(&SourcePin) -> Option<&str>| match (l, r) {
                (Some(ls), Some(rs)) => gaps.compare(field, get(ls), get(rs)),
                _ => None,
            };
            let change = SourceChange {
                source: value("clone URL", |s| s.source.as_deref()),
                revision: value("package revision", |s| s.revision.as_deref()),
                digest: value("digest", |s| s.digest.as_deref()),
                reference: Change::between(
                    l.and_then(|s| s.reference.as_deref()),
                    r.and_then(|s| s.reference.as_deref()),
                ),
                commit: Change::between(
                    l.and_then(|s| s.commit.as_deref()),
                    r.and_then(|s| s.commit.as_deref()),
                ),
                axis,
            };
            let quiet = change.source.is_none()
                && change.reference.is_none()
                && change.commit.is_none()
                && change.revision.is_none()
                && change.digest.is_none();
            (!quiet).then_some(change)
        })
        .collect();
    Section::Compared {
        changes,
        unstated: gaps.finish(),
    }
}

fn compare_blobs(left: &Side, right: &Side) -> Section<Vec<Change>> {
    let (Some(l), Some(r)) = (&left.blobs, &right.blobs) else {
        return Section::Unavailable {
            why: missing(
                left,
                right,
                left.blobs.is_some(),
                right.blobs.is_some(),
                "rkbin blob pins",
            ),
        };
    };
    if *l == BlobFacts::default() && *r == BlobFacts::default() {
        return Section::Unavailable {
            why: "neither side uses an rkbin blob".to_string(),
        };
    }
    Section::compared(
        [
            Change::between(l.atf.as_deref(), r.atf.as_deref()),
            Change::between(l.tpl.as_deref(), r.tpl.as_deref()),
            Change::between(l.bl32.as_deref(), r.bl32.as_deref()),
        ]
        .into_iter()
        .flatten()
        .collect(),
    )
}

/// The GPU firmware each side pins, matched by file name: a file whose hash moved is
/// one change, and a file only one side names is a change with a `None` for the other.
/// Listed in the left side's order, then the right side's additions in its order.
fn compare_gpu_firmware(left: &Side, right: &Side) -> Section<Vec<Change>> {
    let (Some(l), Some(r)) = (&left.gpu_firmware, &right.gpu_firmware) else {
        return Section::Unavailable {
            why: missing(
                left,
                right,
                left.gpu_firmware.is_some(),
                right.gpu_firmware.is_some(),
                "GPU firmware pins",
            ),
        };
    };
    if l.is_empty() && r.is_empty() {
        return Section::Unavailable {
            why: "neither side uses GPU firmware".to_string(),
        };
    }
    // A pin is `<file>@sha256:<hex>`; one without the separator is all name, so it
    // still matches itself on the other side.
    fn file(pin: &str) -> &str {
        pin.rsplit_once("@sha256:").map_or(pin, |(f, _)| f)
    }
    fn find<'a>(pins: &'a [String], name: &str) -> Option<&'a str> {
        pins.iter().map(String::as_str).find(|p| file(p) == name)
    }
    let mut names: Vec<&str> = l.iter().map(|p| file(p)).collect();
    for name in r.iter().map(|p| file(p)) {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    Section::compared(
        names
            .into_iter()
            .filter_map(|name| Change::between(find(l, name), find(r, name)))
            .collect(),
    )
}

fn compare_builder(left: &Side, right: &Side) -> Section<BuilderChanges> {
    let (Some(l), Some(r)) = (&left.builder, &right.builder) else {
        return Section::Unavailable {
            why: missing(
                left,
                right,
                left.builder.is_some(),
                right.builder.is_some(),
                "a provenance manifest, which is where the builder and archive state \
                 are recorded",
            ),
        };
    };
    let mut repos: Vec<&ArchiveKey> = l.archives.keys().chain(r.archives.keys()).collect();
    repos.sort();
    repos.dedup();
    Section::compared(BuilderChanges {
        version: Change::between(Some(&l.version), Some(&r.version)),
        commit: Change::between(l.commit.as_deref(), r.commit.as_deref()),
        dirty: Change::between(Some(bool_str(l.dirty)), Some(bool_str(r.dirty))),
        config_commit: Change::between(l.config_commit.as_deref(), r.config_commit.as_deref()),
        config_dirty: Change::between(
            Some(bool_str(l.config_dirty)),
            Some(bool_str(r.config_dirty)),
        ),
        ferroday_cage: Change::between(Some(&l.ferroday_cage), Some(&r.ferroday_cage)),
        host_arch: Change::between(Some(&l.host_arch), Some(&r.host_arch)),
        target_arch: Change::between(Some(&l.target_arch), Some(&r.target_arch)),
        cross_compile: Change::between(Some(&l.cross_compile), Some(&r.cross_compile)),
        archives: repos
            .into_iter()
            .filter_map(|repo| {
                Change::between(
                    l.archives.get(repo).map(String::as_str),
                    r.archives.get(repo).map(String::as_str),
                )
                .map(|release_sha256| ArchiveChange {
                    mirror: repo.mirror.clone(),
                    suite: repo.suite.clone(),
                    release_sha256,
                })
            })
            .collect(),
    })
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

    /// A [`UserspacePin`] from a name and a [`GitPin`]-shaped fixture — the two now
    /// travel as one value.
    fn named_pin(name: &str, p: crate::lock::GitPin) -> crate::lock::UserspacePin {
        crate::lock::UserspacePin {
            name: name.into(),
            source: p.source,
            reference: p.reference,
            commit: p.commit,
            revision: 1,
            inputs_sha256: "0".repeat(64),
        }
    }
    use super::*;
    use crate::lock::*;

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
            }),
            patches: Some(PatchesPin {
                series: vec!["rk3588-fixes".into(), "media-accel".into()],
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
            }),
            uboot_patches: None,
            tfa: None,
            userspace: vec![
                named_pin("mpp", git("mainline-cma-fix", "d")),
                named_pin("librga", git("master", "e")),
            ],
            ffmpeg: Some(FfmpegPins {
                revision: 1,
                inputs_sha256: "0".repeat(64),
                base: git("v4l2-request-n8.1", "f"),
                rockchip: None,
            }),
            rootfs: Some(RootfsPin {
                distro: "debian".into(),
                suite: "forky".into(),
                manifest: "m.pkgs.lock".into(),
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
            kmods: vec![],
            apps: vec![],
            extra_debs: vec![],
            gpu_firmware: None,
            snapshot: None,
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
        let Section::Compared { changes, .. } = compare_packages(&left, &right) else {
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
        assert_eq!(
            changes.reference,
            Some(Change {
                from: Some("v7.1.5".into()),
                to: Some("v7.1.6".into())
            })
        );
        assert!(changes.commit.is_some());
        // The pin moved within the same repository, so the source line stays silent.
        assert!(changes.source.is_none());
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
    fn patch_series_membership_and_the_pin_move_together() {
        let left = Side::from_lock("old", &base_lock());
        let mut newer = base_lock();
        let p = newer.patches.as_mut().unwrap();
        p.series = vec!["rk3588-fixes".into(), "rocket".into()];
        p.reference = "v1.3.0".into();
        p.commit = "7".repeat(40);
        // A u-boot series where there was none: an axis that appeared.
        newer.uboot_patches = Some(PatchesPin {
            series: vec!["rk3588-uboot".into()],
            source: "https://example.invalid/patches.git".into(),
            reference: "v1.3.0".into(),
            commit: "7".repeat(40),
        });
        let right = Side::from_lock("new", &newer);

        let Section::Compared { changes, .. } = compare(&left, &right).patches else {
            panic!("both sides apply series");
        };
        assert_eq!(changes.len(), 2);
        let kernel = changes.iter().find(|c| c.axis == "kernel").unwrap();
        assert_eq!(kernel.series_added, vec!["rocket"]);
        assert_eq!(kernel.series_removed, vec!["media-accel"]);
        assert_eq!(
            kernel.reference,
            Some(Change {
                from: Some("v1.2.0".into()),
                to: Some("v1.3.0".into())
            })
        );

        // The axis that appeared reports its whole series list as added, and its ref
        // as arriving from nothing.
        let uboot = changes.iter().find(|c| c.axis == "uboot").unwrap();
        assert_eq!(uboot.series_added, vec!["rk3588-uboot"]);
        assert!(uboot.series_removed.is_empty());
        assert_eq!(
            uboot.reference,
            Some(Change {
                from: None,
                to: Some("v1.3.0".into())
            })
        );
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
            changes.iter().map(|c| c.axis.as_str()).collect::<Vec<_>>(),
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

    /// The u-boot package's revision is a lock's, so two locks compare it on the u-boot
    /// axis, and a re-pin that moved only a blob reads as a revision move there. A side
    /// that does not state it, a provenance manifest's, reports no change, and a merge
    /// takes it from the lock.
    #[test]
    fn the_uboot_revision_is_compared_where_both_sides_state_it() {
        let old_lock = Side::from_lock("old.lock", &base_lock());
        let mut repinned = base_lock();
        repinned.uboot.as_mut().unwrap().revision = 2;
        let Section::Compared { changes, .. } =
            compare(&old_lock, &Side::from_lock("new.lock", &repinned)).sources
        else {
            panic!("both sides pin sources");
        };
        assert_eq!(changes.len(), 1, "{changes:?}");
        assert_eq!(changes[0].axis, "uboot");
        assert_eq!((&changes[0].reference, &changes[0].commit), (&None, &None));
        assert_eq!(
            changes[0].revision,
            Some(Change {
                from: Some("1".into()),
                to: Some("2".into()),
            })
        );

        let mut unstated = Side::from_lock("forky.provenance.toml", &repinned);
        for pin in &mut unstated.sources {
            pin.revision = None;
        }
        assert!(compare(&old_lock, &unstated).sources.is_quiet());
        let merged = unstated.merge(Side::from_lock("new.lock", &repinned));
        let uboot = merged.sources.iter().find(|s| s.axis == "uboot").unwrap();
        assert_eq!(uboot.revision.as_deref(), Some("2"));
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
        let axes: Vec<&str> = changes.iter().map(|c| c.axis.as_str()).collect();
        assert_eq!(axes, ["ffmpeg-base", "mpp"], "{changes:?}");
        for change in &changes {
            assert_eq!((&change.reference, &change.commit), (&None, &None));
            assert_eq!(change.revision.as_ref().unwrap().to.as_deref(), Some("2"));
            assert!(change.digest.is_some());
        }
    }

    /// An app's build pins more than its tree, and each input is its own axis: a new
    /// SDK and the NuGet set it re-resolved read as two changes while the app's commit
    /// stays put. Its patches are a patch axis of their own, apart from the kernel's.
    #[test]
    fn each_input_of_an_app_build_is_its_own_axis() {
        let app = |sdk: &str, nuget: char| crate::lock::AppPin {
            name: "jellyfin".into(),
            source: "https://example.invalid/jellyfin.git".into(),
            reference: "v12.1".into(),
            commit: "1".repeat(40),
            revision: 1,
            inputs_sha256: "0".repeat(64),
            patches: Some(crate::lock::PatchesPin {
                series: vec!["jellyfin".into()],
                source: "https://example.invalid/patches.git".into(),
                reference: "main".into(),
                commit: "2".repeat(40),
            }),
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
        assert!(left.patches.iter().any(|p| p.axis == "app:jellyfin"));

        let Section::Compared { changes, .. } = compare(&left, &right).sources else {
            panic!("both sides pin sources");
        };
        assert_eq!(
            changes.iter().map(|c| c.axis.as_str()).collect::<Vec<_>>(),
            vec!["app:jellyfin:nuget", "app:jellyfin:sdk"]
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
        assert!(changes[0].from.as_ref().unwrap().contains("ddr.bin"));
        assert!(changes[0].to.as_ref().unwrap().ends_with(&"3".repeat(64)));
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
                .map(|c| (file(&c.from), file(&c.to)))
                .collect::<Vec<_>>(),
            [
                (Some("start.elf".into()), Some("start.elf".into())),
                (Some("fixup.dat".into()), None),
                (None, Some("start_cd.elf".into())),
            ]
        );
        assert!(changes[0].to.as_ref().unwrap().ends_with(&"4".repeat(64)));

        let Section::Compared { changes, .. } = &report.sources else {
            panic!("both sides pin sources");
        };
        let axis = changes.iter().find(|c| c.axis == "gpu-firmware").unwrap();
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
        assert_eq!(changes[0].from, None);
        assert!(changes[0].to.as_ref().unwrap().starts_with("start.elf@"));
        let Section::Compared { changes, .. } = &report.blobs else {
            panic!("both locks state their rkbin blobs");
        };
        assert_eq!(changes.len(), 2, "{changes:?}");
        assert!(changes.iter().all(|c| c.to.is_none()), "{changes:?}");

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
                why: "bare does not record GPU firmware pins".into()
            }
        );
    }

    /// A provenance manifest records the GPU firmware as fully as the lock it was built
    /// from, so the image and its lock compare equal on it, and a merge keeps the pins.
    #[test]
    fn a_provenance_side_states_the_gpu_firmware_its_lock_pins() {
        let lock = rpi_lock(&[("bootcode.bin", '1'), ("start.elf", '2')]);
        let pin = lock.gpu_firmware.clone().unwrap();
        let mut prov = crate::provenance::tests::sample_manifest();
        prov.blobs = None;
        prov.gpu_firmware = Some(crate::provenance::GpuFirmwareProvenance {
            source: pin.source,
            reference: pin.reference,
            commit: pin.commit,
            files: pin.files.clone(),
        });
        let image = Side::from_provenance("rpi.provenance.toml", &prov);
        assert_eq!(image.gpu_firmware.as_deref(), Some(pin.files.as_slice()));
        let axis = image
            .sources
            .iter()
            .find(|s| s.axis == "gpu-firmware")
            .expect("the firmware release is a source axis");
        assert_eq!(axis.reference.as_deref(), Some("1.20260915"));

        let locked = Side::from_lock("rpi.lock", &lock);
        let report = compare(&locked, &image);
        assert_eq!(report.gpu_firmware, Section::compared(vec![]));
        let Section::Compared { changes, .. } = &report.sources else {
            panic!("both sides pin sources");
        };
        assert!(
            !changes.iter().any(|c| c.axis == "gpu-firmware"),
            "{changes:?}"
        );
        let merged = Side {
            label: "rpi".into(),
            ..Side::default()
        }
        .merge(image);
        assert_eq!(merged.gpu_firmware.as_deref(), Some(pin.files.as_slice()));
    }

    /// Merging the two documents for one build gives a side that has everything
    /// either of them has — the lock's clone URLs and patches ref, the manifest's
    /// flavor and builder.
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
        assert_eq!(kernel.reference.as_deref(), Some("v7.1.5"));
        assert_eq!(kernel.flavor.as_deref(), Some("mainline"));
        assert!(kernel.source.is_some());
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
            changes.revision,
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
        use crate::provenance::tests::{full_lock, manifest_of};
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
        assert_eq!(
            silent(&report.kernel),
            [
                ("forky.lock", vec!["flavor"]),
                (
                    manifest,
                    vec!["clone URL", "package revision", "configuration digest"]
                ),
            ]
        );
        assert_eq!(
            silent(&report.patches),
            [(manifest, vec!["clone URL", "ref"])]
        );
        assert_eq!(
            silent(&report.sources),
            [(manifest, vec!["clone URL", "package revision", "digest"])]
        );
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
        let base = crate::provenance::tests::full_lock();
        type Edit = fn(&mut Lock);
        let edits: [(&str, Edit); 14] = [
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
                l.uboot_patches.as_mut().unwrap().series.reverse()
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

    /// A patch axis one side alone pins was gained, and reports its ref as arriving from
    /// nothing.
    #[test]
    fn a_gained_patch_axis_reports_its_ref() {
        let lock = base_lock();
        let mut gained = lock.clone();
        gained.uboot_patches = Some(PatchesPin {
            series: vec!["uboot-fixes".into()],
            source: "https://example.invalid/patches.git".into(),
            reference: "v1.2.0".into(),
            commit: "b".repeat(40),
        });
        let Section::Compared { changes, unstated } = compare(
            &Side::from_lock("forky.lock", &lock),
            &Side::from_lock("new.lock", &gained),
        )
        .patches
        else {
            panic!("both sides pin patch axes");
        };
        let uboot = changes.iter().find(|c| c.axis == "uboot").unwrap();
        assert_eq!(
            uboot.reference.as_ref().unwrap().to.as_deref(),
            Some("v1.2.0")
        );
        assert_eq!(uboot.reference.as_ref().unwrap().from, None);
        assert_eq!(unstated, []);
    }

    /// One mirror serves a release and its `-updates` pocket under one URL. Each has a
    /// release state of its own, and either one moving is a change.
    #[test]
    fn two_suites_of_one_mirror_are_two_archives() {
        let mut prov = crate::provenance::tests::sample_manifest();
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
