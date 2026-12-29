//! The two nodes that make the image: the root filesystem from its packages, and the disk
//! from the root filesystem and the boot payload.

use super::materialize_extra_debs;
use super::run::{BuildState, ImageRecord, RootfsRecord, Run};
use crate::artifacts::installed_by_name;
use crate::config::apt_repos;
use crate::render::{emit_credential, warn};
use boot2deb_core::inventory::{role, Inventory, InventoryFile, Stage as Published, StageEntry};
use boot2deb_core::model::{ExtraDebTarget, PasswordRecord};
use boot2deb_core::press::ArtifactRole;
use boot2deb_engine::event::Step;
use boot2deb_engine::image::{self, ImageArtifacts, ImageOutput};
use boot2deb_engine::rootfs::{self, RepoDeb, RootfsArtifacts};
use std::path::{Path, PathBuf};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

impl Run<'_> {
    /// Bootstrap the device's rootfs: make a local apt repository from the built `.deb`s,
    /// install the merged package set, apply the overlays, and write the tar that the image
    /// node formats into ext4.
    pub(super) fn rootfs(&self, state: &mut BuildState) -> Result<()> {
        // It finishes only once its solve has passed the pinned manifest.
        self.begin(Published::Rootfs)?;
        // The repository is made from what the compile stages published under this lock,
        // each file checked against its recorded digest. It is never a scan of the output
        // directory, so a stray package there does not become trusted apt input. A build
        // that compiles nothing asks for no stage, and every package is the mirror's.
        let packages = self.packages_of(&state.package_stages)?;
        let artifacts = self.bootstrap(&packages)?;
        let solved = boot2deb_engine::manifest::digest(&artifacts.manifest)?;
        self.check_solve(&solved)?;
        // Announced and recorded only past the check. A solve that the pinned manifest
        // rejects leaves its files on disk, and nothing names them as this lock's rootfs.
        self.emit("rootfs", "tar", &artifacts.tar);
        self.emit("rootfs", "manifest", &artifacts.manifest);
        self.emit("rootfs", "plan", &artifacts.plan);
        let files = vec![
            crate::inventory::hashed(&artifacts.tar, role::ROOTFS_TAR)?,
            crate::inventory::hashed(&artifacts.manifest, role::SOLVED_MANIFEST)?,
            crate::inventory::hashed(&artifacts.plan, role::PLAN)?,
        ];
        self.publish(StageEntry {
            // The packages as this stage took them, so the rootfs records the exact bytes
            // it was built from and `verify-image` can check them against the rules again.
            inputs: packages.into_iter().map(|p| p.row).collect(),
            ..self.entry(Published::Rootfs, files)?
        })?;
        state.rootfs = Some(RootfsRecord {
            manifest: artifacts.manifest,
            manifest_sha256: solved,
            plan: artifacts.plan,
        });
        Ok(())
    }

    /// Provision the rootfs tree with `packages` in its local repository.
    fn bootstrap(&self, packages: &[crate::artifacts::StagedPackage]) -> Result<RootfsArtifacts> {
        let ib = self.image_build();
        let build = ib.build;
        // A depthcharge board's boot payload is a signed kernel built inside the rootfs, so
        // the rootfs needs the board profile to sign for and the command line to put in it.
        let boot_config = build
            .depthcharge_boot()
            .map(|b| rootfs::BootConfig::Depthcharge {
                board: &b.board,
                cmdline: &b.cmdline,
                initramfs_compress: b.initramfs_compress,
            });
        let mut repo_debs: Vec<RepoDeb> = packages
            .iter()
            .map(|p| RepoDeb {
                path: p.path.clone(),
                sha256: p.row.sha256.clone(),
            })
            .collect();
        // Prebuilt packages from outside the mirror. The repository is the trust boundary
        // for these unsigned files. A name in the package set, or another package's
        // dependency, is what installs one.
        repo_debs.extend(materialize_extra_debs(
            self.lock(),
            self.root,
            ExtraDebTarget::Image,
            self.sink,
        )?);
        // The kernel's and the modules' package names contain the kernel release, which the
        // static config cannot know.
        let extra_packages = installed_by_name(packages)?;
        // Named for the point's stem. The lock's own name for it is only the leaf, which is
        // ambiguous in an output directory that two boards share.
        let manifest_out = self
            .out_dir
            .join(boot2deb_core::manifest::manifest_name(&self.pinned.stem));
        let gpu_firmware = match build.boot.rpi_firmware() {
            None => Vec::new(),
            Some(_) => {
                let step = Step::start(self.sink, "gpu-firmware");
                let files = boot2deb_engine::blobrepo::gpu_firmware(
                    build,
                    self.lock(),
                    &crate::config::blob_cache(self.root),
                    &self.work_dir.gpu_firmware(),
                    &step,
                )?;
                step.finish();
                files
            }
        };
        let interpreter_id = self.toolchain.qemu_identity();
        let opts = rootfs::RootfsOptions {
            repo_debs: &repo_debs,
            overlay_dirs: &self.assets.overlays,
            preinstall_overlay_dirs: &self.assets.preinstall_overlays,
            boot_config,
            gpu_firmware: &gpu_firmware,
            image_identity: &boot2deb_core::provenance::system_identity(ib, self.lock()),
            // An input of the rootfs and not a result of the image: a depthcharge kernel's
            // `root=` is taken from this rootfs's own `/etc/fstab`, so the partition is
            // named before the filesystem exists.
            partitions: image::partitions(ib, &self.pinned.identity())?,
            out_dir: self.out_dir,
            stem: &self.pinned.stem,
            // The provisioned tree is several gigabytes and has xattrs, which rules out
            // whatever `TMPDIR` names.
            scratch_dir: self.work_dir,
            keyring: &self.prepared.keyring,
            interpreter_id: interpreter_id.as_deref(),
            manifest_out: &manifest_out,
            pinned_plan: self.replayed_plan,
            archive: &self.prepared.archive,
            extra_packages: &extra_packages,
            cache_dir: Some(&self.work_dir.cache()),
            packages: &crate::config::package_cache(self.root),
            refresh: self.args.refresh_rootfs,
            apt_sources: &apt_repos(ib.image, self.assets),
            source_date_epoch: self
                .lock()
                .rootfs
                .as_ref()
                .ok_or("the lock pins no rootfs — re-run `boot2deb update`")?
                .source_date_epoch,
        };
        let artifacts = rootfs::build_rootfs(ib, &opts, self.sink)?;
        crate::inventory::known(&artifacts.tar, artifacts.tar_bytes, &artifacts.tar_sha256)?;
        Ok(artifacts)
    }

    /// Hold a solve whose manifest hashes to `solved` to the lock's committed one.
    ///
    /// A difference means the mirror moved off the pinned package set. `--save-manifest`
    /// pins the new one instead, and `--allow-manifest-drift` accepts it for this run.
    fn check_solve(&self, solved: &str) -> Result<()> {
        let pinned = self
            .lock()
            .rootfs
            .as_ref()
            .and_then(|rootfs| rootfs.manifest_sha256.as_deref());
        let Some(pinned) = pinned.filter(|_| !self.args.save_manifest) else {
            return Ok(());
        };
        match boot2deb_engine::manifest::verify_reproduced(pinned, solved) {
            Ok(()) => self.note(
                "rootfs",
                "manifest OK  : reproduces the committed pin".into(),
            ),
            Err(e) if self.args.allow_manifest_drift => warn(e),
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }

    /// Assemble the image from the rootfs tar and the boot method's payload, compress it
    /// into the containers that were asked for, and record what came out.
    pub(super) fn image(&self, state: &mut BuildState) -> Result<()> {
        self.begin(Published::Image)?;
        let ib = self.image_build();
        let inventory = self.inventory()?;
        // What the image is assembled from, as it was consumed. A check of the finished
        // image compares its boot region with these payload digests.
        let mut inputs = Vec::new();
        let rootfs_tar = self.rootfs_tar(&inventory, &mut inputs)?;
        // A board that takes nothing from the u-boot stage has its payload in the tar.
        let boot = image::image_inputs(&ib.build.boot, |stage, name| {
            self.input(&inventory, stage, name, &mut inputs)
        })?;
        let opts = image::ImageOptions {
            rootfs_tar: &rootfs_tar,
            boot: &boot,
            out_dir: self.out_dir,
            stem: &self.pinned.stem,
            rootfs_label: &self.args.rootfs_label,
            identity: self.pinned.identity(),
            compress: self.compress,
            keep_raw: self.args.keep_raw,
            jobs: self.env.jobs,
        };
        let artifacts = image::build_image(ib, &opts, self.sink)?;
        if !artifacts.raw_removed {
            for (image, disk) in &artifacts.disks {
                crate::inventory::known(image, disk.bytes, &disk.sha256)?;
            }
        }
        for c in &artifacts.compressed {
            crate::inventory::known(&c.path, c.bytes, &c.sha256)?;
        }
        self.announce(&artifacts);
        let password = ib.image.first_boot_password.record();
        self.write_credential(&artifacts, &password)?;
        self.publish(StageEntry {
            layout: Some(ib.build.layout),
            image_size: Some(ib.image.image_size.clone()),
            rootfs_label: Some(self.args.rootfs_label.clone()),
            external_rootfs: self.args.rootfs_tar.is_some(),
            first_boot_password: Some(password),
            inputs,
            ..self.entry(Published::Image, image_rows(&artifacts)?)?
        })?;
        // What contains the first-boot password. The boot image of a split layout, and its
        // containers, have no rootfs and so no password.
        let with_rootfs = rootfs_image(&artifacts.output);
        let per_image = std::iter::once(with_rootfs)
            .chain(
                artifacts
                    .compressed
                    .iter()
                    .filter(|c| c.source == with_rootfs)
                    .map(|c| c.path.as_path()),
            )
            .chain(std::iter::once(artifacts.files_manifest.as_path()))
            .map(Path::to_path_buf)
            .collect();
        state.image = Some(ImageRecord {
            flashables: crate::nextstep::flashables(&artifacts.output, &artifacts.compressed),
            per_image,
            verified_with: artifacts.rootfs_verified_with,
            filesystem: artifacts.rootfs_filesystem,
            bytes: artifacts.image_bytes,
        });
        Ok(())
    }

    /// The rootfs tar the image is made from: `--rootfs-tar`, taken as given, or the one the
    /// rootfs stage published under this lock. Its row joins `inputs`.
    ///
    /// A file that only has the right name is never taken. After a re-pin, or a rootfs run
    /// whose solve was rejected, it is a readable tree of another build.
    fn rootfs_tar(
        &self,
        inventory: &Inventory,
        inputs: &mut Vec<InventoryFile>,
    ) -> Result<PathBuf> {
        let tar = match &self.args.rootfs_tar {
            Some(tar) => {
                if !tar.is_file() {
                    return Err(format!("--rootfs-tar {} is not a file", tar.display()).into());
                }
                inputs.push(crate::inventory::hashed(tar, role::ROOTFS_TAR)?);
                tar.clone()
            }
            None => self.input(inventory, Published::Rootfs, role::ROOTFS_TAR, inputs)?,
        };
        Ok(tar)
    }

    /// The file that `stage` published under `name`, once its bytes are the recorded ones.
    /// Its row joins `inputs`.
    fn input(
        &self,
        inventory: &Inventory,
        stage: Published,
        name: &str,
        inputs: &mut Vec<InventoryFile>,
    ) -> Result<PathBuf> {
        let row = crate::inventory::listed(self.current(inventory, stage)?, name)?;
        let path = crate::inventory::verified(self.out_dir, row)?;
        inputs.push(row.clone());
        Ok(path)
    }

    /// Announce the files of an assembled image. A raw image goes once it is compressed,
    /// unless `--keep-raw`, and one that is gone is not announced.
    fn announce(&self, artifacts: &ImageArtifacts) {
        if !artifacts.raw_removed {
            match &artifacts.output {
                ImageOutput::Combined { image } => self.emit("image", "image", image),
                ImageOutput::Split { bootloader, rootfs } => {
                    self.emit("image", "boot_img", bootloader);
                    self.emit("image", "rootfs_img", rootfs);
                }
            }
        }
        for container in &artifacts.compressed {
            self.emit("image", "compressed", &container.path);
        }
        self.emit("image", "files-manifest", &artifacts.files_manifest);
    }

    /// Write the image's first-boot password to its private document, or remove the one an
    /// earlier build left where this image has a supplied password.
    ///
    /// A generated password goes to that one file. This event stream, the provenance
    /// manifest and the inventory are records made to be shared, so they name the file and
    /// not the secret.
    fn write_credential(
        &self,
        artifacts: &ImageArtifacts,
        password: &PasswordRecord,
    ) -> Result<()> {
        let user = &self.image_build().image.user;
        let document = self
            .out_dir
            .join(boot2deb_core::credential::credential_name(
                &self.pinned.stem,
            ));
        let written = match &artifacts.password {
            Some(plain) => {
                let credential = boot2deb_core::credential::FirstBootCredential::new(
                    &boot2deb_engine::publish::file_name(rootfs_image(&artifacts.output)),
                    user,
                    plain,
                    password.expires,
                );
                boot2deb_engine::secret::write_private(
                    &document,
                    credential.to_toml()?.as_bytes(),
                    self.credentials_group,
                )?;
                Some(document.as_path())
            }
            None => {
                if crate::fsutil::remove_if_present(&document)? {
                    self.note(
                        "image",
                        format!(
                            "removed {}: an earlier build's password, which this image, built \
                             with a supplied one, does not have",
                            document.display()
                        ),
                    );
                }
                None
            }
        };
        emit_credential(self.sink, "image", user, password, written);
        Ok(())
    }
}

