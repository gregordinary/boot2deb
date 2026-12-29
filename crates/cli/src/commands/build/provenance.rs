//! The record of an assembled image: its provenance manifest, the manifests of the roots
//! that built it, and the bills of materials `--sbom` asks for.

use super::run::{BuildState, ImageRecord, Run};
use crate::artifacts::EmittedArtifacts;
use crate::timing::Timeline;
use boot2deb_core::inventory::{role, Stage as Published};
use boot2deb_core::outputs::Output;
use boot2deb_core::provenance::{BuildFacts, ProvenanceManifest, ProvisionedRootProvenance};
use boot2deb_core::published::{self, BuildRoot};
use boot2deb_engine::sandbox::BuildSandbox;
use std::path::{Path, PathBuf};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// The solved manifest and the plan document of the rootfs in this run's image.
struct RootfsDocuments {
    manifest: PathBuf,
    plan: PathBuf,
}

impl Run<'_> {
    /// Write the provenance manifest of the image this run assembled, and its bills of
    /// materials. `timeline` and `emitted` are what the event stream recorded.
    ///
    /// Every run that assembles an image writes one, `--stage image` included: its image is
    /// new, if only in its password, and would otherwise be under the previous run's
    /// manifest. A run that stops before the image writes nothing, and returns `None`.
    ///
    /// Returns the `[[outputs]]` rows of the manifest.
    pub(super) fn write_provenance(
        &self,
        state: &BuildState,
        timeline: &Timeline,
        emitted: &EmittedArtifacts,
    ) -> Result<Option<Vec<Output>>> {
        let Some(image) = &state.image else {
            return Ok(None);
        };
        let path = self
            .out_dir
            .join(published::provenance_name(&self.pinned.stem));
        let Some(documents) = self.rootfs_documents(state)? else {
            // The document that is there describes an earlier image.
            if crate::fsutil::remove_if_present(&path)? {
                self.note(
                    "image",
                    format!(
                        "removed {} — it described an earlier image, and this run has no \
                         solved manifest to write a new one from",
                        path.display()
                    ),
                );
            }
            return Ok(None);
        };
        let record = self.assemble_provenance(image, &documents, timeline, emitted)?;
        boot2deb_engine::publish::write(&path, record.to_toml_string()?.as_bytes())?;
        self.emit("image", "provenance", &path);
        // Rendered from the two documents on disk, so it describes exactly what shipped.
        for path in crate::commands::sbom::write_beside(
            &record,
            &self.pinned.stem,
            self.out_dir,
            &documents.manifest,
            &self.args.sbom,
        )? {
            self.emit("image", "sbom", &path);
        }
        Ok(Some(record.outputs))
    }

    /// The documents of the rootfs the image contains: this run's own, else the ones that
    /// the rootfs stage's inventory entry lists beside the tar the image was made from.
    ///
    /// `None` for a `--rootfs-tar`, whose manifest is not known here.
    fn rootfs_documents(&self, state: &BuildState) -> Result<Option<RootfsDocuments>> {
        if let Some(rootfs) = &state.rootfs {
            return Ok(Some(RootfsDocuments {
                manifest: rootfs.manifest.clone(),
                plan: rootfs.plan.clone(),
            }));
        }
        if self.args.rootfs_tar.is_some() {
            return Ok(None);
        }
        let inventory = self.inventory()?;
        let entry = self.current(&inventory, Published::Rootfs)?;
        let take = |name: &str| {
            crate::inventory::verified(self.out_dir, crate::inventory::listed(entry, name)?)
        };
        Ok(Some(RootfsDocuments {
            manifest: take(role::SOLVED_MANIFEST)?,
            plan: take(role::PLAN)?,
        }))
    }

    /// Join the lock, the resolved build and what this run did into the manifest.
    fn assemble_provenance(
        &self,
        image: &ImageRecord,
        documents: &RootfsDocuments,
        timeline: &Timeline,
        emitted: &EmittedArtifacts,
    ) -> Result<ProvenanceManifest> {
        let ib = self.image_build();
        let manifest = Counted::read(&documents.manifest)?;
        // Read back from the published file, so the digest is of what a reader will open.
        let plan = boot2deb_engine::rootfs::read_plan(&documents.plan)?;
        let build_sandbox = match &self.prepared.roots.target {
            Some(target) => self.publish_root(
                BuildRoot::Sandbox,
                &ib.image.suite,
                ib.build.arch.debian_arch(),
                target.base_manifest(),
            )?,
            None => None,
        };
        let host = |root, base_manifest| {
            self.publish_root(
                root,
                &ib.build.packaging_suite,
                self.prepared.host_deb_arch,
                base_manifest,
            )
        };
        let cross_sandbox = host(BuildRoot::Cross, self.prepared.roots.cross.base_manifest())?;
        let packaging_root = host(
            BuildRoot::Packaging,
            self.prepared.roots.packaging.base_manifest(),
        )?;
        // After the root manifests, which are outputs, and before this document and the
        // bills of materials, which describe them.
        let outputs = emitted.rows(&image.per_image)?;
        let facts = BuildFacts {
            outputs: &outputs,
            build_sandbox,
            cross_sandbox,
            packaging_root,
            restored_nodes: &timeline.restored_nodes(),
            host_arch: self.prepared.preflight.host.arch,
            cross: self.prepared.preflight.cross_toolchain,
            manifest: &boot2deb_core::manifest::manifest_name(&self.pinned.stem),
            manifest_sha256: &manifest.sha256,
            package_count: manifest.packages,
            image_bytes: image.bytes,
            plan: &published::plan_name(&self.pinned.stem),
            plan_sha256: &plan.sha256,
            archives: &plan.archives,
            user: &ib.image.user,
            builder_version: crate::builder::version(),
            builder_commit: crate::builder::commit(),
            builder_dirty: crate::builder::dirty(),
            cage_version: boot2deb_engine::CAGE_VERSION,
            // Read when the build was accepted. An edit during the build does not change
            // what the image was made from.
            config_commit: self.config_stamp.map(|stamp| stamp.commit.as_str()),
            config_dirty: self.config_stamp.is_some_and(|stamp| stamp.dirty()),
            filesystem: image.filesystem.clone(),
            rootfs_verified_with: &image.verified_with,
            qemu: self.toolchain.qemu(),
            jobs: self.env.jobs(),
            sandbox: boot2deb_engine::sandbox::resolved_inputs()?,
        };
        Ok(boot2deb_core::provenance::assemble(ib, self.lock(), &facts))
    }

    /// Publish the package manifest of a provisioned root beside the image, and describe it
    /// for the provenance manifest. `base_manifest` is where the root has it.
    ///
    /// A root reports one only when this run used it. `None` therefore means that the run
    /// produced nothing of that kind, and a record never names a root the build did not
    /// enter. A copy is published because `clean` removes the root.
    fn publish_root(
        &self,
        root: BuildRoot,
        suite: &str,
        architecture: &str,
        base_manifest: Option<PathBuf>,
    ) -> Result<Option<ProvisionedRootProvenance>> {
        let Some(base_manifest) = base_manifest else {
            return Ok(None);
        };
        let manifest = Counted::read(&base_manifest)?;
        let name = root.manifest_name(&self.pinned.stem);
        let published = self.out_dir.join(&name);
        boot2deb_engine::publish::write(&published, manifest.text.as_bytes())?;
        self.emit("image", &format!("{}-manifest", root.as_str()), &published);
        Ok(Some(ProvisionedRootProvenance {
            suite: suite.to_string(),
            architecture: architecture.to_string(),
            manifest: name,
            manifest_sha256: manifest.sha256,
            package_count: manifest.packages,
        }))
    }
}

/// A package manifest, with what a record states about it.
struct Counted {
    text: String,
    sha256: String,
    packages: usize,
}

impl Counted {
    fn read(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("read the package manifest {}: {e}", path.display()))?;
        Ok(Self {
            sha256: boot2deb_engine::blobs::sha256_hex(text.as_bytes()),
            packages: boot2deb_core::manifest::parse(&text, &path.display().to_string())?.len(),
            text,
        })
    }
}
