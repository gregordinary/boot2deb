//! The checks that read what a build recorded. These are its build record, the documents
//! beside the image, the committed outputs and the packages the rootfs was made from.

use super::{fact, Check};
use crate::inventory;
use crate::published::PublishedImage;
use boot2deb_core::buildrecord::{record_name, BuildRecord};
use boot2deb_core::inventory::{role, InventoryFile, Stage};
use boot2deb_core::outputs::{CommittedOutputs, Output, Verdict};
use boot2deb_core::provenance::ProvenanceManifest;
use boot2deb_engine::rootfs::PublishedPlan;
use std::path::Path;

/// Whether the record beside the artifacts in `dir` says that the newest build of the
/// point was a whole build that succeeded ([`BuildRecord::vouches_for_image`]).
pub(super) fn build_record(dir: &Path, stem: &str) -> Result<String, String> {
    let path = dir.join(record_name(stem));
    let text = std::fs::read_to_string(&path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            format!(
                "no {} — nothing records which build wrote this directory, so nothing \
                 here can be vouched for; build the point again",
                path.display()
            )
        } else {
            format!("cannot read {} ({e})", path.display())
        }
    })?;
    let record = BuildRecord::from_toml_str(&text, &path.display().to_string())
        .map_err(|e| e.to_string())?;
    record.vouches_for_image()?;
    let finished = record.finished.as_deref();
    Ok(format!(
        "the newest whole build succeeded, finished {}",
        finished.unwrap_or("at an unrecorded time")
    ))
}

/// Whether the provenance manifest and the plan describe the image in `row` and each
/// other.
pub(super) fn provenance(
    prov: &ProvenanceManifest,
    row: &InventoryFile,
    plan: &PublishedPlan,
) -> Vec<Check> {
    // 2. Its record of the build's outputs has the artifact, with the digest the
    //    inventory has.
    let recorded = match prov.outputs.iter().find(|o| o.file == row.file) {
        Some(o) if o.sha256 == row.sha256 => {
            Ok("records this artifact with the same digest".to_string())
        }
        Some(o) => Err(format!(
            "records {} with sha256 {}, and the artifact is {}",
            row.file, o.sha256, row.sha256
        )),
        None => Err(format!("does not record {} among its outputs", row.file)),
    };

    // 3. The plan has packages, and it is the document the provenance describes.
    let packages = format!(
        "{} packages from {} archive(s)",
        plan.packages.len(),
        plan.archives.len()
    );
    let packages = if plan.packages.is_empty() {
        Err(packages)
    } else {
        Ok(packages)
    };
    let digest = if plan.sha256 == prov.rootfs.plan_sha256 {
        Ok("matches the provenance record".to_string())
    } else {
        Err(format!(
            "{} != recorded {}",
            plan.sha256, prov.rootfs.plan_sha256
        ))
    };

    // 4. The archive rows: the mirror and the build's own pool at least.
    let rows = format!("{} rows", prov.archives.len());
    let rows = if prov.archives.len() >= 2 {
        Ok(rows)
    } else {
        Err(rows)
    };
    let pool = match prov.archives.iter().find(|a| a.local) {
        None => Err("no `local = true` row".to_string()),
        Some(p) if p.mirror.is_some() => Err(
            "the pool contains a mirror URL — a build-host path is not portable provenance"
                .to_string(),
        ),
        Some(_) => Ok("local = true, no mirror URL".to_string()),
    };
    vec![
        fact("provenance", recorded),
        fact("plan", packages),
        fact("plan sha256", digest),
        fact("[[archives]]", rows),
        fact("pool row", pool),
    ]
}

/// Whether every package that the rootfs stage recorded among its inputs is the recorded
/// bytes and follows the package rules. A rootfs that recorded no package, in a build that
/// compiles, fails: a compiled kernel or bootloader that never reached the image's
/// repository is what this exists to catch.
pub(super) fn packages(built: &PublishedImage) -> Result<String, String> {
    let taken = || -> super::Result<usize> {
        let paths = built
            .entry(Stage::Rootfs)?
            .inputs
            .iter()
            .filter(|f| f.role == role::PACKAGE)
            .map(|f| inventory::verified(&built.out_dir, f))
            .collect::<super::Result<Vec<_>>>()?;
        if paths.is_empty() {
            return Err(format!(
                "the rootfs stage recorded no package it took from the build's own \
                 stages — run `boot2deb build {}`",
                built.pinned.reference
            )
            .into());
        }
        crate::artifacts::check_packages(&paths, built.pinned.build.arch)?;
        Ok(paths.len())
    };
    let count = taken().map_err(|e| e.to_string())?;
    Ok(format!(
        "{count} package(s) the rootfs was built from, each the recorded bytes and \
         within the package rules"
    ))
}

/// Compare the files in `dir` with the committed record at `path`, for the host
/// architecture that built them.
///
/// # Errors
///
/// The outer error is a record or a file that cannot be read.
pub(super) fn committed_outputs(
    path: &Path,
    host_arch: &str,
    dir: &Path,
) -> super::Result<Result<String, String>> {
    let committed = CommittedOutputs::from_toml_str(
        &std::fs::read_to_string(path)?,
        &path.display().to_string(),
    )?;
    let found = found_outputs(&committed, host_arch, dir)?;
    Ok(judge_outputs(&committed, host_arch, &found))
}

