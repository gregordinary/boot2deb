//! Software bill of materials: one internal model of the parts an image has, and
//! two renderers over it.
//!
//! Pure — the caller reads the [provenance manifest](crate::provenance) and the solved
//! [manifest](crate::manifest), and this decides what the document says.
//!
//! Two renderers write the model out:
//!
//! - [`spdx`] — SPDX 2.3, JSON.
//! - [`cyclonedx`] — CycloneDX 1.6, JSON.
//!
//! Both are typed `Serialize` documents rather than hand-built JSON. The shape a
//! validator checks is therefore visible in the source. A missing required field is a
//! compile error rather than a rejected document.
//!
//! Adding a third format is then a renderer over [`Sbom`] rather than a second
//! traversal of the provenance. That is the whole reason for the intermediate model.
//! SPDX and CycloneDX disagree about nearly every field name and agree about the
//! facts.
//!
//! ## What it claims, and what it does not
//!
//! **Licenses are `NOASSERTION`.** boot2deb records no per-package license.
//! Synthesizing one by reading `/usr/share/doc/*/copyright` out of the rootfs would
//! produce a field that looks authoritative and is not. Debian's copyright files are
//! prose. A wrong SPDX license identifier is worse than an honest absence in a
//! document consumers scan for license compliance.
//!
//! Recording real license data is a follow-on with its own accuracy question.
//!
//! **A package URL says who built the package.** A scanner looks a `pkg:deb` URL up in the
//! advisories of the distribution in its namespace. Only a package from the image's own
//! distribution therefore gets that namespace. One this build compiled is
//! `pkg:deb/boot2deb/…`, which is no distribution's. One from a repository a feature adds
//! has the name of that repository. A pre-built `.deb` has a URL and a digest and no
//! package URL, since boot2deb does not know who maintains it.
//!
//! **The document is deterministic.** Its identity — the SPDX `documentNamespace` and
//! the CycloneDX `serialNumber` — is derived from the solved manifest's digest. Two
//! SBOMs of the same package set are therefore byte-identical rather than differing in
//! a random UUID. The one input that is not content-derived is the creation timestamp,
//! which both formats require and which the caller supplies. Pass `SOURCE_DATE_EPOCH`
//! for a reproducible document.

pub mod cyclonedx;
pub mod spdx;

use crate::manifest::Package;
use crate::model::{ExtraDeb, ExtraDebTarget};
use crate::provenance::ProvenanceManifest;
use crate::weight::PlannedWeight;
use std::collections::{BTreeMap, BTreeSet};

/// What a component is, which decides how each renderer types it and how it relates
/// to the image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComponentKind {
    /// The image itself — the document's subject.
    Image,
    /// A binary package installed into the rootfs, from the solved manifest: the
    /// distribution's, a feature's repository's, or one this build compiled.
    DebianPackage,
    /// A pinned source tree the build compiled from. Not *in* the image. The image
    /// was generated from it.
    Source,
    /// A boot blob consumed by the boot chain (rkbin ATF / TPL / BL32, or a Raspberry
    /// Pi's GPU firmware), identified by its sha256 rather than by a version.
    Blob,
    /// A pre-built `.deb` pulled from outside every archive and content-pinned by
    /// sha256. The image contains one that its package set installs. One that only a
    /// compile stage installs is something the image was generated from.
    ExtraDeb,
    /// A NuGet package an app's build restored and shipped inside its deb,
    /// content-pinned by the sha512 of the `.nupkg`.
    NugetPackage,
}

/// How a component relates to the image.
///
/// One relation per component rather than a free relationship graph. Every component
/// this model can hold relates to the image exactly one way. A graph would be a
/// mechanism with a single shape flowing through it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relation {
    /// The image ships these bytes.
    Contains,
    /// The image was built from this, which is not the same as shipping it. A kernel
    /// source tree is compiled into the image, not installed in it.
    GeneratedFrom,
}

/// One part an image has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Component {
    /// Document-local identifier, unique within one [`Sbom`] and always valid as an
    /// SPDX id (`[a-zA-Z0-9.-]+`). Assigned by [`Sbom::from_provenance`] by position
    /// and kind rather than derived from the name, because a package name can contain
    /// characters SPDX ids forbid (`libstdc++6`).
    pub id: String,
    /// Component name as its ecosystem writes it.
    pub name: String,
    /// Version, where the component has one. A blob has none — its identity is its
    /// digest.
    pub version: Option<String>,
    /// What kind of thing it is.
    pub kind: ComponentKind,
    /// Package URL, where one can be stated exactly. Absent for a blob, which has no
    /// package ecosystem.
    pub purl: Option<String>,
    /// Lowercase-hex sha256 of the component's bytes, where the build pinned one.
    pub sha256: Option<String>,
    /// Lowercase-hex sha512 of the component's bytes, where the build pinned that
    /// instead. NuGet pins a package by sha512, and restating it as a sha256 would
    /// be a digest the build never checked.
    pub sha512: Option<String>,
    /// Where the bytes came from: a `git+<url>@<commit>` VCS locator for a source
    /// pin, an HTTPS URL for a fetched `.deb`. Absent where the build records none —
    /// rendered as `NOASSERTION` by SPDX, which requires the field.
    pub download: Option<String>,
    /// One line of human context, where there is something to say that the fields
    /// above do not contain.
    pub description: Option<String>,
    /// How it relates to the image.
    pub relation: Relation,
}

