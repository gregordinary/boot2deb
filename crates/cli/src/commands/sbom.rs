//! `sbom`: export an image's bill of materials as SPDX or CycloneDX.
//!
//! Reads two documents a build already published — the provenance manifest and the
//! solved package manifest beside it — and renders them. Offline, and it builds
//! nothing: an SBOM describes an image that exists, so the input is a *published
//! build* rather than a recipe's lock. A lock says what an image would be made of.
//! Only a build says what one is.
//!
//! All the deciding is [`boot2deb_core::sbom`]. This module finds the files, reads
//! them, and writes the JSON.

use boot2deb_core::sbom::{cyclonedx, spdx, Sbom};
use boot2deb_core::{manifest, provenance::ProvenanceManifest, ConfigRoot};
use boot2deb_engine::lockfile::LockFile;
use clap::ValueEnum;
use std::path::{Path, PathBuf};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Which document format to write.
#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum FormatArg {
    /// SPDX 2.3, JSON.
    Spdx,
    /// CycloneDX 1.6, JSON.
    Cyclonedx,
}

/// Run `sbom <recipe|provenance.toml>`.
///
/// `target` is either a recipe — whose published provenance manifest is looked for in
/// the same output directory `build` writes to and `reproduce` reads from — or a path
/// to a `.provenance.toml` from anywhere, which is the form someone shipping a device
/// uses against an image they were handed.
pub(crate) fn run(
    root: &ConfigRoot,
    target: &str,
    format: FormatArg,
    out: Option<PathBuf>,
    features: Vec<String>,
) -> Result<()> {
    let (path, _reading) = locate(root, target, features)?;
    let manifest_text = std::fs::read_to_string(&path)
        .map_err(|e| format!("read provenance manifest {}: {e}", path.display()))?;
    let provenance =
        ProvenanceManifest::from_toml_str(&manifest_text, &path.display().to_string())?;

    // The solved manifest published beside it, named for the same artifact stem. The
    // *committed* manifest the provenance names lives beside the lock under a
    // different name, and it is the wrong file to read: it describes the recipe's
    // pinned package set, not necessarily the one this image shipped.
    let stem = artifact_stem(&path)?;
    let dir = path.parent().unwrap_or(Path::new("."));
    let packages_path = dir.join(boot2deb_core::manifest::manifest_name(&stem));
    let sbom = read_sbom(&provenance, &stem, dir, &packages_path)?;
    let json = match format {
        FormatArg::Spdx => serde_json::to_string_pretty(&spdx::Document::render(&sbom))?,
        FormatArg::Cyclonedx => serde_json::to_string_pretty(&cyclonedx::Bom::render(&sbom))?,
    };
    match out {
        // A written file gets its trailing newline; a piped document does too, so a
        // shell prompt does not land on the closing brace.
        Some(dest) => {
            std::fs::write(&dest, format!("{json}\n"))
                .map_err(|e| format!("write {}: {e}", dest.display()))?;
            eprintln!(
                "wrote {} ({} components, {})",
                dest.display(),
                sbom.components.len(),
                format.label()
            );
        }
        None => println!("{json}"),
    }
    Ok(())
}

impl FormatArg {
    /// The format's name, for the confirmation line.
    fn label(self) -> &'static str {
        match self {
            FormatArg::Spdx => "SPDX 2.3",
            FormatArg::Cyclonedx => "CycloneDX 1.6",
        }
    }

    /// The infix a document written beside an image is named with:
    /// `<stem>.spdx.json` / `<stem>.cyclonedx.json`. Both formats are JSON, so the
    /// format has to be in the name or the second one would overwrite the first.
    pub(crate) fn extension(self) -> &'static str {
        match self {
            FormatArg::Spdx => "spdx",
            FormatArg::Cyclonedx => "cyclonedx",
        }
    }
}

/// Write `formats` of `provenance`'s SBOM beside the image, returning each path
/// written in the order asked for.
///
/// The build-time half of this command: `build --sbom <format>` calls it once the
/// provenance manifest and the solved manifest it describes are both on disk, so the
/// documents are rendered from exactly the files that shipped rather than from the
/// values still in memory. Off by default — a build never silently gains a file — and
/// producible later from the same documents by [`run`], which is the form someone
/// handed an image uses.
pub(crate) fn write_beside(
    provenance: &ProvenanceManifest,
    stem: &str,
    out_dir: &Path,
    packages_path: &Path,
    formats: &[FormatArg],
) -> Result<Vec<PathBuf>> {
    if formats.is_empty() {
        return Ok(Vec::new());
    }
    let sbom = read_sbom(provenance, stem, out_dir, packages_path)?;
    let mut written = Vec::with_capacity(formats.len());
    for format in formats {
        let path = out_dir.join(format!("{stem}.{}.json", format.extension()));
        let json = match format {
            FormatArg::Spdx => serde_json::to_string_pretty(&spdx::Document::render(&sbom))?,
            FormatArg::Cyclonedx => serde_json::to_string_pretty(&cyclonedx::Bom::render(&sbom))?,
        };
        boot2deb_engine::publish::write(&path, format!("{json}\n").as_bytes())?;
        written.push(path);
    }
    Ok(written)
}

