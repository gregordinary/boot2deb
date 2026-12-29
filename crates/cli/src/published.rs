//! A finished build, as the commands that follow it find it: the point's image through its
//! artifact inventory, and the documents published beside it.
//!
//! `press`, `try` and `verify-image` all start from one image. They must agree on which
//! image that is, so all three load it as a [`PublishedImage`]. The rules it applies are:
//!
//! - The lock is one that the config still matches ([`Staleness::Enforce`]).
//! - Each file belongs to that lock and has the bytes its build recorded
//!   ([`crate::inventory`]). A file is never taken because of its name.
//! - The build point is resolved with the layout and the size that the image was built
//!   with. An image from `build --layout` or `build --image-size` needs no flag here.
//!
//! `sbom` and `size` read one document and need no lock file. They find it with
//! [`locate`].

use crate::args::{DirArgs, FeatureArgs};
use crate::config::{PinnedBuild, Staleness};
use crate::inventory;
use crate::workdir::{lock_for_reading, WorkDir};
use boot2deb_core::inventory::{DiskDigest, Inventory, InventoryFile, Stage, StageEntry};
use boot2deb_core::model::{Overrides, PasswordRecord};
use boot2deb_core::press::ArtifactRole;
use boot2deb_core::provenance::ProvenanceManifest;
use boot2deb_core::{published, resolve_recipe, BuildPoint, ConfigRoot};
use boot2deb_engine::image::ImageIdentity;
use boot2deb_engine::lockfile::LockFile;
use std::path::{Path, PathBuf};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// How much of a file is checked against its inventory record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Check {
    /// Its size. For a run that writes nothing, or one that hashes the bytes as it reads
    /// them.
    Size,
    /// Its size and its sha256, which reads the whole file.
    Digest,
}

/// A build point whose artifacts a command reads, with the inventory that lists them.
pub(crate) struct PublishedImage {
    /// The point, its lock, and the build it resolves to with the image's own layout and
    /// size.
    pub(crate) pinned: PinnedBuild,
    /// The build's work directory.
    pub(crate) work_dir: WorkDir,
    /// The directory the artifacts are in.
    pub(crate) out_dir: PathBuf,
    /// The inventory of what each stage published there.
    pub(crate) inventory: Inventory,
    /// The shared lock on the work directory, which keeps a build from replacing the
    /// artifacts. `None` where there is nothing to lock ([`lock_for_reading`]), or once a
    /// command has [taken](Option::take) it to work in the directory itself.
    pub(crate) reading: Option<LockFile>,
}

impl PublishedImage {
    /// Find what the last build of `point` published in `dirs`.
    ///
    /// A point that builds only a bootloader has no image, and its inventory still lists
    /// the bootloader's own disk image.
    ///
    /// # Errors
    ///
    /// A lock that is missing or that the config has moved away from, an inventory that
    /// cannot be read, and an image whose layout this config cannot resolve.
    pub(crate) fn load(root: &ConfigRoot, point: BuildPoint, dirs: &DirArgs) -> Result<Self> {
        let work_dir = WorkDir::of(root, &point.reference(), dirs.work.work_dir.clone());
        let out_dir = work_dir.out_dir(dirs.out_dir.clone());
        // An explicit artifact directory is the operator's own, and the work directory's
        // lock says nothing about it.
        let reading = match &dirs.out_dir {
            Some(_) => None,
            None => lock_for_reading(&work_dir)?,
        };
        // Read once no build is writing there, since `build --save-snapshot` changes the
        // lock and the inventory together.
        let mut pinned = PinnedBuild::load(root, point, &Overrides::default(), Staleness::Enforce)?;
        let inventory = inventory::load(&out_dir, &pinned.stem)?;
        // Another lock's image can have a layout this config no longer offers, and is
        // refused by name when a file of it is asked for.
        if let Some(image) = inventory
            .entry(Stage::Image)
            .filter(|e| e.of_lock(&pinned.lock_sha256).is_ok())
        {
            pinned.build = resolve_recipe(
                root,
                &pinned.reference,
                &Overrides {
                    layout: image.layout,
                    image_size: image.image_size.clone(),
                    ..Overrides::default()
                },
            )?;
        }
        Ok(Self {
            pinned,
            work_dir,
            out_dir,
            inventory,
            reading,
        })
    }