/// An image's bill of materials, format-independent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sbom {
    /// Document name — the image's artifact stem (`turing-rk1-forky`).
    pub name: String,
    /// Creation timestamp, RFC 3339 UTC. Supplied by the caller because this module
    /// reads no clock. Both output formats require it.
    pub created: String,
    /// The builder that produced the image, taken from the provenance manifest. The
    /// tool credited is the one that built the image, not whichever binary rendered
    /// the document.
    pub tool: Tool,
    /// Content-derived document identity: the solved manifest's sha256. The SPDX
    /// namespace and the CycloneDX serial number are both derived from it, which is
    /// what makes two SBOMs of one package set identical.
    pub content_id: String,
    /// The image the document describes.
    pub image: Component,
    /// Everything else, in a stable order: packages, then sources, then blobs, then
    /// extra `.deb`s, then each app's NuGet packages.
    pub components: Vec<Component>,
}

impl Sbom {
    /// Build the model from a published provenance manifest and the solved package
    /// manifest it refers to.
    ///
    /// `name` is the document name — the image's artifact stem. `created` is an
    /// RFC 3339 UTC timestamp ([`crate::datetime::format_rfc3339`]). Pass the value of
    /// `SOURCE_DATE_EPOCH` through it for a reproducible document.
    ///
    /// `packages` must be the manifest whose digest the provenance records, and `plan` and
    /// `nuget` the documents whose digests it records. Nothing here re-checks that,
    /// because the caller reads the files and is the only party that can. A mismatch
    /// would make the document describe one image's packages under another's identity.
    ///
    /// `plan` is the published plan's package rows. It supplies two facts that no other
    /// document does: the source package a binary package was built from, and the
    /// repository it came from. Empty is legitimate, for an image handed over without its
    /// plan. The source attribution is then left out. A package from a repository a
    /// feature adds is then listed as the distribution's, which the caller reports. A
    /// package this build compiled is still recognized, by its digest among the build's
    /// [outputs](ProvenanceManifest::outputs).
    ///
    /// `nuget` is each compiled app's NuGet sidecar, keyed by the app's name: the
    /// packages its build restored, which its deb ships as assemblies. Empty for an
    /// image with no app.
    pub fn from_provenance(
        manifest: &ProvenanceManifest,
        packages: &[Package],
        plan: &[PlannedWeight],
        nuget: &[(String, crate::nuget::NugetManifest)],
        name: &str,
        created: &str,
    ) -> Sbom {
        let mut components = Vec::with_capacity(packages.len() + 8);
        let sources = crate::weight::source_index(plan);
        let origins = Origins::new(manifest, plan);
        for (i, p) in packages.iter().enumerate() {
            let source = sources.get(&p.name);
            let origin = origins.of(p);
            let (kind, namespace, download, about) = match origin {
                Origin::Distribution => (
                    ComponentKind::DebianPackage,
                    Some(manifest.image.distro.as_str()),
                    None,
                    None,
                ),
                Origin::Repository(name) => (
                    ComponentKind::DebianPackage,
                    Some(name),
                    None,
                    Some(format!("from the {name} repository")),
                ),
                Origin::Built => (
                    ComponentKind::DebianPackage,
                    Some(BUILDER_NAMESPACE),
                    None,
                    Some("built by boot2deb".to_string()),
                ),
                Origin::Prebuilt(deb) => (
                    ComponentKind::ExtraDeb,
                    None,
                    deb.url.clone(),
                    Some(PREBUILT.to_string()),
                ),
            };
            // Said in prose as well as in the purl qualifier, because the two reach
            // different readers: a scanner parses the purl, and a person reading a
            // rendered SBOM sees the comment.
            let notes: Vec<String> = about
                .into_iter()
                .chain(source.map(|s| format!("built from source package {s}")))
                .collect();
            components.push(Component {
                id: format!("Package-{i}"),
                name: p.name.clone(),
                version: Some(p.version.clone()),
                kind,
                purl: namespace.map(|namespace| {
                    deb_purl(
                        namespace,
                        &p.name,
                        &p.version,
                        &p.architecture,
                        source.map(String::as_str),
                    )
                }),
                sha256: Some(p.sha256.clone()),
                sha512: None,
                // Only a pre-built deb has a URL of its own on record. For the others the
                // provenance records the repository and not the pool path, so the digest is
                // the locator and no download location is asserted.
                download,
                description: (!notes.is_empty()).then(|| notes.join("; ")),
                relation: Relation::Contains,
            });
        }
        for (i, src) in source_pins(manifest).into_iter().enumerate() {
            components.push(Component {
                id: format!("Source-{i}"),
                name: src.name,
                version: Some(src.reference.clone()),
                kind: ComponentKind::Source,
                purl: Some(generic_purl(&src.purl_name, &src.commit)),
                sha256: None,
                sha512: None,
                download: src.url.map(|url| format!("git+{url}@{}", src.commit)),
                description: Some(format!("pinned at {}", src.commit)),
                relation: Relation::GeneratedFrom,
            });
        }
        // Every blob pin, with the repository it was fetched from and what to call it.
        // The rkbin blobs and the GPU firmware are both a commit of a repository plus
        // each file's hash, so both become the one kind of component.
        let mut blob_pins: Vec<(&String, &str, &str, String)> = Vec::new();
        if let Some(blobs) = &manifest.blobs {
            let pins = [blobs.atf.as_ref(), blobs.tpl.as_ref(), blobs.bl32.as_ref()];
            let about = format!("Rockchip boot blob, fetched from rkbin at {}", blobs.commit);
            for pin in pins.into_iter().flatten() {
                blob_pins.push((pin, &blobs.source, &blobs.commit, about.clone()));
            }
        }
        if let Some(gpu) = &manifest.gpu_firmware {
            let about = format!(
                "Raspberry Pi GPU firmware {}, fetched at {}",
                gpu.reference, gpu.commit
            );
            for pin in &gpu.files {
                blob_pins.push((pin, &gpu.source, &gpu.commit, about.clone()));
            }
        }
        for (i, (pin, source, commit, about)) in blob_pins.into_iter().enumerate() {
            // A blob pin is `"<file>@sha256:<hex>"`; a malformed one would be a
            // hand-edited manifest, and the whole pin is then the name so nothing is
            // silently dropped from the document.
            let (file, digest) = match pin.rsplit_once("@sha256:") {
                Some((file, digest)) => (file, Some(digest.to_string())),
                None => (pin.as_str(), None),
            };
            components.push(Component {
                id: format!("Blob-{i}"),
                name: file.to_string(),
                version: None,
                kind: ComponentKind::Blob,
                purl: None,
                sha256: digest,
                sha512: None,
                download: Some(format!("git+{source}@{commit}")),
                description: Some(about),
                relation: Relation::Contains,
            });
        }
        // A pre-built deb the package set installs is already listed above, under its
        // package name. What is left is one that a compile stage alone was given, and one
        // offered to the image that its package set did not select. The second is in no
        // part of the image, so it is not a component of it.
        let installed: BTreeSet<&str> = packages.iter().map(|p| p.sha256.as_str()).collect();
        let build_only = manifest.extra_debs.iter().filter(|deb| {
            deb.targets.contains(&ExtraDebTarget::Ffmpeg) && !installed.contains(&*deb.sha256)
        });
        for (i, deb) in build_only.enumerate() {
            let location = crate::diff::deb_location(deb);
            components.push(Component {
                id: format!("ExtraDeb-{i}"),
                name: location.rsplit('/').next().unwrap_or(&location).to_string(),
                version: None,
                kind: ComponentKind::ExtraDeb,
                purl: None,
                sha256: Some(deb.sha256.clone()),
                sha512: None,
                download: deb.url.clone(),
                description: Some(format!(
                    "{PREBUILT}, used to compile FFmpeg and not installed in the image"
                )),
                relation: Relation::GeneratedFrom,
            });
        }
        let mut n = 0;
        for (app, set) in nuget {
            for package in &set.packages {
                components.push(Component {
                    id: format!("Nuget-{n}"),
                    name: package.id.clone(),
                    version: Some(package.version.clone()),
                    kind: ComponentKind::NugetPackage,
                    purl: Some(nuget_purl(&package.id, &package.version)),
                    sha256: None,
                    sha512: Some(package.sha512.clone()),
                    download: Some(package.url()),
                    description: Some(format!("restored into {app} for {}", set.runtime)),
                    relation: Relation::Contains,
                });
                n += 1;
            }
        }

        let image = &manifest.image;
        let mut about = format!(
            "{} image for {} ({}, {}, {})",
            image.suite, image.device, image.arch, image.soc, image.boot_method
        );
        if !image.features.is_empty() {
            about.push_str(&format!(" with features {}", image.features.join(", ")));
        }
        Sbom {
            name: name.to_string(),
            created: created.to_string(),
            tool: tool_identity(manifest),
            content_id: manifest.rootfs.manifest_sha256.clone(),
            image: Component {
                id: "Image".into(),
                name: name.to_string(),
                // The image has no version of its own; the suite and the pins below
                // are what identify it, and inventing one would be a number nothing
                // else in the project uses.
                version: None,
                kind: ComponentKind::Image,
                purl: None,
                sha256: None,
                sha512: None,
                download: None,
                description: Some(about),
                relation: Relation::Contains,
            },
            components,
        }
    }

