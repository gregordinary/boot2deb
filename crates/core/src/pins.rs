//! The pins of a build as one list of rows, whichever document they are read from.
//!
//! A [`Lock`](crate::lock::Lock) spreads its pins over a table per part of the build,
//! which is the shape a person reads and a build stage uses. Everything that asks the same
//! question of every pin reads them as rows instead:
//! [`Lock::source_pins`](crate::lock::Lock::source_pins) for the trees and
//! [`Lock::blob_pins`](crate::lock::Lock::blob_pins) for the prebuilt files. A provenance
//! manifest records the same rows.
//!
//! [`PinKind::label`] is the one spelling of an axis. Every command that prints one, and
//! every document that records one, uses it, so a line of one can be found in another. An
//! SBOM is read by other programs, and has the [`component`](PinKind::component) names.
//!
//! Pure.

use crate::lock::{
    AppPin, AppliedSeries, BlobsPin, DotnetPins, FfmpegPins, GitPin, GpuFirmwarePin, KernelPin,
    NugetPin, PackagePin, UbootPin,
};
use crate::model::DotnetSdk;
use crate::series::Scope;
use serde::{Deserialize, Serialize};
use std::fmt;

/// What a pinned source is to the build. It is the key that matches a pin in one document
/// with the same pin in another.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(into = "String", from = "String")]
pub enum PinKind {
    /// The kernel tree.
    Kernel,
    /// The repository every patch series is read from.
    Patches,
    /// The u-boot tree.
    Uboot,
    /// The Trusted Firmware-A tree a BL31 is built from.
    Tfa,
    /// The rkbin repository the boot chain's blobs are fetched from.
    Rkbin,
    /// The repository a Raspberry Pi's GPU firmware is fetched from.
    GpuFirmware,
    /// A media userspace tree, by name.
    Userspace(String),
    /// The FFmpeg tree the build compiles.
    FfmpegBase,
    /// The tree FFmpeg's Rockchip patches were derived from. The build does not fetch it.
    FfmpegRockchip,
    /// An out-of-tree kernel module, by name.
    Kmod(String),
    /// An application's own tree, by name.
    App(String),
    /// The tree whose `debian/` builds an application's package.
    AppPackaging(String),
    /// The .NET SDK an application is built with, pinned by version and tarball hashes.
    AppSdk(String),
    /// The NuGet packages an application restores, pinned as a file beside the lock.
    AppNuget(String),
}

impl PinKind {
    /// The axis as every command prints it and every document records it.
    ///
    /// A media userspace tree is its bare name (`mpp`). A module is `kmod:<name>` and an
    /// application `app:<name>`, with the application's other inputs under it
    /// (`app:<name>:sdk`).
    pub fn label(&self) -> String {
        match self {
            PinKind::Kernel => "kernel".into(),
            PinKind::Patches => "patches".into(),
            PinKind::Uboot => "u-boot".into(),
            PinKind::Tfa => "tf-a".into(),
            PinKind::Rkbin => "rkbin".into(),
            PinKind::GpuFirmware => "gpu-firmware".into(),
            PinKind::Userspace(name) => name.clone(),
            PinKind::FfmpegBase => "ffmpeg-base".into(),
            PinKind::FfmpegRockchip => "ffmpeg-rockchip".into(),
            PinKind::Kmod(name) => format!("kmod:{name}"),
            PinKind::App(name) => format!("app:{name}"),
            PinKind::AppPackaging(name) => format!("app:{name}:packaging"),
            PinKind::AppSdk(name) => format!("app:{name}:sdk"),
            PinKind::AppNuget(name) => format!("app:{name}:nuget"),
        }
    }