    /// The entry `stage` published for the lock the point has now.
    ///
    /// # Errors
    ///
    /// As [`inventory::current`].
    pub(crate) fn entry(&self, stage: Stage) -> Result<&StageEntry> {
        inventory::current(
            &self.inventory,
            stage,
            &self.pinned.lock_sha256,
            &self.out_dir,
            &self.pinned.reference,
        )
    }

    /// The image `role` calls for, and the disk its container has inside.
    ///
    /// # Errors
    ///
    /// When the stage that builds it has no current entry, or its entry lists no such
    /// image.
    pub(crate) fn disk_image(&self, role: ArtifactRole) -> Result<(&InventoryFile, &DiskDigest)> {
        // A bootloader-only build has no image stage. Its one disk image is the u-boot
        // stage's.
        let stage = if self.pinned.build.produces_image() {
            Stage::Image
        } else {
            Stage::Uboot
        };
        self.entry(stage)?
            .disk_image(role)
            .and_then(|row| Some((row, row.disk.as_ref()?)))
            .ok_or_else(|| {
                format!(
                    "the build published no {} — run `boot2deb build {}`",
                    role.describe(),
                    self.pinned.reference
                )
                .into()
            })
    }

    /// The image that contains the rootfs, by role. `None` for a point that builds only a
    /// bootloader.
    pub(crate) fn rootfs_role(&self) -> Option<ArtifactRole> {
        boot2deb_core::press::roles(&self.pinned.build)
            .into_iter()
            .find(|role| role.contains_rootfs())
    }

    /// The path of `row`, once it matches what the inventory records.
    ///
    /// # Errors
    ///
    /// As [`inventory::verified`] and [`inventory::present`].
    pub(crate) fn take(&self, row: &InventoryFile, check: Check) -> Result<PathBuf> {
        match check {
            Check::Size => inventory::present(&self.out_dir, row),
            Check::Digest => inventory::verified(&self.out_dir, row),
        }
    }

    /// The path of the file `stage` published under the role `name`, taken as
    /// [`take`](Self::take) does.
    ///
    /// # Errors
    ///
    /// When the stage has no current entry, its entry lists no such file, or the file is
    /// not the recorded one.
    pub(crate) fn file(&self, stage: Stage, name: &str, check: Check) -> Result<PathBuf> {
        self.take(inventory::listed(self.entry(stage)?, name)?, check)
    }

    /// The label the build gave the image's root filesystem, for a command that formats it
    /// again.
    ///
    /// # Errors
    ///
    /// When the image has no current entry, or its entry records no label.
    pub(crate) fn rootfs_label(&self) -> Result<String> {
        let label = self.entry(Stage::Image)?.rootfs_label.clone();
        label.ok_or_else(|| {
            format!(
                "the build recorded no label for the image's root filesystem — rebuild: \
                 boot2deb build {}",
                self.pinned.reference
            )
            .into()
        })
    }

    /// Check that the image has the first-boot password that the recipe resolves to now.
    ///
    /// The password is config and not a pin. An image built before the hash or the expiry
    /// changed is therefore still current under the same lock.
    ///
    /// # Errors
    ///
    /// When the two differ, when the build recorded no password, and for a point that
    /// builds no image.
    pub(crate) fn check_password(&self) -> Result<()> {
        let now = self
            .pinned
            .build
            .image
            .as_ref()
            .ok_or("a u-boot deliverable has no first-boot password")?
            .first_boot_password
            .record();
        let built = self.entry(Stage::Image)?.first_boot_password.as_ref();
        password_matches(built, &now)
            .map_err(|why| format!("{why} — rebuild: boot2deb build {}", self.pinned.reference))?;
        Ok(())
    }