    /// The SPDX `documentNamespace`: a URI under the project's own repository,
    /// distinguished by the document name and the solved manifest's digest.
    ///
    /// Content-derived rather than random, so re-rendering an SBOM for one image
    /// yields the same document. SPDX requires the namespace to be unique per
    /// document. Two documents that agree on every byte are one document, so sharing
    /// an identity is the correct reading rather than a collision.
    pub fn namespace(&self) -> String {
        format!(
            "https://github.com/gregordinary/boot2deb/spdxdocs/{}-{}",
            self.name, self.content_id
        )
    }

    /// The CycloneDX `serialNumber`: a URN UUID derived from
    /// [`content_id`](Self::content_id), so it is stable for a package set.
    ///
    /// The digest's first 32 hex characters are laid out as a UUID. The version
    /// nibble is set to 8 (RFC 9562 custom) and the variant bits to `10x`. That is
    /// what makes the result a *valid* UUID rather than merely UUID-shaped, and
    /// validators check the format's pattern.
    pub fn serial_number(&self) -> String {
        // A short or non-hex content id would be a corrupt provenance manifest; pad
        // deterministically rather than panic, since a document is still worth
        // producing and the digest is recorded in the components either way.
        let mut hex: String = self
            .content_id
            .chars()
            .filter(|c| c.is_ascii_hexdigit())
            .map(|c| c.to_ascii_lowercase())
            .take(32)
            .collect();
        while hex.len() < 32 {
            hex.push('0');
        }
        // Force the two high bits of the variant octet to `10`, which leaves that
        // nibble as one of `8`, `9`, `a`, `b` — the RFC 9562 variant every validator's
        // pattern accepts.
        let nibble = hex.as_bytes()[16] as char;
        let value = nibble.to_digit(16).unwrap_or(0) as u8;
        let variant = std::char::from_digit(((value & 0x3) | 0x8) as u32, 16).unwrap_or('8');
        format!(
            "urn:uuid:{}-{}-8{}-{}{}-{}",
            &hex[0..8],
            &hex[8..12],
            &hex[13..16],
            variant,
            &hex[17..20],
            &hex[20..32]
        )
    }
}

/// The purl namespace of a package this build compiled. It is no distribution's, so no
/// scanner matches the package against a distribution's advisories.
const BUILDER_NAMESPACE: &str = "boot2deb";