/// The files `committed` names for `host_arch`, as they are in `dir`: each one present,
/// hashed. A file that is absent is left out, which the check reports as not written.
fn found_outputs(
    committed: &CommittedOutputs,
    host_arch: &str,
    dir: &Path,
) -> super::Result<Vec<Output>> {
    let mut found = Vec::new();
    for c in committed.hosts.get(host_arch).into_iter().flatten() {
        let path = dir.join(&c.file);
        if !path.is_file() {
            continue;
        }
        let (size, sha256) = boot2deb_engine::blobs::sha256_file(&path)?;
        found.push(Output {
            size,
            sha256,
            ..c.clone()
        });
    }
    Ok(found)
}

/// Hold `outputs` to the record `committed` has for the host that built them.
///
/// Passes when the record has no entry for `host_arch`, and says so, because a record from
/// one host says nothing about another's bytes. Otherwise it fails on any output that
/// differs or is missing, and lists the first few.
fn judge_outputs(
    committed: &CommittedOutputs,
    host_arch: &str,
    outputs: &[Output],
) -> Result<String, String> {
    let Some(judged) = committed.check(host_arch, outputs) else {
        let hosts: Vec<&str> = committed.hosts.keys().map(String::as_str).collect();
        return Ok(format!(
            "recorded for {} only, and this build ran on {host_arch}, so not compared",
            hosts.join(", ")
        ));
    };
    let failures: Vec<String> = judged
        .outputs
        .iter()
        .filter(|o| o.verdict.is_failure())
        .map(|o| match &o.verdict {
            Verdict::Differs { detail } => format!("{} ({detail})", o.file),
            _ => format!("{} (not written)", o.file),
        })
        .collect();
    if failures.is_empty() {
        return Ok(format!(
            "{} outputs byte-identical to the record for {host_arch}",
            judged.outputs.len()
        ));
    }
    let shown = failures.len().min(3);
    let mut detail = format!(
        "{} of {} differ from the record for {host_arch}: {}",
        failures.len(),
        judged.outputs.len(),
        failures[..shown].join("; ")
    );
    if failures.len() > shown {
        detail.push_str(&format!("; and {} more", failures.len() - shown));
    }
    Err(detail)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn out(file: &str, sha: char) -> Output {
        Output {
            step: "kernel".into(),
            role: "image_deb".into(),
            file: file.into(),
            size: 1,
            sha256: sha.to_string().repeat(64),
            per_image: false,
        }
    }

    /// A directory is vouched for by the record of a whole build that succeeded, and by
    /// nothing less.
    #[test]
    fn the_build_record_vouches_only_for_a_whole_build_that_succeeded() {
        let tmp = tempfile::tempdir().unwrap();
        let write = |record: BuildRecord| {
            std::fs::write(tmp.path().join("p.build.toml"), record.to_toml().unwrap()).unwrap()
        };
        // No record: nothing says which build wrote the directory.
        let none = build_record(tmp.path(), "p");
        assert!(none.is_err_and(|why| why.contains("no ")));

        let started = || BuildRecord::started("d/p", "all", "2026-10-08T12:00:00Z".into());
        write(started().ended("2026-10-08T13:00:00Z".into(), None));
        let ok = build_record(tmp.path(), "p");
        assert!(ok.is_ok_and(|found| found.contains("2026-10-08T13:00:00Z")));

        write(started().ended(
            "2026-10-08T12:10:00Z".into(),
            Some("u-boot: make failed".into()),
        ));
        let failed = build_record(tmp.path(), "p");
        assert!(failed.is_err_and(|why| why.contains("make failed")));

        write(BuildRecord::started("d/p", "kernel", "t".into()).ended("t".into(), None));
        assert!(build_record(tmp.path(), "p").is_err());

        std::fs::write(tmp.path().join("p.build.toml"), "not = [toml").unwrap();
        assert!(build_record(tmp.path(), "p").is_err());
    }

    /// The check passes on the recorded bytes, fails naming a moved output, and passes a
    /// build from a host the record does not cover, saying why it compared nothing.
    #[test]
    fn the_committed_outputs_check_names_what_moved_and_skips_other_hosts() {
        let mut record = CommittedOutputs::default();
        record.record("x86_64", &[out("kernel.deb", 'a'), out("rootfs.tar", 'b')]);

        let same = judge_outputs(
            &record,
            "x86_64",
            &[out("kernel.deb", 'a'), out("rootfs.tar", 'b')],
        );
        assert!(same.is_ok(), "{same:?}");

        let moved = judge_outputs(
            &record,
            "x86_64",
            &[out("kernel.deb", 'f'), out("rootfs.tar", 'b')],
        );
        let moved = moved.unwrap_err();
        assert!(moved.starts_with("1 of 2 differ"), "{moved}");
        assert!(moved.contains("kernel.deb"), "{moved}");

        let other = judge_outputs(&record, "aarch64", &[out("kernel.deb", 'f')]);
        assert!(other.is_ok_and(|found| found.contains("recorded for x86_64 only")));
    }
}