    /// The kind a [`label`](Self::label) states. A label of no other form is a media
    /// userspace tree's name.
    pub fn parse(label: &str) -> Self {
        if let Some(name) = label.strip_prefix("kmod:") {
            return PinKind::Kmod(name.into());
        }
        if let Some(app) = label.strip_prefix("app:") {
            return match app.rsplit_once(':') {
                Some((name, "packaging")) => PinKind::AppPackaging(name.into()),
                Some((name, "sdk")) => PinKind::AppSdk(name.into()),
                Some((name, "nuget")) => PinKind::AppNuget(name.into()),
                _ => PinKind::App(app.into()),
            };
        }
        match label {
            "kernel" => PinKind::Kernel,
            "patches" => PinKind::Patches,
            "u-boot" => PinKind::Uboot,
            "tf-a" => PinKind::Tfa,
            "rkbin" => PinKind::Rkbin,
            "gpu-firmware" => PinKind::GpuFirmware,
            "ffmpeg-base" => PinKind::FfmpegBase,
            "ffmpeg-rockchip" => PinKind::FfmpegRockchip,
            name => PinKind::Userspace(name.into()),
        }
    }

    /// What the source is called outside this builder, which is its component name in an
    /// SBOM and the name in its purl.
    ///
    /// A scanner knows the kernel as `linux`. The builder's own word for the axis would
    /// match nothing there.
    pub fn component(&self) -> String {
        match self {
            PinKind::Kernel => "linux".into(),
            PinKind::Tfa => "trusted-firmware-a".into(),
            PinKind::FfmpegBase => "ffmpeg".into(),
            PinKind::Kmod(name) | PinKind::App(name) => name.clone(),
            PinKind::AppPackaging(name) => format!("{name}-packaging"),
            PinKind::AppSdk(_) => "dotnet-sdk".into(),
            PinKind::AppNuget(name) => format!("{name}-nuget"),
            PinKind::Patches
            | PinKind::Uboot
            | PinKind::Rkbin
            | PinKind::GpuFirmware
            | PinKind::Userspace(_)
            | PinKind::FfmpegRockchip => self.label(),
        }
    }

    /// The scopes of a patch series that patch this source, in the order they are applied.
    /// Empty for a source no series is written against.
    ///
    /// An application has two, since its packaging tree is patched as well and one package
    /// is built from both.
    pub fn patch_scopes(&self) -> &'static [Scope] {
        match self {
            PinKind::Kernel => &[Scope::Kernel],
            PinKind::Uboot => &[Scope::Uboot],
            PinKind::Userspace(_) => &[Scope::Userspace],
            PinKind::FfmpegBase => &[Scope::Ffmpeg],
            PinKind::App(_) => &[Scope::AppPackaging, Scope::App],
            _ => &[],
        }
    }

    /// The source whose version selects this one's patches. It is the kernel for the
    /// userspace trees and FFmpeg, which take the kernel's series, because their patches
    /// follow what the kernel exposes. Every other source is patched by its own version.
    pub fn patched_with(&self) -> &PinKind {
        match self {
            PinKind::Userspace(_) | PinKind::FfmpegBase => &PinKind::Kernel,
            own => own,
        }
    }

    /// Whether a build fetches the pin from a git repository. It does not fetch
    /// [`FfmpegRockchip`](Self::FfmpegRockchip), which records where patches came from,
    /// and an SDK and a NuGet set are not git trees.
    pub fn is_fetched_from_git(&self) -> bool {
        !matches!(
            self,
            PinKind::FfmpegRockchip | PinKind::AppSdk(_) | PinKind::AppNuget(_)
        )
    }
}

impl fmt::Display for PinKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(&self.label())
    }
}

impl From<PinKind> for String {
    fn from(kind: PinKind) -> Self {
        kind.label()
    }
}

impl From<String> for PinKind {
    fn from(label: String) -> Self {
        PinKind::parse(&label)
    }
}