/// What a pre-built `.deb` is, as its description says it.
const PREBUILT: &str = "pre-built .deb from outside the distribution";

/// Who built an installed package.
enum Origin<'a> {
    /// The image's distribution.
    Distribution,
    /// The repository of this name, which a feature adds.
    Repository(&'a str),
    /// This build, which published it in its own pool.
    Built,
    /// Whoever published the pre-built deb a config layer pins.
    Prebuilt(&'a ExtraDeb),
}

/// Attributes installed packages, from the digests and archives a build recorded.
struct Origins<'a> {
    manifest: &'a ProvenanceManifest,
    /// The sha256 of every file the build emitted, its packages among them.
    outputs: BTreeSet<&'a str>,
    /// The index of the repository each package came from, by package name.
    archives: BTreeMap<&'a str, usize>,
}

impl<'a> Origins<'a> {
    fn new(manifest: &'a ProvenanceManifest, plan: &'a [PlannedWeight]) -> Self {
        Origins {
            manifest,
            outputs: manifest.outputs.iter().map(|o| &*o.sha256).collect(),
            archives: plan.iter().map(|w| (&*w.name, w.archive)).collect(),
        }
    }

    /// The pre-built debs come first: the build puts them in its own pool, so the archive
    /// alone would credit the build with them.
    fn of(&self, package: &Package) -> Origin<'a> {
        let prebuilt = &self.manifest.extra_debs;
        if let Some(deb) = prebuilt.iter().find(|d| d.sha256 == package.sha256) {
            return Origin::Prebuilt(deb);
        }
        let archive = self
            .archives
            .get(&*package.name)
            .and_then(|index| self.manifest.archives.iter().find(|a| a.index == *index));
        if self.outputs.contains(&*package.sha256) || archive.is_some_and(|a| a.local) {
            return Origin::Built;
        }
        match archive.and_then(|a| a.apt_source.as_deref()) {
            Some(name) => Origin::Repository(name),
            None => Origin::Distribution,
        }
    }
}

/// The builder credited as the document's creator.
///
/// Kept as fields rather than one rendered string, because the two formats want it
/// differently. SPDX's `creators` takes `Tool: <name>-<version>` and nothing else,
/// while CycloneDX takes a component with a name and a version of its own. A commit
/// and a dirty flag fit in neither, so they ride in the free-text field each format
/// does have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tool {
    /// Tool name, always `boot2deb`.
    pub name: String,
    /// Crate version the image was built by.
    pub version: String,
    /// Short git commit of that builder's checkout, where it was one.
    pub commit: Option<String>,
    /// Whether that checkout had uncommitted changes. If it did, the commit does not
    /// identify the builder, and the document says so rather than implying it does.
    pub dirty: bool,
}

impl Tool {
    /// One line naming the builder as precisely as the manifest allows, for the
    /// free-text field each format contains.
    pub fn describe(&self) -> String {
        let mut out = format!("{} {}", self.name, self.version);
        match (&self.commit, self.dirty) {
            (Some(commit), false) => out.push_str(&format!(" ({commit})")),
            (Some(commit), true) => out.push_str(&format!(" ({commit}, dirty)")),
            (None, true) => out.push_str(" (dirty)"),
            (None, false) => {}
        }
        out
    }
}

/// A pinned source tree, flattened out of the provenance manifest's several
/// per-axis fields into the one shape the model needs.
struct SourcePin {
    /// Axis name for the component (`linux`, `u-boot`, `patches`, `mpp`, …).
    name: String,
    /// The same, in the restricted spelling a purl name takes.
    purl_name: String,
    /// The ref that was pinned.
    reference: String,
    /// The exact commit.
    commit: String,
    /// The clone URL, where the manifest records one.
    url: Option<String>,
}

/// Every source pin the manifest records, in a stable order.
///
/// The provenance manifest records refs and commits but not, for most axes, the clone
/// URL — it is a record of *what* was built, and the URL lives in the lock. So a pin
/// whose URL is unknown still becomes a component, identified by its commit, with no
/// download location asserted. That is the honest shape: naming a repository the
/// document does not record would be inventing provenance.
fn source_pins(manifest: &ProvenanceManifest) -> Vec<SourcePin> {
    let sources = &manifest.sources;
    let mut pins = Vec::new();
    pins.extend(pin(
        "linux",
        sources.kernel_ref.as_ref(),
        sources.kernel_commit.as_ref(),
    ));
    pins.extend(pin(
        "u-boot",
        sources.uboot_ref.as_ref(),
        sources.uboot_commit.as_ref(),
    ));
    // Present only when the BL31 is built from source; the rkbin BL31 is a blob below.
    pins.extend(pin(
        "trusted-firmware-a",
        sources.tfa_ref.as_ref(),
        sources.tfa_commit.as_ref(),
    ));
    // A series list stands where the other pins have a ref, since which series were
    // applied is what a reader is looking for here. The kernel's and u-boot's are pinned
    // apart, and are two components.
    pins.extend(patches_pin(
        "patches",
        &sources.patch_series,
        sources.patches_commit.as_ref(),
        sources.patches_source.as_ref(),
    ));
    pins.extend(patches_pin(
        "u-boot-patches",
        &sources.uboot_patch_series,
        sources.uboot_patches_commit.as_ref(),
        sources.uboot_patches_source.as_ref(),
    ));
    // Each out-of-tree module's tree, which its `.ko` files are compiled from.
    for k in &manifest.kmods {
        pins.push(SourcePin {
            name: k.name.clone(),
            purl_name: k.name.clone(),
            reference: k.reference.clone(),
            commit: k.commit.clone(),
            url: Some(k.source.clone()),
        });
    }
    for u in &manifest.userspace {
        pins.extend(pin(&u.name, Some(&u.reference), Some(&u.commit)));
    }
    if let Some(ma) = &sources.media_accel {
        pins.extend(pin(
            "ffmpeg",
            Some(&ma.ffmpeg_base_ref),
            Some(&ma.ffmpeg_base_commit),
        ));
        pins.extend(pin(
            "ffmpeg-rockchip",
            ma.ffmpeg_rockchip_ref.as_ref(),
            ma.ffmpeg_rockchip_commit.as_ref(),
        ));
    }
    // Each app is compiled from its own tree and, for a `dotnet-deb` build, a
    // packaging tree; a patched one also from the patches repo, whose series names
    // stand in for a ref as they do for the kernel's.
    for app in &manifest.apps {
        pins.extend(pin(&app.name, Some(&app.reference), Some(&app.commit)));
        pins.extend(pin(
            &format!("{}-packaging", app.name),
            app.packaging_ref.as_ref(),
            app.packaging_commit.as_ref(),
        ));
        pins.extend(patches_pin(
            &format!("{}-patches", app.name),
            &app.patch_series,
            app.patches_commit.as_ref(),
            None,
        ));
    }
    pins
}