/// Build the model from `provenance` and the documents published beside it in `dir`.
///
/// Each of them is checked against the digest the provenance manifest records of it. The
/// document's identity is taken from that manifest, so a package list from another build
/// would be published under this image's name.
fn read_sbom(
    provenance: &ProvenanceManifest,
    stem: &str,
    dir: &Path,
    packages_path: &Path,
) -> Result<Sbom> {
    let text = std::fs::read_to_string(packages_path).map_err(|e| {
        format!(
            "read the solved package manifest {}: {e}\nIt is published beside the provenance \
             manifest by the same build; without it an SBOM would list an image's sources and \
             none of its packages.",
            packages_path.display()
        )
    })?;
    check_digest(packages_path, &text, &provenance.rootfs.manifest_sha256)?;
    let packages = manifest::parse(&text, &packages_path.display().to_string())?;
    let plan = plan_rows(provenance, &dir.join(format!("{stem}.plan")));
    let nuget = nuget_sidecars(provenance, dir, stem)?;
    Ok(Sbom::from_provenance(
        provenance,
        &packages,
        &plan,
        &nuget,
        stem,
        &created()?,
    ))
}

/// Refuse a document whose bytes are not the ones the provenance manifest records.
fn check_digest(path: &Path, text: &str, recorded: &str) -> Result<()> {
    let actual = boot2deb_engine::blobs::sha256_hex(text.as_bytes());
    if actual == recorded {
        return Ok(());
    }
    Err(format!(
        "{} is not the file the provenance manifest beside it describes: its sha256 is \
         {actual}, and the manifest records {recorded}. Another build wrote one of the two. \
         Put the files of one build together.",
        path.display()
    )
    .into())
}

/// Each compiled app's NuGet sidecar, published beside the image under its stem.
///
/// Required rather than best-effort, unlike the plan: an app's deb ships the assemblies
/// these packages hold, so without them the document would omit components the image
/// contains, and read as complete.
fn nuget_sidecars(
    provenance: &ProvenanceManifest,
    dir: &Path,
    stem: &str,
) -> Result<Vec<(String, boot2deb_core::nuget::NugetManifest)>> {
    let mut out = Vec::new();
    for app in provenance
        .apps
        .iter()
        .filter(|a| a.nuget_manifest.is_some())
    {
        let path = dir.join(boot2deb_core::nuget::sidecar_name(stem, &app.name));
        let text = std::fs::read_to_string(&path).map_err(|e| {
            format!(
                "read app '{}' NuGet manifest {}: {e}\nIt is published beside the provenance \
                 manifest by the same build; without it an SBOM would omit the packages the \
                 app's deb ships.",
                app.name,
                path.display()
            )
        })?;
        if let Some(recorded) = &app.nuget_manifest_sha256 {
            check_digest(&path, &text, recorded)?;
        }
        out.push((
            app.name.clone(),
            boot2deb_core::nuget::NugetManifest::from_toml_str(&text, &path.display().to_string())?,
        ));
    }
    Ok(out)
}

/// The package rows of the plan document published beside the image: the repository each
/// package came from, and the source package it was built from.
///
/// **Best-effort, and deliberately so.** Both are an enrichment of an otherwise complete
/// document. A plan that is absent, that another build wrote or that is in a format
/// version this boot2deb does not read should not cost the operator their SBOM. Each case
/// produces no rows and a warning that says what the document then lacks.
fn plan_rows(
    provenance: &ProvenanceManifest,
    plan: &Path,
) -> Vec<boot2deb_core::weight::PlannedWeight> {
    let read = || -> Result<Vec<_>> {
        let text = std::fs::read_to_string(plan)
            .map_err(|e| format!("read the plan document {}: {e}", plan.display()))?;
        check_digest(plan, &text, &provenance.rootfs.plan_sha256)?;
        Ok(boot2deb_engine::rootfs::read_plan_weights(plan)?.packages)
    };
    read().unwrap_or_else(|e| {
        eprintln!("warning: {e}\n{}", without_plan(provenance));
        Vec::new()
    })
}

/// What a document made with no plan lacks. An image with a feature's repository lacks
/// more: its packages cannot be told from the distribution's.
fn without_plan(provenance: &ProvenanceManifest) -> String {
    let mut lacks = "The document does not say which source package each package was built \
                     from."
        .to_string();
    let added: Vec<&str> = provenance
        .archives
        .iter()
        .filter_map(|a| a.apt_source.as_deref())
        .collect();
    if !added.is_empty() {
        lacks.push_str(&format!(
            " It lists the packages from {} as {}'s.",
            added.join(", "),
            provenance.image.distro
        ));
    }
    lacks
}