/// One pinned source: what it is to the build, and everything its document records of it.
///
/// A field is `None` or empty where a pin of that kind has no such thing. The same row
/// comes from a lock and from a provenance manifest, so the two compare field by field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourcePin {
    /// What the source is to the build, as its [`label`](PinKind::label).
    #[serde(rename = "axis")]
    pub kind: PinKind,
    /// The clone URL. `None` for an SDK and a NuGet set, which are not git trees.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// What the pin is called upstream (TOML key `ref`): a git ref, an SDK's version, or
    /// the file name of a NuGet set.
    #[serde(rename = "ref")]
    pub reference: String,
    /// The exact commit. `None` where [`source`](Self::source) is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// The Debian revision of the packages built from this source. `None` for a source no
    /// package is versioned by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u32>,
    /// A digest the pin has beside its commit. That is the configuration of a kernel or
    /// u-boot, or the inputs of another package. For a NuGet set it is the sha256 of its
    /// file, and for an SDK each tarball as comma-separated `arch:sha512` pairs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    /// The patch series applied to the tree, and the digest of the patches they select.
    /// `None` for a source that is built as its commit has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patches: Option<AppliedSeries>,
}

impl SourcePin {
    /// A pin that is one commit of one repository and no more.
    fn commit_of(kind: PinKind, source: &str, reference: &str, commit: &str) -> Self {
        SourcePin {
            kind,
            source: Some(source.to_string()),
            reference: reference.to_string(),
            commit: Some(commit.to_string()),
            revision: None,
            digest: None,
            patches: None,
        }
    }

    /// This pin with the `revision` of the packages built from it and the `digest` of what
    /// they are built from.
    fn package(self, revision: u32, digest: &str) -> Self {
        SourcePin {
            revision: Some(revision),
            digest: Some(digest.to_string()),
            ..self
        }
    }

    /// This pin with the `series` its tree is patched with.
    fn patched(self, patches: &Option<AppliedSeries>) -> Self {
        SourcePin {
            patches: patches.clone(),
            ..self
        }
    }

    /// The row of a kernel. The definition's id is not part of it: which kernel a build
    /// uses is a choice, and this is the tree that choice was pinned to.
    pub(crate) fn kernel(pin: &KernelPin) -> Self {
        let KernelPin {
            id: _,
            source,
            reference,
            commit,
            revision,
            config_sha256,
            patches,
        } = pin;
        Self::commit_of(PinKind::Kernel, source, reference, commit)
            .package(*revision, config_sha256)
            .patched(patches)
    }

    /// The row of a u-boot tree.
    pub(crate) fn uboot(pin: &UbootPin) -> Self {
        let UbootPin {
            source,
            reference,
            commit,
            revision,
            config_sha256,
            patches,
        } = pin;
        Self::commit_of(PinKind::Uboot, source, reference, commit)
            .package(*revision, config_sha256)
            .patched(patches)
    }

    /// The row of a plain git pin.
    pub(crate) fn git_pin(kind: PinKind, pin: &GitPin) -> Self {
        let GitPin {
            source,
            reference,
            commit,
        } = pin;
        Self::commit_of(kind, source, reference, commit)
    }

    /// The row of the rkbin commit. The files are [`BlobPin`] rows.
    pub(crate) fn rkbin(pin: &BlobsPin) -> Self {
        let BlobsPin {
            source,
            reference,
            commit,
            atf: _,
            tpl: _,
            bl32: _,
        } = pin;
        Self::commit_of(PinKind::Rkbin, source, reference, commit)
    }

    /// The row of the GPU firmware commit. The files are [`BlobPin`] rows.
    pub(crate) fn gpu_firmware(pin: &GpuFirmwarePin) -> Self {
        let GpuFirmwarePin {
            source,
            reference,
            commit,
            files: _,
        } = pin;
        Self::commit_of(PinKind::GpuFirmware, source, reference, commit)
    }

    /// The rows of FFmpeg: the tree that is compiled, which the packages are versioned by,
    /// then the one its patches came from.
    pub(crate) fn ffmpeg(pin: &FfmpegPins) -> Vec<Self> {
        let FfmpegPins {
            revision,
            inputs_sha256,
            patches,
            base,
            rockchip,
        } = pin;
        let mut rows = vec![Self::git_pin(PinKind::FfmpegBase, base)
            .package(*revision, inputs_sha256)
            .patched(patches)];
        rows.extend(
            rockchip
                .iter()
                .map(|p| Self::git_pin(PinKind::FfmpegRockchip, p)),
        );
        rows
    }