    /// The identifiers the build gave the image's disk.
    pub(crate) fn identity(&self) -> ImageIdentity {
        self.pinned.identity()
    }

    /// The path of the document `name` gives the point's stem, once it exists.
    ///
    /// # Errors
    ///
    /// When there is no such file, naming the build that writes it.
    pub(crate) fn document(&self, name: fn(&str) -> String) -> Result<PathBuf> {
        let path = self.out_dir.join(name(&self.pinned.stem));
        if !path.is_file() {
            return Err(format!(
                "missing {} — run `boot2deb build {}`",
                path.display(),
                self.pinned.reference
            )
            .into());
        }
        Ok(path)
    }
}

/// Whether an image with the password `built` records opens with the one the recipe
/// resolves to `now`, with the reason when it does not.
fn password_matches(
    built: Option<&PasswordRecord>,
    now: &PasswordRecord,
) -> std::result::Result<(), String> {
    match built.map(|built| built.mismatch(now)) {
        Some(None) => Ok(()),
        Some(Some(why)) => Err(why),
        None => Err("the build recorded no first-boot password for its image".into()),
    }
}

/// Read a published provenance manifest.
///
/// # Errors
///
/// A file that cannot be read, or that is not a provenance manifest of this version.
pub(crate) fn read_provenance(path: &Path) -> Result<ProvenanceManifest> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("read provenance manifest {}: {e}", path.display()))?;
    Ok(ProvenanceManifest::from_toml_str(
        &text,
        &path.display().to_string(),
    )?)
}

/// A kind of document that a build publishes and a command reads on its own.
pub(crate) struct DocumentKind {
    /// What it is called, for an error.
    what: &'static str,
    /// The end of its file name, by which a path is told from a build point.
    suffix: &'static str,
    /// Its file name for an artifact stem.
    name: fn(&str) -> String,
    /// What a report made from it describes, for an error.
    describes: &'static str,
}

/// The provenance manifest, which `sbom` describes an image from.
pub(crate) const PROVENANCE: DocumentKind = DocumentKind {
    what: "provenance manifest",
    suffix: published::PROVENANCE_SUFFIX,
    name: published::provenance_name,
    describes: "an SBOM describes",
};

/// The rootfs plan, which `size` weighs an image from.
pub(crate) const PLAN: DocumentKind = DocumentKind {
    what: "plan document",
    suffix: published::PLAN_SUFFIX,
    name: published::plan_name,
    describes: "a size report describes",
};

/// A document found by [`locate`].
#[derive(Debug)]
pub(crate) struct Located {
    /// Where it is.
    pub(crate) path: PathBuf,
    /// The shared lock on the work directory it is in, so that no build replaces it while
    /// it is read. `None` for a document given by path.
    pub(crate) _reading: Option<LockFile>,
}

