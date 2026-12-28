//! The packages the compile stages publish for the rootfs, the rules they are checked
//! against, and the record of every artifact a build emitted.
//!
//! The rootfs stage stands up a `[trusted=yes]` local apt repo from the `.deb`s the
//! compile stages produced. Its input set is what those stages published in the point's
//! artifact inventory ([`boot2deb_core::inventory`]) under the current lock, each file
//! checked against its recorded digest. It is never a scan of the output directory. A
//! stray, a half-written `.deb`, or one an earlier build left behind therefore cannot
//! become trusted apt input.

use crate::inventory;
use boot2deb_core::inventory::{role, InventoryFile, Stage};
use boot2deb_core::model::Arch;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Hold every package in `debs` to the package rules
/// ([`boot2deb_core::debcheck`]) for a build targeting `arch`.
///
/// Reads them all before deciding, so one failure reports every finding in every
/// package rather than the first.
///
/// # Errors
///
/// A package that breaks any rule, or one that cannot be read as a `.deb`. The message
/// lists each package with its findings, one per line under it.
pub(crate) fn check_packages(
    debs: &[PathBuf],
    arch: Arch,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut report = String::new();
    let mut failing = 0usize;
    for deb in debs {
        let name = deb
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| deb.display().to_string());
        match boot2deb_engine::debfile::check(deb, arch) {
            Ok(findings) if findings.is_empty() => continue,
            Ok(findings) => {
                failing += 1;
                report.push_str(&format!("\n  {name}"));
                for f in findings {
                    let at = f.path.map(|p| format!("{p}: ")).unwrap_or_default();
                    report.push_str(&format!("\n    {:<16} {at}{}", f.rule.id(), f.detail));
                }
            }
            Err(e) => {
                failing += 1;
                report.push_str(&format!("\n  {name}\n    unreadable: {e}"));
            }
        }
    }
    if failing == 0 {
        return Ok(());
    }
    Err(format!(
        "the package rules reject {failing} of the {} .deb(s) this build produced, so \
         none enters the local repository:{report}",
        debs.len()
    )
    .into())
}

/// One package a compile stage published, as the rootfs stage takes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StagedPackage {
    /// The stage that published it.
    pub(crate) stage: Stage,
    /// The inventory row it was published under, which the rootfs stage records among
    /// its inputs.
    pub(crate) row: InventoryFile,
    /// Its path in the output directory, once its bytes are the recorded ones.
    pub(crate) path: PathBuf,
}

/// The packages the compile `stages` published in `out_dir` under the lock whose digest
/// is `lock_sha256`: the rootfs stage's local repository, in stage order.
///
/// `stages` is every compile stage the build runs, and each one must have a current
/// entry listing at least one package. Every compile stage produces one, so an entry
/// with none is a record nothing should have written. A stage that is absent, or whose
/// entry belongs to another lock, is an error naming the stage to run, never a smaller
/// repository. Each file is checked against its recorded digest before anything trusts
/// it.
///
/// # Errors
///
/// The inventory cannot be read; a stage has no current entry or lists no package; a
/// package's bytes are not the recorded ones.
pub(crate) fn published_packages(
    out_dir: &Path,
    stem: &str,
    recipe: &str,
    lock_sha256: &str,
    stages: &[Stage],
) -> Result<Vec<StagedPackage>, Box<dyn std::error::Error>> {
    let recorded = inventory::load(out_dir, stem)?;
    let mut packages = Vec::new();
    for &stage in stages {
        let entry = inventory::current(&recorded, stage, lock_sha256, out_dir, recipe)?;
        let before = packages.len();
        for row in entry.files(role::PACKAGE) {
            packages.push(StagedPackage {
                stage,
                row: row.clone(),
                path: inventory::verified(out_dir, row)?,
            });
        }
        if packages.len() == before {
            return Err(format!(
                "the {} stage's entry in {} lists no package — run `boot2deb build {recipe} \
                 --stage {}`",
                stage.as_str(),
                out_dir.display(),
                stage.as_str()
            )
            .into());
        }
    }
    Ok(packages)
}