    /// The row of a tree whose packages have a revision. `kind` makes the pin's name into
    /// its axis.
    pub(crate) fn package_pin(kind: fn(String) -> PinKind, pin: &PackagePin) -> Self {
        let PackagePin {
            name,
            source,
            reference,
            commit,
            revision,
            inputs_sha256,
            patches,
        } = pin;
        Self::commit_of(kind(name.clone()), source, reference, commit)
            .package(*revision, inputs_sha256)
            .patched(patches)
    }

    /// The rows of an application: its tree, then each other input it pins.
    pub(crate) fn app(pin: &AppPin) -> Vec<Self> {
        let AppPin {
            name,
            source,
            reference,
            commit,
            revision,
            inputs_sha256,
            patches,
            dotnet,
        } = pin;
        let mut rows = vec![
            Self::commit_of(PinKind::App(name.clone()), source, reference, commit)
                .package(*revision, inputs_sha256)
                .patched(patches),
        ];
        if let Some(DotnetPins {
            packaging,
            sdk,
            nuget,
        }) = dotnet
        {
            rows.push(Self::git_pin(
                PinKind::AppPackaging(name.clone()),
                packaging,
            ));
            rows.push(SourcePin {
                kind: PinKind::AppSdk(name.clone()),
                source: None,
                reference: sdk.version.clone(),
                commit: None,
                revision: None,
                digest: Some(sdk_digest(sdk)),
                patches: None,
            });
            let NugetPin {
                manifest,
                manifest_sha256,
            } = nuget;
            rows.push(SourcePin {
                kind: PinKind::AppNuget(name.clone()),
                source: None,
                reference: manifest.clone(),
                commit: None,
                revision: None,
                digest: Some(manifest_sha256.clone()),
                patches: None,
            });
        }
        rows
    }

    /// The clone URL and commit of a pin that has them, which is every git tree.
    pub fn git(&self) -> Option<(&str, &str)> {
        Some((self.source.as_deref()?, self.commit.as_deref()?))
    }
}

