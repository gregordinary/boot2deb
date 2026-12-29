//! Render both SBOM formats from the *shipped* RK1 configuration and write them to
//! `target/sbom/`, where CI validates them against the published JSON schemas.
//!
//! An integration test rather than a unit one for two reasons. It composes only the
//! public API — resolve a recipe, read its lock and a solved manifest, assemble a
//! provenance manifest, render — which is the same path a build takes, so a document
//! that renders here is one a build would produce rather than one a hand-written
//! fixture allows. And the schema check needs the documents on disk, so something has
//! to write them.
//!
//! The solved manifest is `tests/fixtures/turing-rk1-media-accel-forky.pkgs.lock`, the
//! one a build of this recipe published. A recipe's lock does not pin its solved set,
//! since a testing suite moves daily, so the real package set this test needs is kept
//! here as a fixture.
//!
//! The unit tests beside each renderer assert the *content*: which fields contain what,
//! how identifiers are formed, what the relationship graph claims. This asserts the
//! documents exist, describe the real package set, and are valid JSON; the schema
//! conformance check is the CI step that reads what this writes.

use boot2deb_core::model::Overrides;
use boot2deb_core::provenance::{assemble, BuildFacts};
use boot2deb_core::sbom::{cyclonedx, spdx, Sbom};
use boot2deb_core::testsupport::{build_facts, repo_dir, repo_root};
use boot2deb_core::{manifest, resolve_recipe, BuildPoint};
use std::collections::BTreeSet;
use std::path::PathBuf;

/// The recipe rendered: the media-accel RK1, which is the build point that exercises
/// every optional section at once — a compiled kernel with a patch series, a compiled
/// u-boot, the media-accel source trees, and rkbin blobs.
const RECIPE: &str = "turing-rk1/media-accel-forky";

/// Where the rendered documents land for the CI schema check. A fixed path under the
/// workspace's `target/` rather than `CARGO_TARGET_TMPDIR`, whose per-run name the
/// workflow could not address.
fn out_dir() -> PathBuf {
    let dir = repo_dir().join("target/sbom");
    std::fs::create_dir_all(&dir).expect("create the output directory");
    dir
}

#[test]
fn both_formats_render_from_the_shipped_configuration() {
    let root = repo_root();
    let build = resolve_recipe(&root, RECIPE, &Overrides::default()).expect("the recipe resolves");
    let lock = root
        .lock(&BuildPoint::parse(RECIPE).unwrap())
        .expect("its lock is committed");

    // A solved manifest a build of this recipe published — a real package set of
    // nearly 300, so the documents are exercised against the versions and digests
    // Debian actually serves rather than against two invented rows.
    let pin = lock.rootfs.as_ref().expect("an image build pins a rootfs");
    let manifest_path = boot2deb_core::testsupport::repo_dir()
        .join("crates/core/tests/fixtures/turing-rk1-media-accel-forky.pkgs.lock");
    let text = std::fs::read_to_string(&manifest_path).expect("the fixture manifest exists");
    let packages = manifest::parse(&text, &manifest_path.display().to_string()).expect("it parses");
    assert!(
        packages.len() > 100,
        "the shipped manifest should be a real package set, got {}",
        packages.len()
    );

    let image = build
        .as_image()
        .expect("the shipped media-accel recipe builds an image");
    let provenance = assemble(
        image,
        &lock,
        &BuildFacts {
            manifest_sha256: pin.manifest_sha256.as_deref().unwrap_or(&"0".repeat(64)),
            package_count: packages.len(),
            archives: &[],
            ..build_facts()
        },
    );
    // Source attribution comes from the published plan, which this test has no build to
    // produce — so the empty plan is exercised here, which is also what an image handed
    // over without its plan produces. The populated case is a unit test beside the
    // model, where the assertion is about content rather than about the documents
    // existing.
    let sbom = Sbom::from_provenance(
        &provenance,
        &packages,
        &[],
        // This recipe compiles no app, so it has no NuGet sidecar.
        &[],
        "turing-rk1-media-accel-forky",
        // Fixed, so re-running writes byte-identical documents — the property the
        // `SOURCE_DATE_EPOCH` path exists to give a real run.
        "2026-01-01T00:00:00Z",
    );

    // Every package is in the document, plus the image, the source pins and the blobs —
    // a renderer that dropped a component would still produce valid JSON.
    assert!(sbom.components.len() > packages.len());

    let dir = out_dir();
    let spdx = serde_json::to_string_pretty(&spdx::Document::render(&sbom)).expect("SPDX renders");
    let cdx =
        serde_json::to_string_pretty(&cyclonedx::Bom::render(&sbom)).expect("CycloneDX renders");
    std::fs::write(dir.join("spdx.json"), &spdx).expect("write the SPDX document");
    std::fs::write(dir.join("cyclonedx.json"), &cdx).expect("write the CycloneDX document");

    // Both parse back as JSON, and each lists the package set — the minimum the CI
    // schema check builds on.
    for (name, text) in [("spdx", &spdx), ("cyclonedx", &cdx)] {
        let value: serde_json::Value = serde_json::from_str(text).expect("valid JSON");
        assert!(
            text.contains("libc6"),
            "{name} should name the packages it describes"
        );
        assert!(value.is_object());
    }
    check_spdx(&serde_json::from_str(&spdx).unwrap());
    check_cyclonedx(&serde_json::from_str(&cdx).unwrap());
}

