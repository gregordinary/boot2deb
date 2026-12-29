//! Solved package manifests: the text form of a provisioner [`Plan`], and the
//! rootfs manifest's role as a reproducibility contract.
//!
//! A manifest is one `name version arch sha256` line per installed package, sorted.
//! Every sha256 is the one the signed archive records for that `.deb`, so the file
//! pins a package set by content rather than by name. Two trees are provisioned this
//! way and each writes one. They are the image's rootfs ([`crate::rootfs`]) and the
//! build sandbox's immutable base ([`crate::sandbox`]).
//!
//! **Manifest-as-input** applies to the rootfs manifest alone. Once it is committed
//! beside the lock, with its sha256 pinned in `RootfsPin.manifest_sha256`, a later
//! build verifies that a fresh solve reproduces it. Verification happens *after* the
//! solve: hash the freshly written manifest and compare it to the committed pin.
//!
//! A mismatch means the live mirror moved off the pinned package set. That is a real
//! reproducibility failure, so it is a hard error by default
//! ([`ManifestDrift`](EngineError::ManifestDrift)). The remediation is the captured
//! snapshot (`--snapshot pin`), or an explicit `--save-manifest` re-pin.
//!
//! The sandbox base's manifest is a *record* rather than a contract. It states what
//! the toolchain that compiled the target `.deb`s was, and nothing verifies a later
//! solve against it.
//!
//! [`digest`] and [`verify_reproduced`] are pure, so the contract is testable
//! without a bootstrap. The text form itself lives in [`boot2deb_core::manifest`].
//! The writer here and every reader of a written manifest therefore share one
//! definition of what the bytes are.

use crate::blobs::sha256_hex;
use crate::error::EngineError;
use boot2deb_core::manifest::{render, Moved, Package};
use ferroday_cage::provision::debian::Plan;
use ferroday_cage::provision::digest::Algorithm;
use std::path::Path;

/// How many offenders [`EngineError::ManifestIncomplete`] lists.
const INCOMPLETE_SAMPLE: usize = 5;

/// Project a resolved plan onto manifest packages, in the plan's own order.
///
/// The plan *is* the installed set, resolved through the same path the provisioner
/// installs. It contains the digest each `.deb` is installed against: the SHA-256 the
/// archive records for it, or a SHA-512 where the archive records that alone. A
/// manifest therefore needs neither a dpkg-status parse nor an in-bootstrap hash hook.
///
/// # Errors
///
/// [`EngineError::ManifestIncomplete`] when the archive records no SHA-256 for some
/// package. A manifest line states a SHA-256, so such a package cannot be pinned by
/// it. Debian's and Ubuntu's released suites record one for every package.
pub fn packages(plan: &Plan) -> Result<Vec<Package>, EngineError> {
    let mut unpinned = Vec::new();
    let packages = plan
        .packages
        .iter()
        .filter_map(|p| {
            if p.digest.algorithm() != Algorithm::Sha256 {
                unpinned.push(format!("{} {} {}", p.name, p.version, p.architecture));
                return None;
            }
            Some(Package {
                name: p.name.clone(),
                version: p.version.clone(),
                architecture: p.architecture.clone(),
                sha256: p.digest.hex().to_string(),
            })
        })
        .collect();
    if unpinned.is_empty() {
        Ok(packages)
    } else {
        Err(EngineError::ManifestIncomplete {
            count: unpinned.len(),
            sample: unpinned
                .into_iter()
                .take(INCOMPLETE_SAMPLE)
                .collect::<Vec<_>>()
                .join(", "),
        })
    }
}

/// Write `plan` as a manifest at `out`, creating the parent directory, and return
/// the number of packages written.
pub fn write(header: &str, plan: &Plan, out: &Path) -> Result<usize, EngineError> {
    let packages = packages(plan)?;
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent).map_err(|s| EngineError::io(parent, s))?;
    }
    std::fs::write(out, render(header, &packages)).map_err(|s| EngineError::io(out, s))?;
    Ok(packages.len())
}

/// sha256 of a manifest file's exact bytes — the identity `RootfsPin.manifest_sha256`
/// pins. The rootfs node writes canonically-sorted manifest content, so this
/// digest is stable across builds that solve the same package set.
pub fn digest(path: &Path) -> Result<String, EngineError> {
    let bytes = std::fs::read(path).map_err(|s| EngineError::io(path, s))?;
    Ok(sha256_hex(&bytes))
}