/// Find the document of `kind` that `target` names: a path to one, or a build point whose
/// build published one.
///
/// # Errors
///
/// A path or a point with no such document, and a path given with `features` or `dirs`,
/// which find a build and so do not apply to it.
pub(crate) fn locate(
    root: &ConfigRoot,
    target: &str,
    kind: &DocumentKind,
    features: &FeatureArgs,
    dirs: &DirArgs,
) -> Result<Located> {
    let as_path = Path::new(target);
    if target.ends_with(kind.suffix) || as_path.is_file() {
        if !as_path.is_file() {
            return Err(format!("no {} at {target}", kind.what).into());
        }
        let feature = (!features.features.is_empty()).then_some("--feature");
        if let Some(flag) = feature.into_iter().chain(dirs.given()).next() {
            return Err(format!(
                "{flag} finds the build of a recipe, and {target} is a {} already — leave \
                 the flag out",
                kind.what
            )
            .into());
        }
        return Ok(Located {
            path: as_path.to_path_buf(),
            _reading: None,
        });
    }
    // The variant's own documents, never the base recipe's.
    let point = features.point(target)?;
    let work_dir = WorkDir::of(root, &point.reference(), dirs.work.work_dir.clone());
    let reading = lock_for_reading(&work_dir)?;
    let path = work_dir
        .out_dir(dirs.out_dir.clone())
        .join((kind.name)(&point.artifact_stem()));
    if !path.is_file() {
        return Err(format!(
            "no {} at {} — {} an image that exists, so build one first (`boot2deb build \
             {}`) or pass the path to a `{}` shipped with an image.",
            kind.what,
            path.display(),
            kind.describes,
            point.reference(),
            kind.suffix
        )
        .into());
    }
    Ok(Located {
        path,
        _reading: reading,
    })
}