/// The package names the rootfs stage installs on top of the resolved set: the kernel
/// image the kernel stage published, and every package the kmod stage published.
///
/// Each name embeds a version the static config cannot name, the kernel release, so it
/// is taken from the built `.deb`. The kernel's headers package is in the repository and
/// is not installed. Which version a bare name resolves to is not a question here,
/// because each stage's entry contains only its last run's packages.
///
/// # Errors
///
/// The kernel stage published other than exactly one `linux-image-*` package.
pub(crate) fn installed_by_name(
    packages: &[StagedPackage],
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let names = |stage: Stage| -> Vec<String> {
        packages
            .iter()
            .filter(|p| p.stage == stage)
            .filter_map(|p| deb_package_name(&p.row.file))
            .collect()
    };
    let mut installed = Vec::new();
    if packages.iter().any(|p| p.stage == Stage::Kernel) {
        let images: Vec<String> = names(Stage::Kernel)
            .into_iter()
            .filter(|n| n.starts_with("linux-image-"))
            .collect();
        let [image] = images.as_slice() else {
            return Err(format!(
                "the kernel stage published {} linux-image package(s) ({}), where it builds \
                 exactly one — run the kernel stage again",
                images.len(),
                images.join(", ")
            )
            .into());
        };
        installed.push(image.clone());
    }
    installed.extend(names(Stage::Kmod));
    Ok(installed)
}

/// The package name of a `.deb` — its file name up to the first `_` (dpkg forbids `_`
/// in package names, so `<package>_<version>_<arch>.deb` splits unambiguously). `None`
/// for a path with no file name.
fn deb_package_name(deb: impl AsRef<Path>) -> Option<String> {
    deb.as_ref()
        .file_name()?
        .to_str()?
        .split_once('_')
        .map(|(name, _)| name.to_string())
}

/// Every artifact a build emitted, recorded off its event stream as it runs, for the
/// provenance manifest's `[[outputs]]`.
///
/// Fed from the build's own sink, so the rows name exactly the files the stages
/// announced, and a stage cannot write an output the record misses. Interior mutability,
/// because an event sink is handed only `&self`.
#[derive(Default)]
pub(crate) struct EmittedArtifacts {
    seen: std::cell::RefCell<Vec<(String, String, PathBuf)>>,
}

impl EmittedArtifacts {
    /// Note one event, keeping it when it announces an artifact.
    pub(crate) fn record(&self, event: &boot2deb_engine::event::Event) {
        if let boot2deb_engine::event::Event::Artifact { step, role, path } = event {
            self.seen
                .borrow_mut()
                .push((step.clone(), role.clone(), PathBuf::from(path)));
        }
    }

    /// The artifacts recorded so far as `[[outputs]]` rows, sized and hashed, sorted by
    /// file name. A file announced twice is one row, as its last announcement gives it.
    ///
    /// `per_image` has the paths that contain the image's first-boot password, which the
    /// image stage reports
    /// ([`Output::per_image`](boot2deb_core::outputs::Output::per_image)).
    pub(crate) fn rows(
        &self,
        per_image: &[PathBuf],
    ) -> Result<Vec<boot2deb_core::outputs::Output>, Box<dyn std::error::Error>> {
        let mut by_file = BTreeMap::new();
        for (step, role, path) in self.seen.borrow().iter() {
            let file = path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| format!("artifact {} has no file name", path.display()))?
                .to_string();
            by_file.insert(file, (step.clone(), role.clone(), path.clone()));
        }
        by_file
            .into_iter()
            .map(|(file, (step, role, path))| {
                let (size, sha256) = boot2deb_engine::blobs::sha256_file(&path)?;
                Ok(boot2deb_core::outputs::Output {
                    per_image: per_image.contains(&path),
                    step,
                    role,
                    file,
                    size,
                    sha256,
                })
            })
            .collect()
    }
}