/// Verify that a freshly-solved manifest reproduces the committed pin. `expected`
/// is the lock's `manifest_sha256`, and `actual` is the fresh solve's [`digest`]. A
/// mismatch is [`ManifestDrift`](EngineError::ManifestDrift), meaning the mirror no
/// longer serves the pinned package set.
pub fn verify_reproduced(expected: &str, actual: &str) -> Result<(), EngineError> {
    if expected == actual {
        Ok(())
    } else {
        Err(EngineError::ManifestDrift {
            expected: expected.to_string(),
            actual: actual.to_string(),
        })
    }
}

/// Read a document that another one pins by its sha256: a solved package manifest, a plan
/// or an app's NuGet set. `expected` is the digest the lock or the provenance manifest
/// states.
///
/// Every reader of a pinned document goes through here or [`read_verified`], so none
/// describes one build with another build's file.
///
/// # Errors
///
/// [`EngineError::Io`] when the file cannot be read, and
/// [`EngineError::RecordedFileMismatch`] when its bytes are not the ones recorded.
pub fn read_recorded(path: &Path, expected: &str) -> Result<String, EngineError> {
    let text = std::fs::read_to_string(path).map_err(|s| EngineError::io(path, s))?;
    let actual = sha256_hex(text.as_bytes());
    if actual != expected {
        return Err(EngineError::RecordedFileMismatch {
            path: path.display().to_string(),
            expected: expected.to_string(),
            actual,
        });
    }
    Ok(text)
}

/// The packages of the solved manifest at `path`, whose bytes are `expected`'s.
///
/// # Errors
///
/// Those of [`read_recorded`], and [`EngineError::Config`] when the file does not parse.
pub fn read_verified(path: &Path, expected: &str) -> Result<Vec<Package>, EngineError> {
    let text = read_recorded(path, expected)?;
    Ok(boot2deb_core::manifest::parse(
        &text,
        &path.display().to_string(),
    )?)
}