/// The objects under `key`.
fn rows<'a>(doc: &'a serde_json::Value, key: &str) -> &'a [serde_json::Value] {
    doc[key]
        .as_array()
        .unwrap_or_else(|| panic!("{key} is an array"))
}

/// Whether `value` is one of the strings `allowed`, or absent where `optional`.
fn one_of(value: &serde_json::Value, optional: bool, allowed: &[&str]) {
    match value.as_str() {
        Some(v) => assert!(allowed.contains(&v), "{v} is not one of {allowed:?}"),
        None => assert!(optional && value.is_null(), "{value} is not a string"),
    }
}

/// A package URL names a vendor for a `deb`, and its version and qualifiers are encoded.
fn check_purl(purl: &str) {
    let rest = purl.strip_prefix("pkg:").expect("a purl starts with pkg:");
    let (path, qualifiers) = rest.split_once('?').unwrap_or((rest, ""));
    let (path, version) = path.rsplit_once('@').expect("a purl with a version");
    let parts: Vec<&str> = path.split('/').collect();
    match parts[0] {
        "deb" => assert_eq!(parts.len(), 3, "{purl}"),
        "generic" | "nuget" => assert_eq!(parts.len(), 2, "{purl}"),
        other => panic!("unexpected purl type {other}: {purl}"),
    }
    for text in parts.iter().copied().chain([version]) {
        assert!(!text.is_empty(), "{purl}");
        assert!(!text.contains([':', '+', ' ']), "{purl}");
    }
    if parts[0] == "deb" {
        assert!(qualifiers.starts_with("arch="), "{purl}");
    }
}

/// The rules of the SPDX 2.3 schema that these documents can break: the ids and the
/// references between them, the enumerated values and the digest lengths.
fn check_spdx(doc: &serde_json::Value) {
    let mut ids = BTreeSet::from(["SPDXRef-DOCUMENT"]);
    for p in rows(doc, "packages") {
        let id = p["SPDXID"].as_str().expect("an id");
        let body = id.strip_prefix("SPDXRef-").expect("an SPDXRef id");
        assert!(body
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.'));
        assert!(ids.insert(id), "{id} is used twice");
        assert!(!p["name"].as_str().expect("a name").is_empty());
        let location = p["downloadLocation"].as_str().expect("a location");
        assert!(
            location == "NOASSERTION" || location.contains("://"),
            "{location}"
        );
        for sum in p["checksums"].as_array().into_iter().flatten() {
            one_of(&sum["algorithm"], false, &["SHA256", "SHA512"]);
            let digits = if sum["algorithm"] == "SHA256" {
                64
            } else {
                128
            };
            assert_eq!(sum["checksumValue"].as_str().unwrap().len(), digits);
        }
        for r in p["externalRefs"].as_array().into_iter().flatten() {
            assert_eq!(r["referenceCategory"], "PACKAGE-MANAGER");
            assert_eq!(r["referenceType"], "purl");
            check_purl(r["referenceLocator"].as_str().unwrap());
        }
    }
    for r in rows(doc, "relationships") {
        one_of(
            &r["relationshipType"],
            false,
            &["DESCRIBES", "CONTAINS", "GENERATED_FROM"],
        );
        for end in ["spdxElementId", "relatedSpdxElement"] {
            assert!(ids.contains(r[end].as_str().unwrap()), "dangling: {r}");
        }
    }
}

/// The rules of the CycloneDX 1.6 schema that these documents can break: unique refs that
/// resolve, the enumerated values and the digest lengths.
fn check_cyclonedx(doc: &serde_json::Value) {
    let image = &doc["metadata"]["component"];
    let mut refs = BTreeSet::from([image["bom-ref"].as_str().expect("a ref")]);
    for c in rows(doc, "components") {
        let id = c["bom-ref"].as_str().expect("a ref");
        assert!(refs.insert(id), "{id} is used twice");
        assert!(!c["name"].as_str().expect("a name").is_empty());
        one_of(&c["type"], false, &["library", "file"]);
        one_of(&c["scope"], true, &["required", "optional", "excluded"]);
        if let Some(purl) = c["purl"].as_str() {
            check_purl(purl);
        }
        for h in c["hashes"].as_array().into_iter().flatten() {
            one_of(&h["alg"], false, &["SHA-256", "SHA-512"]);
            let digits = if h["alg"] == "SHA-256" { 64 } else { 128 };
            assert_eq!(h["content"].as_str().unwrap().len(), digits);
        }
        for r in c["externalReferences"].as_array().into_iter().flatten() {
            one_of(&r["type"], false, &["vcs", "distribution"]);
        }
    }
    for d in rows(doc, "dependencies") {
        assert!(refs.contains(d["ref"].as_str().unwrap()));
        for on in rows(d, "dependsOn") {
            assert!(refs.contains(on.as_str().unwrap()), "dangling: {on}");
        }
    }
}