/// The raw image that contains the rootfs.
fn rootfs_image(output: &ImageOutput) -> &Path {
    match output {
        ImageOutput::Combined { image } => image,
        ImageOutput::Split { rootfs, .. } => rootfs,
    }
}

/// The inventory rows of an assembled image: each raw image that is still there and each
/// container, by role and with the disk it contains, then the rootfs file manifest.
fn image_rows(artifacts: &ImageArtifacts) -> Result<Vec<InventoryFile>> {
    let roles: Vec<(&Path, ArtifactRole)> = match &artifacts.output {
        ImageOutput::Combined { image } => vec![(image, ArtifactRole::Combined)],
        ImageOutput::Split { bootloader, rootfs } => vec![
            (bootloader, ArtifactRole::Boot),
            (rootfs, ArtifactRole::Rootfs),
        ],
    };
    let mut rows = Vec::new();
    for (raw, role) in roles {
        let disk = artifacts
            .disks
            .iter()
            .find(|(path, _)| path == raw)
            .map(|(_, disk)| disk)
            .expect("the image node records every raw image's disk");
        let kept = (!artifacts.raw_removed).then_some(raw);
        let containers = artifacts.compressed.iter().filter(|c| c.source == raw);
        for path in kept.into_iter().chain(containers.map(|c| c.path.as_path())) {
            rows.push(crate::inventory::hashed_disk(
                path,
                role.key(),
                disk.clone(),
            )?);
        }
    }
    rows.push(crate::inventory::hashed(
        &artifacts.files_manifest,
        role::FILES_MANIFEST,
    )?);
    Ok(rows)
}