/// What a tree's recorded manifest contains that a fresh solve no longer gives, and the
/// reverse. Empty when the record still describes what the archive would resolve now.
///
/// A base sandbox's manifest is a *record* of what a bootstrap installed. A record
/// stays true about the past however far the archive moves on. What it cannot say is
/// whether the tree it sits beside is still the tree the current archive would
/// produce. Answering that is what keeps a reused base from being one the archive has
/// since left behind. See [`ensure`](crate::sandbox) on the build sandbox base.
///
/// Compared as package sets rather than as bytes, so the answer is a list a report can
/// name rather than a pair of digests. Unlike [`verify_reproduced`], a difference
/// here is not a failure. The caller's remedy is to re-provision rather than to stop.
///
/// # Errors
///
/// [`EngineError::Io`] if the manifest cannot be read, and [`EngineError::Config`] if
/// it does not parse. A manifest that cannot be read is not evidence that the tree is
/// current.
pub fn diverged(recorded: &Path, solved: &[Package]) -> Result<Vec<Moved>, EngineError> {
    let text = std::fs::read_to_string(recorded).map_err(|s| EngineError::io(recorded, s))?;
    let held = boot2deb_core::manifest::parse(&text, &recorded.display().to_string())?;
    Ok(boot2deb_core::manifest::moved(&held, solved))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A plan document of one archive and the given package stanzas, each a
    /// `(name, digest field)` pair such as `("bash", "SHA256: …")`.
    fn plan_of(packages: &[(&str, String)]) -> Plan {
        let mut document = format!(
            "Format: ferroday-cage-plan 3\n\
             Kind: whole-root\n\
             Suite: forky\n\
             Architecture: arm64\n\
             \n\
             Archive: 0\n\
             Mirror: https://deb.debian.org/debian\n\
             Suite: forky\n\
             Components: main\n\
             Release-SHA256: {}\n\
             Signed-By:\n\
             Signing-Key:\n",
            "0".repeat(64)
        );
        for (name, digest) in packages {
            document.push_str(&format!(
                "\nPackage: {name}\n\
                 Version: 1\n\
                 Architecture: arm64\n\
                 {digest}\n\
                 Filename: pool/main/{name}_1_arm64.deb\n\
                 Archive: 0\n"
            ));
        }
        Plan::parse_document(&document).expect("the document is well-formed")
    }

    #[test]
    fn a_package_is_pinned_by_the_sha256_its_archive_records() {
        let sha256 = "ab".repeat(32);
        let plan = plan_of(&[("bash", format!("SHA256: {sha256}"))]);
        let packages = packages(&plan).unwrap();
        assert_eq!(packages, [pkg("bash", "1", &sha256)]);
    }

    /// A manifest line states a SHA-256, so a package its archive records only a
    /// SHA-512 for is reported as unpinned rather than written under the wrong algorithm.
    #[test]
    fn a_package_its_archive_records_no_sha256_for_is_refused_by_name() {
        let plan = plan_of(&[
            ("bash", format!("SHA256: {}", "ab".repeat(32))),
            ("dash", format!("SHA512: {}", "cd".repeat(64))),
        ]);
        match packages(&plan) {
            Err(EngineError::ManifestIncomplete { count, sample }) => {
                assert_eq!(count, 1);
                assert_eq!(sample, "dash 1 arm64");
            }
            other => panic!("expected ManifestIncomplete, got {other:?}"),
        }
    }

    #[test]
    fn digest_hashes_file_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("m.pkgs.lock");
        std::fs::write(&f, b"libc6 2.41-1 arm64 aaaa\n").unwrap();
        // Same bytes as sha256_hex over the content.
        assert_eq!(
            digest(&f).unwrap(),
            sha256_hex(b"libc6 2.41-1 arm64 aaaa\n")
        );
    }

    /// Write a manifest holding `rows` of `name version arch sha256`.
    fn recorded(dir: &std::path::Path, rows: &[&str]) -> std::path::PathBuf {
        let f = dir.join("base.pkgs");
        std::fs::write(
            &f,
            format!("# Solved base package manifest.\n{}\n", rows.join("\n")),
        )
        .unwrap();
        f
    }

    fn pkg(name: &str, version: &str, sha256: &str) -> Package {
        Package {
            name: name.into(),
            version: version.into(),
            architecture: "arm64".into(),
            sha256: sha256.into(),
        }
    }

    #[test]
    fn a_record_the_archive_still_agrees_with_has_not_diverged() {
        let tmp = tempfile::tempdir().unwrap();
        let f = recorded(
            tmp.path(),
            &["libc6 2.42-17 arm64 aaaa", "bash 5.2 arm64 bbbb"],
        );
        // The fresh solve in resolution order, which is not the file's sorted order —
        // an empty answer must not depend on how the resolver happened to list them.
        let solved = [pkg("bash", "5.2", "bbbb"), pkg("libc6", "2.42-17", "aaaa")];
        assert!(diverged(&f, &solved).unwrap().is_empty());
    }

    #[test]
    fn a_base_the_archive_moved_past_names_what_moved() {
        // One directory name, two different libc6.
        let tmp = tempfile::tempdir().unwrap();
        let f = recorded(tmp.path(), &["libc6 2.42-17 arm64 aaaa"]);
        let solved = [pkg("libc6", "2.43-3", "cccc")];
        let moved = diverged(&f, &solved).unwrap();
        assert_eq!(
            moved.iter().map(|m| m.describe()).collect::<Vec<_>>(),
            ["libc6:arm64 2.42-17 -> 2.43-3"]
        );
    }

    #[test]
    fn an_unreadable_record_errors_rather_than_reading_as_current() {
        // An empty answer means "this tree is what the archive would give now". A
        // manifest that cannot be read is not evidence of that, so it must not
        // produce one — silently reusing an unverifiable base is the skew itself.
        let tmp = tempfile::tempdir().unwrap();
        assert!(diverged(&tmp.path().join("absent.pkgs"), &[]).is_err());

        let bad = tmp.path().join("bad.pkgs");
        std::fs::write(&bad, b"libc6 2.42-17 arm64\n").unwrap();
        assert!(diverged(&bad, &[]).is_err());
    }

    /// A manifest is read only when its bytes are the recorded ones, whether or not the
    /// other bytes would parse.
    #[test]
    fn a_manifest_other_than_the_recorded_one_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let f = recorded(tmp.path(), &["libc6 2.42-17 arm64 aaaa"]);
        let sha256 = digest(&f).unwrap();
        assert_eq!(
            read_verified(&f, &sha256).unwrap(),
            [pkg("libc6", "2.42-17", "aaaa")]
        );
        recorded(tmp.path(), &["libc6 2.43-3 arm64 cccc"]);
        let err = read_verified(&f, &sha256).unwrap_err();
        assert!(
            matches!(&err, EngineError::RecordedFileMismatch { expected, .. } if *expected == sha256),
            "{err}"
        );
        assert!(matches!(
            read_verified(&tmp.path().join("absent"), &sha256),
            Err(EngineError::Io { .. })
        ));
    }

    #[test]
    fn reproduced_manifest_passes_and_drift_errors() {
        verify_reproduced("abc123", "abc123").unwrap();
        match verify_reproduced("abc123", "def456") {
            Err(EngineError::ManifestDrift { expected, actual }) => {
                assert_eq!(expected, "abc123");
                assert_eq!(actual, "def456");
            }
            other => panic!("expected ManifestDrift, got {other:?}"),
        }
    }
}