/// An SDK's tarballs as one string: each host architecture's sha512, sorted by
/// architecture, as comma-separated `arch:sha512` pairs.
pub fn sdk_digest(sdk: &DotnetSdk) -> String {
    sdk.sha512
        .iter()
        .map(|(arch, sha512)| format!("{arch}:{sha512}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// What a prebuilt firmware file is to the boot chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BlobRole {
    /// rkbin's BL31.
    Atf,
    /// rkbin's DDR init.
    Tpl,
    /// rkbin's BL32 (OP-TEE).
    Bl32,
    /// A file of a Raspberry Pi's GPU firmware, of which a build has several.
    GpuFirmware,
}

impl BlobRole {
    /// The source the file is fetched from. Its row in the same document has the clone URL
    /// and the commit.
    pub fn fetched_from(self) -> PinKind {
        match self {
            BlobRole::Atf | BlobRole::Tpl | BlobRole::Bl32 => PinKind::Rkbin,
            BlobRole::GpuFirmware => PinKind::GpuFirmware,
        }
    }
}

/// One prebuilt firmware file, pinned by name and content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobPin {
    /// What the file is to the boot chain.
    pub role: BlobRole,
    /// The file's name in the repository it is fetched from.
    pub file: String,
    /// The lowercase-hex sha256 of its bytes.
    pub sha256: String,
}

impl BlobPin {
    /// The row of one pin of a lock, whose shape the lock's parser has checked.
    pub(crate) fn new(role: BlobRole, pin: &str) -> Self {
        let (file, sha256) = crate::lock::split_blob_pin(pin).unwrap_or((pin, ""));
        BlobPin {
            role,
            file: file.to_string(),
            sha256: sha256.to_string(),
        }
    }

    /// The axis as commands print it: `rkbin:<role>`, such as `rkbin:tpl`, or
    /// `gpu-firmware:<file>`.
    pub fn label(&self) -> String {
        match self.role {
            BlobRole::Atf => "rkbin:atf".into(),
            BlobRole::Tpl => "rkbin:tpl".into(),
            BlobRole::Bl32 => "rkbin:bl32".into(),
            BlobRole::GpuFirmware => format!("gpu-firmware:{}", self.file),
        }
    }

    /// The pin as a lock writes it, `<file>@sha256:<hex>`.
    pub fn pin(&self) -> String {
        format!("{}@sha256:{}", self.file, self.sha256)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every kind, each named one with a name. The match makes a new kind fail to compile
    /// here until the list has it.
    fn every_kind() -> Vec<PinKind> {
        let n = || "x-1".to_string();
        let all = vec![
            PinKind::Kernel,
            PinKind::Patches,
            PinKind::Uboot,
            PinKind::Tfa,
            PinKind::Rkbin,
            PinKind::GpuFirmware,
            PinKind::Userspace(n()),
            PinKind::FfmpegBase,
            PinKind::FfmpegRockchip,
            PinKind::Kmod(n()),
            PinKind::App(n()),
            PinKind::AppPackaging(n()),
            PinKind::AppSdk(n()),
            PinKind::AppNuget(n()),
        ];
        for kind in &all {
            match kind {
                PinKind::Kernel
                | PinKind::Patches
                | PinKind::Uboot
                | PinKind::Tfa
                | PinKind::Rkbin
                | PinKind::GpuFirmware
                | PinKind::Userspace(_)
                | PinKind::FfmpegBase
                | PinKind::FfmpegRockchip
                | PinKind::Kmod(_)
                | PinKind::App(_)
                | PinKind::AppPackaging(_)
                | PinKind::AppSdk(_)
                | PinKind::AppNuget(_) => {}
            }
        }
        all
    }

    /// A label is distinct and reads back as its kind, so a row of one document finds its
    /// row in another.
    #[test]
    fn every_label_is_distinct_and_reads_back() {
        let kinds = every_kind();
        let labels: std::collections::BTreeSet<String> = kinds.iter().map(PinKind::label).collect();
        assert_eq!(labels.len(), kinds.len(), "{labels:?}");
        for kind in kinds {
            assert_eq!(PinKind::parse(&kind.label()), kind);
        }
    }

    /// An SBOM's names are the upstream projects', and hold no axis of this builder's.
    #[test]
    fn a_component_has_its_upstream_name() {
        let names: Vec<String> = every_kind().iter().map(PinKind::component).collect();
        assert_eq!(
            names,
            [
                "linux",
                "patches",
                "u-boot",
                "trusted-firmware-a",
                "rkbin",
                "gpu-firmware",
                "x-1",
                "ffmpeg",
                "ffmpeg-rockchip",
                "x-1",
                "x-1",
                "x-1-packaging",
                "dotnet-sdk",
                "x-1-nuget",
            ]
        );
    }

    /// The label pads like any other string, which a table column relies on.
    #[test]
    fn a_kind_pads_to_a_column() {
        assert_eq!(format!("{:<8}|", PinKind::Tfa), "tf-a    |");
    }

    #[test]
    fn a_blob_row_gives_back_the_pin_and_names_its_source() {
        let pin = format!("a@b_v1.2.bin@sha256:{}", "c".repeat(64));
        let atf = BlobPin::new(BlobRole::Atf, &pin);
        assert_eq!(
            (atf.file.as_str(), atf.pin()),
            ("a@b_v1.2.bin", pin.clone())
        );
        assert_eq!(atf.label(), "rkbin:atf");
        assert_eq!(atf.role.fetched_from(), PinKind::Rkbin);
        let gpu = BlobPin::new(BlobRole::GpuFirmware, &pin);
        assert_eq!(gpu.label(), "gpu-firmware:a@b_v1.2.bin");
        assert_eq!(gpu.role.fetched_from(), PinKind::GpuFirmware);
    }
}