/// One patches pin, present only when a series was applied, with the series list where
/// another pin has its ref.
fn patches_pin(
    name: &str,
    series: &[String],
    commit: Option<&String>,
    url: Option<&String>,
) -> Option<SourcePin> {
    let pin = pin(name, Some(&series.join(", ")), commit)?;
    Some(SourcePin {
        url: url.cloned(),
        ..pin
    })
}

/// One source pin, present only when the manifest records both halves of it. An axis
/// with a ref and no commit (or the reverse) is a malformed record, and half a pin is
/// worse than none: it would name a tree without saying which state of it was built.
fn pin(name: &str, reference: Option<&String>, commit: Option<&String>) -> Option<SourcePin> {
    Some(SourcePin {
        name: name.to_string(),
        purl_name: name.to_string(),
        reference: reference?.clone(),
        commit: commit?.clone(),
        url: None,
    })
}

/// The builder credited as the document's creator: the boot2deb that produced the
/// image, from the manifest's own record of it rather than from the running binary.
fn tool_identity(manifest: &ProvenanceManifest) -> Tool {
    let built = &manifest.built_with;
    Tool {
        name: "boot2deb".into(),
        version: built.version.clone(),
        commit: built.commit.clone(),
        dirty: built.dirty,
    }
}

/// A binary package's purl: `pkg:deb/<namespace>/<name>@<version>?arch=<arch>`, with
/// `&upstream=<source>` where the source package is named separately.
///
/// `namespace` is the vendor. For a package of the distribution it is the distribution's
/// own id (`debian`, `ubuntu`, `raspbian`), which is what a scanner picks the advisories
/// by.
///
/// `upstream` is the qualifier Debian-aware scanners read for that relationship, and it
/// is emitted only where the source name differs — absence is how the ecosystem writes
/// "the source has this package's own name", so writing the redundant case would
/// make the qualifier's absence ambiguous rather than informative.
///
/// Qualifiers are ordered alphabetically, which the purl specification requires of a
/// canonical form and which also keeps two renderings of one package identical.
fn deb_purl(
    namespace: &str,
    name: &str,
    version: &str,
    architecture: &str,
    source: Option<&str>,
) -> String {
    let mut purl = format!(
        "pkg:deb/{}/{}@{}?arch={}",
        percent_encode(namespace),
        percent_encode(name),
        percent_encode(version),
        percent_encode(architecture)
    );
    if let Some(source) = source {
        purl.push_str(&format!("&upstream={}", percent_encode(source)));
    }
    purl
}

/// A NuGet package's purl: `pkg:nuget/<id>@<version>`.
fn nuget_purl(id: &str, version: &str) -> String {
    format!(
        "pkg:nuget/{}@{}",
        percent_encode(id),
        percent_encode(version)
    )
}

/// A source tree's purl: `pkg:generic/<name>@<commit>`. `generic` because no package
/// ecosystem publishes these trees — they are git checkouts the build compiled, and
/// the commit is their version.
fn generic_purl(name: &str, commit: &str) -> String {
    format!("pkg:generic/{}@{}", percent_encode(name), commit)
}