/// Resolve `target` to a provenance manifest path.
///
/// A path is taken as given. A recipe resolves to the manifest in its own output
/// directory — where a build on this machine published it — and a missing one is an
/// error naming the build that would write it, since there is nothing to describe yet.
///
/// The recipe form comes with the shared lock on its work directory, so that no build
/// replaces the documents while they are read.
fn locate(
    root: &ConfigRoot,
    target: &str,
    features: Vec<String>,
) -> Result<(PathBuf, Option<LockFile>)> {
    let as_path = Path::new(target);
    if target.ends_with(".provenance.toml") || as_path.is_file() {
        if !as_path.is_file() {
            return Err(format!("no provenance manifest at {target}").into());
        }
        return Ok((as_path.to_path_buf(), None));
    }
    // The same point resolution `build` and `reproduce` perform: a feature variant's
    // artifacts are named for the variant, so its SBOM must not be read from the base
    // recipe's document.
    let point = crate::config::build_point(target, features)?;
    let stem = point.artifact_stem();
    let work_dir = crate::workdir::work_dir_for(root, point.reference().as_str(), None);
    let reading = crate::workdir::lock_for_reading(&work_dir, false)?;
    let path = work_dir
        .join("artifacts")
        .join(format!("{stem}.provenance.toml"));
    if !path.is_file() {
        return Err(format!(
            "no provenance manifest at {} — an SBOM describes an image that exists, so \
             build one first (`boot2deb build {target}`) or pass the path to a \
             `.provenance.toml` shipped with an image.",
            path.display()
        )
        .into());
    }
    Ok((path, reading))
}

/// The artifact stem a published document's name starts with: `turing-rk1-forky` out of
/// `turing-rk1-forky.provenance.toml`. It is the start of every other file name of that
/// build, which is how the solved manifest beside it is found.
fn artifact_stem(path: &Path) -> Result<String> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("{} has no file name", path.display()))?;
    name.strip_suffix(".provenance.toml")
        .map(str::to_string)
        .ok_or_else(|| {
            format!(
                "{name} is not a published provenance manifest — those are named \
                 `<artifact-stem>.provenance.toml`, and the stem is what finds the solved \
                 package manifest beside it"
            )
            .into()
        })
}

/// The document's creation timestamp, RFC 3339 UTC.
///
/// `SOURCE_DATE_EPOCH` wins where it is set, which is what makes the output
/// byte-reproducible: everything else in the document is derived from the image's own
/// content, so the clock is the only thing that would make two runs differ. Without it
/// the wall clock is used, because both formats require the field and there is no
/// honest constant to substitute.
fn created() -> Result<String> {
    created_from(std::env::var("SOURCE_DATE_EPOCH").ok().as_deref())
}

/// [`created`] over an explicit `SOURCE_DATE_EPOCH` value, `None` where it is unset.
fn created_from(source_date_epoch: Option<&str>) -> Result<String> {
    let secs = match source_date_epoch {
        Some(value) => value.trim().parse::<u64>().map_err(|_| {
            format!("SOURCE_DATE_EPOCH is '{value}', which is not a whole number of seconds")
        })?,
        None => std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .map_err(|_| "the host clock is before the Unix epoch")?,
    };
    Ok(boot2deb_core::datetime::format_rfc3339(secs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_published_documents_stem_is_what_names_its_siblings() {
        assert_eq!(
            artifact_stem(Path::new("out/turing-rk1-forky.provenance.toml")).unwrap(),
            "turing-rk1-forky"
        );
        // A feature variant's stem contains the feature, which is the whole reason the
        // sibling manifest is found by stem rather than by directory: both documents
        // sit in one output directory.
        assert_eq!(
            artifact_stem(Path::new("h96-max-m9-forky+jellyfin.provenance.toml")).unwrap(),
            "h96-max-m9-forky+jellyfin"
        );
        let err = artifact_stem(Path::new("image.toml"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("provenance.toml"), "{err}");
    }

    /// A sibling document another build wrote is refused, naming the file and both digests.
    #[test]
    fn a_document_the_provenance_does_not_describe_is_refused() {
        let recorded = boot2deb_engine::blobs::sha256_hex(b"libc6 2.41\n");
        let path = Path::new("out/x.pkgs.lock");
        check_digest(path, "libc6 2.41\n", &recorded).unwrap();
        let err = check_digest(path, "libc6 2.42\n", &recorded)
            .unwrap_err()
            .to_string();
        assert!(err.contains("out/x.pkgs.lock"), "{err}");
        assert!(err.contains(&recorded), "{err}");
    }

    #[test]
    fn source_date_epoch_pins_the_only_field_the_image_does_not_determine() {
        // Every other field is derived from the image's content, so this is the one
        // input that decides whether two runs produce the same bytes.
        assert_eq!(
            created_from(Some("1767225600")).unwrap(),
            "2026-01-01T00:00:00Z"
        );
        let err = created_from(Some("not-a-number")).unwrap_err().to_string();
        assert!(err.contains("SOURCE_DATE_EPOCH"), "{err}");
        // With none set the wall clock is used, and it still parses as the shape both
        // formats require.
        let now = created_from(None).unwrap();
        assert!(now.ends_with('Z') && now.len() == 20, "{now}");
    }
}