/// The first line of the file `path`, or of standard input for `-`: how a secret is given
/// without showing it in the process list. `flag` is the flag that named it.
///
/// # Errors
///
/// A file that cannot be read, and one whose first line is empty.
pub(crate) fn read_secret(path: &Path, flag: &str) -> Result<String> {
    use std::io::BufRead;
    let mut line = String::new();
    let read = if path == Path::new("-") {
        std::io::stdin().lock().read_line(&mut line)
    } else {
        std::fs::File::open(path)
            .and_then(|file| std::io::BufReader::new(file).read_line(&mut line))
    };
    read.map_err(|e| format!("cannot read {flag} {} ({e})", path.display()))?;
    let line = line.trim_end_matches(['\r', '\n']);
    if line.is_empty() {
        return Err(format!("{flag} {}: the first line is empty", path.display()).into());
    }
    Ok(line.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::WorkDirArg;
    use crate::testsupport::repo_root;
    use boot2deb_core::inventory::role;
    use boot2deb_core::model::{Layout, PasswordSourceKind};

    const RECIPE: &str = "turing-rk1/forky";

    /// The published image of [`RECIPE`] in `out_dir`.
    fn load(out_dir: &Path) -> PublishedImage {
        let dirs = DirArgs {
            work: WorkDirArg {
                work_dir: Some(out_dir.join("no-work-dir")),
            },
            out_dir: Some(out_dir.to_path_buf()),
        };
        PublishedImage::load(&repo_root(), BuildPoint::parse(RECIPE).unwrap(), &dirs).unwrap()
    }

    /// Record that the image stage published `files` for the lock `lock_sha256`.
    fn record(out_dir: &Path, stem: &str, lock_sha256: &str, files: Vec<InventoryFile>) {
        let mut entry =
            StageEntry::published(Stage::Image, lock_sha256, "2026-12-29T00:00:00Z", files);
        entry.layout = Some(Layout::Split);
        entry.image_size = Some("7G".parse().unwrap());
        inventory::publish(out_dir, stem, entry).unwrap();
    }

    /// A command that follows a build works on the image that was built: with the layout
    /// and size of that run, and only while the lock is the one it was built from.
    #[test]
    fn an_image_is_found_as_it_was_built_and_for_its_own_lock_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let unbuilt = load(tmp.path());
        let configured = unbuilt
            .pinned
            .build
            .image
            .as_ref()
            .unwrap()
            .image_size
            .clone();
        let err = unbuilt.entry(Stage::Image).unwrap_err().to_string();
        assert!(err.contains("--stage image"), "{err}");

        let (stem, lock) = (&unbuilt.pinned.stem, &unbuilt.pinned.lock_sha256);
        let boot = tmp.path().join("boot.img");
        std::fs::write(&boot, "boot").unwrap();
        record(
            tmp.path(),
            stem,
            lock,
            vec![inventory::hashed(&boot, role::PLAN).unwrap()],
        );
        let built = load(tmp.path());
        assert_eq!(built.pinned.build.layout, Layout::Split);
        assert_eq!(built.pinned.build.image.as_ref().unwrap().image_size, "7G");
        let file = built.file(Stage::Image, role::PLAN, Check::Digest);
        assert_eq!(file.unwrap(), boot);
        let err = built.file(Stage::Image, role::ROOTFS_TAR, Check::Size);
        assert!(err.unwrap_err().to_string().contains(role::ROOTFS_TAR));
        assert!(built.rootfs_label().is_err(), "none was recorded");

        record(tmp.path(), stem, &"0".repeat(64), Vec::new());
        let other = load(tmp.path());
        assert_eq!(
            other.pinned.build.image.as_ref().unwrap().image_size,
            configured,
            "another lock's image does not decide the size"
        );
        assert!(other.entry(Stage::Image).is_err());
    }

    /// The password is config and not a pin, so a change of it leaves the image current and
    /// is found here.
    #[test]
    fn a_first_boot_password_that_changed_is_refused() {
        let record = |source, expires, hash: Option<&str>| PasswordRecord {
            source,
            expires,
            hash_fingerprint: hash.map(String::from),
        };
        let supplied = record(PasswordSourceKind::Supplied, true, Some("aaaa"));
        let generated = record(PasswordSourceKind::Generated, true, None);
        assert_eq!(password_matches(Some(&supplied), &supplied), Ok(()));

        let why = password_matches(Some(&generated), &supplied).unwrap_err();
        assert!(
            why.contains("the image's first-boot password is generated"),
            "{why}"
        );
        let kept = record(PasswordSourceKind::Supplied, false, Some("aaaa"));
        assert!(password_matches(Some(&kept), &supplied).is_err());
        let changed = record(PasswordSourceKind::Supplied, true, Some("bbbb"));
        assert!(password_matches(Some(&changed), &supplied).is_err());
        let why = password_matches(None, &supplied).unwrap_err();
        assert!(why.contains("recorded no first-boot password"), "{why}");
    }

    /// A flag that finds a build says nothing about a document given by its path, so it is
    /// refused by name.
    #[test]
    fn a_document_is_found_by_its_path_or_by_its_build_point() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("b-f.provenance.toml");
        std::fs::write(&path, "").unwrap();
        let find = |target: &str, dirs: &DirArgs| {
            locate(
                &repo_root(),
                target,
                &PROVENANCE,
                &FeatureArgs::default(),
                dirs,
            )
        };
        let none = DirArgs::default();
        let found = find(path.to_str().unwrap(), &none).unwrap();
        assert_eq!(found.path, path);
        let dirs = DirArgs {
            out_dir: Some(tmp.path().to_path_buf()),
            ..DirArgs::default()
        };
        let err = find(path.to_str().unwrap(), &dirs).unwrap_err().to_string();
        assert!(err.contains("--out-dir"), "{err}");

        let err = find(RECIPE, &dirs).unwrap_err().to_string();
        assert!(err.contains("no provenance manifest"), "{err}");
        let own = tmp.path().join("turing-rk1-forky.provenance.toml");
        std::fs::write(&own, "").unwrap();
        assert_eq!(find(RECIPE, &dirs).unwrap().path, own);
        let absent = tmp.path().join("absent.provenance.toml");
        assert!(find(absent.to_str().unwrap(), &none).is_err());
    }

    #[test]
    fn a_secret_is_the_first_line_of_its_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("secret");
        std::fs::write(&path, "  spaced secret \r\nsecond\n").unwrap();
        assert_eq!(read_secret(&path, "--f").unwrap(), "  spaced secret ");
        for empty in ["", "\nsecond\n"] {
            std::fs::write(&path, empty).unwrap();
            assert!(read_secret(&path, "--f").is_err());
        }
        assert!(read_secret(&tmp.path().join("absent"), "--f").is_err());
    }
}