/// Percent-encode a purl component: everything outside the unreserved set
/// (`A-Za-z0-9-._~`) is escaped.
///
/// Strictly required rather than cosmetic. A Debian version contains an epoch as
/// `1:2.41-1`, and a bare `:` in a purl version terminates the type; a package name
/// contains `+` (`libstdc++6`), which some readers decode as a space. Encoding to the
/// unreserved set is the canonical purl form and leaves neither ambiguity.
fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::provenance::ProvenanceManifest;

    /// A package for the fixtures.
    fn pkg(name: &str, version: &str, arch: &str, digest: char) -> Package {
        Package {
            name: name.into(),
            version: version.into(),
            architecture: arch.into(),
            sha256: std::iter::repeat_n(digest, 64).collect(),
        }
    }

    /// The solved package set the fixture manifest describes — deliberately containing
    /// the two names that break a naive purl: an epoch in the version and a `+` in the
    /// name. The third is the pre-built deb the manifest pins.
    pub(crate) fn packages() -> Vec<Package> {
        vec![
            pkg("libc6", "2.41-1", "arm64", 'a'),
            pkg("libstdc++6", "1:14.2.0-19", "arm64", 'b'),
            pkg("foo", "1.2", "arm64", 'c'),
        ]
    }

    /// The provenance manifest the SBOM fixtures describe — the one
    /// [`crate::provenance`]'s own tests assemble, so a rendered document is exercised
    /// against a manifest a build actually produces rather than against a hand-written
    /// copy that could drift from the type.
    /// The provenance sample with one compiled app, so every source kind the model
    /// can hold is exercised.
    pub(crate) fn manifest() -> ProvenanceManifest {
        let mut m = crate::provenance::tests::sample_manifest();
        m.apps = vec![crate::provenance::AppSourceProvenance {
            name: "jellyfin".into(),
            reference: "v12.1".into(),
            commit: "1".repeat(40),
            patch_series: vec!["jellyfin".into()],
            patches_commit: Some("2".repeat(40)),
            packaging_ref: Some("v12.1-202609142034".into()),
            packaging_commit: Some("3".repeat(40)),
            sdk_version: Some("10.0.401".into()),
            nuget_manifest: Some("x.jellyfin.nuget.lock".into()),
            nuget_manifest_sha256: Some("4".repeat(64)),
        }];
        m.extra_debs.push(crate::model::ExtraDeb {
            url: None,
            path: Some("debs/libdavs2-dev_1.7_arm64.deb".into()),
            sha256: "d".repeat(64),
            targets: vec![ExtraDebTarget::Ffmpeg],
        });
        m
    }

    /// The fixture app's NuGet sidecar: one package.
    pub(crate) fn nuget() -> Vec<(String, crate::nuget::NugetManifest)> {
        vec![(
            "jellyfin".into(),
            crate::nuget::NugetManifest::new(
                "linux-arm64",
                vec![crate::nuget::NugetPackage {
                    id: "skiasharp".into(),
                    version: "3.119.0".into(),
                    sha512: "5".repeat(128),
                }],
                "fixture",
            )
            .unwrap(),
        )]
    }

    /// The rows a published plan supplies: the archive each package came from, and the
    /// source package of the one whose source has another name — which is the real shape,
    /// since Debian gives a `Source` only where it differs from the binary package's own
    /// name.
    pub(crate) fn plan() -> Vec<PlannedWeight> {
        let row = |name: &str, source: Option<&str>, archive| PlannedWeight {
            name: name.into(),
            version: "1".into(),
            source: source.map(String::from),
            installed_kib: None,
            archive,
        };
        vec![
            row("libc6", None, 0),
            row("libstdc++6", Some("gcc-14"), 0),
            row("foo", None, 1),
        ]
    }

    /// The fixture SBOM, at a fixed timestamp so the documents are byte-stable.
    pub(crate) fn sbom() -> Sbom {
        Sbom::from_provenance(
            &manifest(),
            &packages(),
            &plan(),
            &nuget(),
            "turing-rk1-media-accel-forky",
            "2026-08-05T00:00:00Z",
        )
    }

    #[test]
    fn every_kind_of_component_reaches_the_model_exactly_once() {
        let sbom = sbom();
        let of = |kind: ComponentKind| {
            sbom.components
                .iter()
                .filter(|c| c.kind == kind)
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(of(ComponentKind::DebianPackage), ["libc6", "libstdc++6"]);
        // Ordered as the build point states them, and only the axes this image has:
        // no librga or libmali, because the fixture's SoC declares none.
        assert_eq!(
            of(ComponentKind::Source),
            [
                "linux",
                "u-boot",
                "patches",
                "mpp",
                "librga",
                "libmali",
                "ffmpeg",
                "ffmpeg-rockchip",
                "jellyfin",
                "jellyfin-packaging",
                "jellyfin-patches"
            ]
        );
        assert_eq!(of(ComponentKind::Blob), ["atf", "tpl"]);
        // The installed one by its package name, and the one FFmpeg was compiled against
        // by its file.
        assert_eq!(
            of(ComponentKind::ExtraDeb),
            ["foo", "libdavs2-dev_1.7_arm64.deb"]
        );
        assert_eq!(of(ComponentKind::NugetPackage), ["skiasharp"]);
        let nuget = sbom
            .components
            .iter()
            .find(|c| c.kind == ComponentKind::NugetPackage)
            .unwrap();
        assert_eq!(nuget.purl.as_deref(), Some("pkg:nuget/skiasharp@3.119.0"));
        assert_eq!(nuget.sha512.as_deref(), Some("5".repeat(128).as_str()));
        assert_eq!(nuget.sha256, None, "no digest the build did not check");
        assert_eq!(nuget.relation, Relation::Contains);
        // Every id is unique and SPDX-legal, which is why they are positional rather
        // than derived from names like `libstdc++6`.
        let mut ids: Vec<&str> = sbom.components.iter().map(|c| c.id.as_str()).collect();
        let count = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), count, "component ids must be unique");
        assert!(sbom.components.iter().all(|c| c
            .id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '.')));
    }

    /// The several binary packages of one source have nothing tying them to the thing
    /// that was built unless the document says so — which is the whole point of the
    /// field, and the reason it is stated twice: a scanner reads the purl qualifier and
    /// a person reads the comment.
    #[test]
    fn a_package_names_the_source_it_was_built_from_where_that_differs() {
        let sbom = sbom();
        let package = |name: &str| {
            sbom.components
                .iter()
                .find(|c| c.name == name && c.kind == ComponentKind::DebianPackage)
                .unwrap_or_else(|| panic!("a {name} component"))
        };

        let attributed = package("libstdc++6");
        let purl = attributed.purl.as_deref().expect("a package has a purl");
        assert!(
            purl.ends_with("&upstream=gcc-14"),
            "the source belongs in the purl a scanner reads: {purl}"
        );
        assert!(
            purl.starts_with("pkg:deb/debian/libstdc%2B%2B6@1%3A14.2.0-19?arch=arm64"),
            "the qualifier is appended to the canonical form, not spliced into it: {purl}"
        );
        assert_eq!(
            attributed.description.as_deref(),
            Some("built from source package gcc-14")
        );

        // `libc6`'s source has its own name, which Debian encodes by omitting the
        // field — so the qualifier must be absent rather than redundant, since absence
        // is what a consumer reads as "the same name".
        let plain = package("libc6");
        let purl = plain.purl.as_deref().expect("a package has a purl");
        assert!(!purl.contains("upstream="), "{purl}");
        assert_eq!(plain.description, None);
    }

    /// A Raspberry Pi's GPU firmware files are blobs like the rkbin ones: each
    /// listed by its file name, identified by its sha256, and downloaded from the
    /// firmware repository at the pinned commit. The image's boot volume has them, so
    /// the image contains them.
    #[test]
    fn gpu_firmware_files_are_blob_components() {
        let mut m = manifest();
        m.blobs = None;
        m.gpu_firmware = Some(crate::provenance::GpuFirmwareProvenance {
            source: "https://github.com/raspberrypi/firmware.git".into(),
            reference: "1.20260915".into(),
            commit: "6".repeat(40),
            files: ["bootcode.bin", "start.elf"]
                .iter()
                .map(|f| format!("{f}@sha256:{}", "7".repeat(64)))
                .collect(),
        });
        let sbom =
            Sbom::from_provenance(&m, &packages(), &plan(), &[], "rpi", "2026-08-05T00:00:00Z");
        let blobs: Vec<&Component> = sbom
            .components
            .iter()
            .filter(|c| c.kind == ComponentKind::Blob)
            .collect();
        assert_eq!(
            blobs.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            ["bootcode.bin", "start.elf"]
        );
        for blob in &blobs {
            assert_eq!(blob.sha256.as_deref(), Some("7".repeat(64).as_str()));
            assert_eq!(
                blob.download.as_deref(),
                Some(
                    format!(
                        "git+https://github.com/raspberrypi/firmware.git@{}",
                        "6".repeat(40)
                    )
                    .as_str()
                )
            );
            assert!(blob.description.as_deref().unwrap().contains("1.20260915"));
            assert_eq!(blob.relation, Relation::Contains);
        }

        // Beside rkbin blobs the ids still count on, so neither set reuses one.
        m.blobs = manifest().blobs;
        let both = Sbom::from_provenance(&m, &[], &plan(), &[], "x", "2026-08-05T00:00:00Z");
        let ids: Vec<&str> = both
            .components
            .iter()
            .filter(|c| c.kind == ComponentKind::Blob)
            .map(|c| c.id.as_str())
            .collect();
        assert_eq!(ids, ["Blob-0", "Blob-1", "Blob-2", "Blob-3"]);
    }

    #[test]
    fn what_was_only_compiled_from_is_generated_from_and_everything_else_is_contained() {
        // The distinction is the one substantive claim in the relationship graph: a
        // kernel tree is compiled into the image, not installed in it, and an SBOM
        // that said `CONTAINS` would assert the source is shipped. The same is true of
        // a `-dev` package that only FFmpeg's build root had.
        let sbom = sbom();
        for c in &sbom.components {
            let compiled_from =
                c.kind == ComponentKind::Source || c.name == "libdavs2-dev_1.7_arm64.deb";
            let expected = if compiled_from {
                Relation::GeneratedFrom
            } else {
                Relation::Contains
            };
            assert_eq!(c.relation, expected, "{} ({:?})", c.name, c.kind);
        }
    }

    /// The package URL names who built a package, because that is what a scanner looks
    /// its advisories up by: the image's own distribution, the repository a feature adds,
    /// or boot2deb. A pre-built deb has the URL it was fetched from, and no package URL.
    #[test]
    fn a_package_url_names_whoever_built_the_package() {
        let mut m = manifest();
        m.image.distro = "raspbian".into();
        let mut vendor = m.archives[0].clone();
        vendor.index = 2;
        vendor.apt_source = Some("jellyfin".into());
        m.archives.push(vendor);
        m.outputs = vec![crate::outputs::Output {
            file: "linux-image.deb".into(),
            step: "kernel".into(),
            role: "image_deb".into(),
            per_image: false,
            size: 1,
            sha256: "e".repeat(64),
        }];
        let mut packages = packages();
        packages.push(pkg("linux-image", "7.4", "armhf", 'e'));
        packages.push(pkg("librga2", "2.2", "armhf", 'f'));
        packages.push(pkg("jellyfin-web", "12.4", "all", '9'));
        let mut rows = plan();
        for (name, archive) in [("linux-image", 1), ("librga2", 1), ("jellyfin-web", 2)] {
            rows.push(PlannedWeight {
                name: name.into(),
                source: None,
                archive,
                ..rows[0].clone()
            });
        }
        let render = |plan: &[PlannedWeight]| {
            Sbom::from_provenance(&m, &packages, plan, &[], "x", "2026-08-05T00:00:00Z")
        };
        let of = |sbom: &Sbom, name: &str| -> Component {
            let found = sbom.components.iter().find(|c| c.name == name);
            found.unwrap_or_else(|| panic!("{name}")).clone()
        };
        let sbom = render(&rows);
        let purl = |name: &str| of(&sbom, name).purl;
        assert_eq!(
            purl("libc6").as_deref(),
            Some("pkg:deb/raspbian/libc6@2.41-1?arch=arm64")
        );
        assert_eq!(
            purl("jellyfin-web").as_deref(),
            Some("pkg:deb/jellyfin/jellyfin-web@12.4?arch=all")
        );
        // One is an output of this build, by its digest. The other is in the build's pool.
        for name in ["linux-image", "librga2"] {
            let c = of(&sbom, name);
            assert!(c.purl.unwrap().starts_with("pkg:deb/boot2deb/"), "{name}");
            assert_eq!(c.description.as_deref(), Some("built by boot2deb"));
        }
        let foo = of(&sbom, "foo");
        assert_eq!(foo.purl, None);
        assert_eq!(foo.version.as_deref(), Some("1.2"));
        assert_eq!(
            foo.download.as_deref(),
            Some("https://vendor.example/foo_1.2_arm64.deb")
        );

        // With no plan, a compiled package is still known by its digest.
        let bare = render(&[]);
        let kernel = of(&bare, "linux-image").purl.unwrap();
        assert!(kernel.starts_with("pkg:deb/boot2deb/"), "{kernel}");
    }

    /// Every pinned tree is a component: the modules, and each patches pin, with the
    /// repository they were fetched from.
    #[test]
    fn the_modules_and_the_uboot_patches_are_source_components() {
        let lock = crate::provenance::tests::full_lock();
        let m = crate::provenance::tests::manifest_of(&lock);
        let sbom = Sbom::from_provenance(&m, &[], &[], &[], "x", "2026-08-05T00:00:00Z");
        let of = |name: &str| {
            let found = sbom.components.iter().find(|c| c.name == name);
            found.unwrap_or_else(|| panic!("{name}")).clone()
        };
        let module = of("rga3");
        assert_eq!(module.kind, ComponentKind::Source);
        assert_eq!(
            module.download.as_deref(),
            Some("git+https://example.invalid/rga3.git@kmc")
        );
        let patches = of("u-boot-patches");
        assert_eq!(
            patches.version.as_deref(),
            Some("rk3588-uboot-fixes, turing-rk1-uboot")
        );
        assert_eq!(
            patches.download.as_deref(),
            Some("git+https://example.invalid/patches.git@upc")
        );
    }

    /// A pre-built deb offered to the image that its package set did not select is in no
    /// part of the image, and is not listed.
    #[test]
    fn a_prebuilt_deb_nothing_installed_is_not_a_component() {
        let sbom = Sbom::from_provenance(&manifest(), &[], &[], &[], "x", "2026-08-05T00:00:00Z");
        let debs: Vec<&str> = sbom
            .components
            .iter()
            .filter(|c| c.kind == ComponentKind::ExtraDeb)
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(debs, ["libdavs2-dev_1.7_arm64.deb"]);
    }

    #[test]
    fn purls_encode_the_two_debian_spellings_that_break_a_naive_one() {
        // An epoch's `:` terminates a purl type, and a `+` decodes as a space in some
        // readers — both are ordinary in Debian, so both must round-trip.
        let sbom = sbom();
        let purl = |name: &str| {
            sbom.components
                .iter()
                .find(|c| c.name == name)
                .and_then(|c| c.purl.clone())
                .unwrap()
        };
        assert_eq!(purl("libc6"), "pkg:deb/debian/libc6@2.41-1?arch=arm64");
        // The fixture attributes this one to a source package, so its purl contains the
        // qualifier too — encoding is what is under test here, and the qualifier is part
        // of the string that has to come out right.
        assert_eq!(
            purl("libstdc++6"),
            "pkg:deb/debian/libstdc%2B%2B6@1%3A14.2.0-19?arch=arm64&upstream=gcc-14"
        );
        // A source's version is its commit, which is what a consumer can act on.
        assert_eq!(purl("linux"), "pkg:generic/linux@kc");
    }

    #[test]
    fn the_documents_identity_is_derived_from_the_package_set() {
        // Determinism is the property: re-rendering an SBOM for one image must not
        // produce a document that differs only in a random identifier, or every
        // consumer diffing two SBOMs sees a change that is not one.
        let sbom = sbom();
        assert!(sbom.namespace().ends_with(&sbom.content_id));
        assert_eq!(sbom.serial_number(), sbom.serial_number());

        // And it is a *valid* UUID, not merely UUID-shaped: version nibble 8, variant
        // bits `10x`. Validators check the pattern.
        let urn = sbom.serial_number();
        let uuid = urn.strip_prefix("urn:uuid:").expect("a URN UUID");
        let groups: Vec<&str> = uuid.split('-').collect();
        assert_eq!(
            groups.iter().map(|g| g.len()).collect::<Vec<_>>(),
            [8, 4, 4, 4, 12]
        );
        assert!(uuid.chars().all(|c| c.is_ascii_hexdigit() || c == '-'));
        assert!(groups[2].starts_with('8'), "version nibble: {uuid}");
        assert!(
            ['8', '9', 'a', 'b'].contains(&groups[3].chars().next().unwrap()),
            "variant nibble: {uuid}"
        );

        // A different package set is a different document.
        let mut other = manifest();
        other.rootfs.manifest_sha256 = "f".repeat(64);
        let other = Sbom::from_provenance(
            &other,
            &packages(),
            &plan(),
            &[],
            "x",
            "2026-08-05T00:00:00Z",
        );
        assert_ne!(other.serial_number(), sbom.serial_number());
    }

    #[test]
    fn the_creator_is_the_builder_that_made_the_image() {
        // Not the binary rendering the document: an SBOM generated later from a
        // shipped manifest must credit what built the image, or the field is a claim
        // about the wrong machine.
        assert_eq!(sbom().tool.describe(), "boot2deb 0.1.0 (abc1234)");
        let mut dirty = manifest();
        dirty.built_with.dirty = true;
        dirty.built_with.commit = None;
        let sbom = Sbom::from_provenance(&dirty, &[], &plan(), &[], "x", "2026-08-05T00:00:00Z");
        assert_eq!(sbom.tool.describe(), "boot2deb 0.1.0 (dirty)");
        assert_eq!(sbom.tool.version, "0.1.0");
    }
}