/// The rootfs file manifest a provenance manifest's `[[outputs]]` names, read from `dir`,
/// or `None` when the build recorded none.
pub(crate) fn files_manifest(
    prov: &boot2deb_core::provenance::ProvenanceManifest,
    dir: &Path,
) -> Result<Option<boot2deb_core::files::FileManifest>, Box<dyn std::error::Error>> {
    let Some(row) = prov
        .outputs
        .iter()
        .find(|o| o.step == "image" && o.role == "files-manifest")
    else {
        return Ok(None);
    };
    let path = dir.join(&row.file);
    let bytes = std::fs::read(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    Ok(Some(
        boot2deb_core::files::FileManifest::parse(&bytes)
            .map_err(|e| format!("{}: {e}", path.display()))?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real arm64 package from the shipped tree, so the rules have a `.deb` to read.
    fn vendored_deb() -> PathBuf {
        crate::testsupport::repo_root()
            .path()
            .join("debs/libuavs3d1_1.2.89+deb14.20260831.0e20d2c.c411a33.70accd8_arm64.deb")
    }

    /// Write `name` into `out` with `bytes`, and its inventory row.
    fn package(out: &Path, name: &str, bytes: &[u8]) -> InventoryFile {
        let path = out.join(name);
        std::fs::write(&path, bytes).unwrap();
        inventory::hashed(&path, role::PACKAGE).unwrap()
    }

    /// Publish `rows` as `stage`'s entry under `lock`.
    fn publish(out: &Path, stage: Stage, lock: &str, rows: Vec<InventoryFile>) {
        inventory::publish(
            out,
            "p",
            boot2deb_core::inventory::StageEntry {
                stage,
                lock_sha256: lock.into(),
                finished: "2026-12-09T00:00:00Z".into(),
                layout: None,
                external_rootfs: false,
                first_boot_password: None,
                inputs: Vec::new(),
                artifacts: rows,
            },
        )
        .unwrap();
    }

    /// The repository is what the current entries list and nothing else: a stray `.deb`
    /// and an older kernel's packages beside them stay out, and the packages come back
    /// in stage order whatever order the stages published in.
    #[test]
    fn the_repository_is_the_current_entries_and_nothing_beside_them() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path();
        std::fs::write(out.join("evil_1.0_arm64.deb"), b"deb").unwrap();
        std::fs::write(
            out.join("linux-image-7.2.9-1-arm64_7.2.9-1_arm64.deb"),
            b"old",
        )
        .unwrap();
        let uboot = package(out, "u-boot-board_2026.10-1_arm64.deb", b"u");
        let image = package(out, "linux-image-7.3.8-1-arm64_7.3.8-1_arm64.deb", b"k");
        let headers = package(out, "linux-headers-7.3.8-1-arm64_7.3.8-1_arm64.deb", b"h");
        publish(out, Stage::Uboot, "l", vec![uboot.clone()]);
        publish(
            out,
            Stage::Kernel,
            "l",
            vec![image.clone(), headers.clone()],
        );

        let got = published_packages(out, "p", "b/f", "l", &[Stage::Kernel, Stage::Uboot]).unwrap();
        let files: Vec<&str> = got.iter().map(|p| p.row.file.as_str()).collect();
        assert_eq!(files, [&image.file, &headers.file, &uboot.file]);
        assert_eq!(got[2].stage, Stage::Uboot);
        assert_eq!(got[0].path, out.join(&image.file));

        // A stage the build does not run is not asked for, whatever it left behind.
        assert_eq!(
            published_packages(out, "p", "b/f", "l", &[Stage::Uboot])
                .unwrap()
                .len(),
            1
        );
        assert!(published_packages(out, "p", "b/f", "l", &[])
            .unwrap()
            .is_empty());
    }

    /// Each refusal says what to run: a stage with no entry, an entry of another lock,
    /// an entry that lists no package, and a package whose bytes changed.
    #[test]
    fn a_missing_stale_empty_or_changed_entry_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path();
        let err = published_packages(out, "p", "b/f", "l", &[Stage::Ffmpeg])
            .unwrap_err()
            .to_string();
        assert!(err.contains("--stage ffmpeg"), "{err}");

        let ffmpeg = package(out, "ffmpeg-rk_9.1-1_arm64.deb", b"f");
        publish(out, Stage::Ffmpeg, "old", vec![ffmpeg.clone()]);
        let err = published_packages(out, "p", "b/f", "l", &[Stage::Ffmpeg])
            .unwrap_err()
            .to_string();
        assert!(err.contains("different lock"), "{err}");

        publish(out, Stage::Ffmpeg, "l", Vec::new());
        let err = published_packages(out, "p", "b/f", "l", &[Stage::Ffmpeg])
            .unwrap_err()
            .to_string();
        assert!(err.contains("lists no package"), "{err}");

        publish(out, Stage::Ffmpeg, "l", vec![ffmpeg.clone()]);
        assert!(published_packages(out, "p", "b/f", "l", &[Stage::Ffmpeg]).is_ok());
        std::fs::write(out.join(&ffmpeg.file), b"F").unwrap();
        let err = published_packages(out, "p", "b/f", "l", &[Stage::Ffmpeg])
            .unwrap_err()
            .to_string();
        assert!(err.contains("changed after the build"), "{err}");
    }

    /// The kernel image and every module package are installed by name, and the
    /// headers, u-boot and media packages are only offered.
    #[test]
    fn the_kernel_image_and_the_module_packages_are_installed_by_name() {
        let staged = |stage, file: &str| StagedPackage {
            stage,
            row: InventoryFile {
                role: role::PACKAGE.into(),
                file: file.into(),
                size: 1,
                sha256: "a".repeat(64),
                disk: None,
            },
            path: PathBuf::from(file),
        };
        let packages = [
            staged(Stage::Kernel, "linux-image-7.3.8-1-arm64_7.3.8-1_arm64.deb"),
            staged(
                Stage::Kernel,
                "linux-headers-7.3.8-1-arm64_7.3.8-1_arm64.deb",
            ),
            staged(Stage::Kmod, "aic8800-modules-7.3.8-1-arm64_1_arm64.deb"),
            staged(Stage::Kmod, "aic8800-firmware_1_all.deb"),
            staged(Stage::Uboot, "u-boot-board_2026.10-1_arm64.deb"),
            staged(Stage::Ffmpeg, "ffmpeg-rk_9.1-1_arm64.deb"),
        ];
        assert_eq!(
            installed_by_name(&packages).unwrap(),
            [
                "linux-image-7.3.8-1-arm64",
                "aic8800-modules-7.3.8-1-arm64",
                "aic8800-firmware"
            ]
        );
        // A build that compiles no kernel installs no kernel by name.
        assert!(installed_by_name(&packages[4..]).unwrap().is_empty());
        // A kernel entry without exactly one image is a record to rebuild, not a guess.
        let err = installed_by_name(&packages[1..2]).unwrap_err().to_string();
        assert!(err.contains("0 linux-image"), "{err}");
    }

    /// The rules read every package before deciding, name each one they refuse, and
    /// hold a package to the build's architecture.
    #[test]
    fn a_package_the_rules_refuse_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path();
        let good = out.join("libuavs3d1_1.2.89_arm64.deb");
        std::fs::copy(vendored_deb(), &good).unwrap();
        check_packages(std::slice::from_ref(&good), Arch::Arm64).unwrap();
        let junk = out.join("junk_1.0_arm64.deb");
        std::fs::write(&junk, b"not an archive").unwrap();
        let err = check_packages(&[good.clone(), junk], Arch::Arm64)
            .unwrap_err()
            .to_string();
        assert!(err.contains("junk_1.0_arm64.deb"), "{err}");
        let err = check_packages(std::slice::from_ref(&good), Arch::Armv7)
            .unwrap_err()
            .to_string();
        assert!(err.contains("architecture"), "{err}");
    }

    /// The `[[outputs]]` rows are the artifact events and nothing else: sorted by file,
    /// one row per file however often it was announced, hashed from the bytes on disk,
    /// and marked per-image exactly where the image stage said so.
    #[test]
    fn outputs_are_the_announced_artifacts_hashed_once_each() {
        use boot2deb_engine::event::Event;
        let dir = tempfile::tempdir().unwrap();
        let deb = dir.path().join("linux-image.deb");
        let image = dir.path().join("board.img.xz");
        std::fs::write(&deb, b"abc").unwrap();
        std::fs::write(&image, b"image").unwrap();
        let artifact = |step: &str, role: &str, path: &Path| Event::Artifact {
            step: step.into(),
            role: role.into(),
            path: path.display().to_string(),
        };
        let emitted = EmittedArtifacts::default();
        emitted.record(&artifact("kernel", "image_deb", &deb));
        emitted.record(&artifact("image", "compressed", &image));
        emitted.record(&artifact("kernel", "image_deb", &deb));
        emitted.record(&Event::Error {
            step: "image".into(),
            context: "not an artifact".into(),
        });

        let rows = emitted.rows(std::slice::from_ref(&image)).unwrap();
        let files: Vec<&str> = rows.iter().map(|r| r.file.as_str()).collect();
        assert_eq!(files, ["board.img.xz", "linux-image.deb"]);
        assert!(rows[0].per_image && !rows[1].per_image);
        assert_eq!(rows[1].step, "kernel");
        assert_eq!(rows[1].size, 3);
        assert_eq!(
            rows[1].sha256,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
