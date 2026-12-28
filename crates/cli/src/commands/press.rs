//! `press`: produce a distributable image file from a build's artifacts —
//! verified, per-unit personalized, and optionally extended with per-site files.
//!
//! boot2deb does not write devices. The pressed file is what gets handed to a
//! flasher (`dd`, pyrographer, a vendor tool). Two paths produce it, chosen per
//! output:
//!
//! - A press with nothing to add **streams** the existing compressed artifact,
//!   decompressing through a digest tap and verifying. A plain card must not cost
//!   a rebuild.
//! - A press with tree additions, or with a fresh identity, **re-assembles** the image
//!   from the kept rootfs tar, through [`boot2deb_engine::image::press_image`].
//!
//! Either way the seed keys are written last, into the finished file, and a rootfs file
//! manifest is written beside it as `<output>.rootfs.uapi16`. A streamed press copies
//! the build's, since its rootfs is the build's to the byte. A re-assembly formats a new
//! rootfs and writes its own. The seed partition sits outside the rootfs, so the keys
//! leave either listing true.
//!
//! The first-boot password follows the path. A streamed image has the build's, so the
//! build's recorded password must still be the one the recipe resolves to. A re-assembly
//! splices the recipe's. That is a generated password of its own, written to
//! `<output>.credentials.toml` readable by its owner only (and by the group
//! `--credentials-group` gives), or the supplied hash. An
//! output with no password document of its own has that name removed when it publishes.
//! A document from an earlier press then never sits beside an image it does not open.
//!
//! Each of these files has the whole output name with a suffix, so two outputs never share
//! one.
//!
//! **What a press reads is the build's record, not the directory.** Every input comes
//! through the point's artifact inventory ([`boot2deb_core::inventory`]). The entry of the
//! stage that published it must be the current lock's. The file must still hold the bytes
//! the entry records.
//!
//! A streamed image is checked twice on the way through, as stored and as the disk it
//! decompresses to. Both checks are against digests the build recorded, not
//! ones the press computed. A file that looks like an artifact but is not in the
//! inventory is never pressed.
//!
//! **What a press writes is checked as one set** before anything is written:
//!
//! - Each output, and each file written beside it, is a regular file or absent.
//!   `--overwrite` replaces one that exists.
//! - No two of them name the same file.
//! - An image has a name for what it is: no container's extension, and not the suffix of a
//!   file written beside an image.
//! - None of them is, or links to, anything the press reads, or one of the build's own
//!   files in its artifact directory.
//!
//! Each is produced as an [`OutputFile`], which has no name until all of them are produced,
//! verified and personalized. A press that fails or is interrupted therefore leaves no
//! partial output, and none writes into an existing file.
//!
//! An unchanged copy of the build's image has the usual permissions. An image this press
//! adds anything to can contain a password or a private file. It and its listing are
//! readable by their owner only, from the moment they exist.
//!
//! What this module handles is config:
//!
//! - Which build point's artifacts these are.
//! - How the resolved roles bind to output paths: one positional for one artifact,
//!   or `--boot-out` and `--rootfs-out` for a split build.
//! - Validating the seed keys, additions and outputs before anything is written.
//!
//! The engine handles the bytes.

use crate::args::{PressArgs, SeedKeyArgs};
use crate::fsutil::absolutize;
use crate::render::{emit_credential, print_event_at, Verbosity};
use boot2deb_core::credential::credential_name;
use boot2deb_core::inventory::{role, Inventory, InventoryFile, Stage, StageEntry};
use boot2deb_core::model::{Layout, Overrides, PasswordRecord, PasswordSourceKind};
use boot2deb_core::press::{roles, ArtifactRole};
use boot2deb_core::{resolve_recipe, ConfigRoot, ResolvedBuild};
use boot2deb_engine::event::{Event, Step};
use boot2deb_engine::image::inspect::{self, RawImage};
use boot2deb_engine::image::{
    files, press_image, BootPayload, ImageFile, ImageIdentity, PressOptions,
};
use boot2deb_engine::press::additions::TreeAdditions;
use boot2deb_engine::press::identity::PressIdentity;
use boot2deb_engine::press::output::{Access, OutputFile};
use boot2deb_engine::press::seed::SeedKeys;
use boot2deb_engine::press::{seed, verify, write};
use boot2deb_engine::secret::CredentialGroup;
use std::io::{BufRead, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Run `press <recipe> [output] [...]`.
pub(crate) fn run(
    root: &ConfigRoot,
    recipe: &str,
    output: Option<PathBuf>,
    args: PressArgs,
    verbosity: Verbosity,
) -> Result<()> {
    let point = crate::config::build_point(recipe, Vec::new())?;
    let reference = point.reference();
    let recipe = reference.as_str();
    let stem = point.artifact_stem();

    let overrides = Overrides {
        layout: args.layout,
        ..Overrides::default()
    };
    let resolved = resolve_recipe(root, recipe, &overrides)?;
    let roles = roles(&resolved);

    let work_dir = crate::workdir::work_dir_for(root, recipe, args.work_dir.clone());
    let reading = crate::workdir::lock_for_reading(&work_dir, false)?;
    let out_dir = absolutize(
        args.out_dir
            .clone()
            .unwrap_or_else(|| work_dir.join("artifacts")),
    );

    // The identifiers the build derived for this recipe, and the ones the pressed image
    // contains: the re-assembly stamps them into the GPT and the superblock, and a
    // template addition names them before any disk contains them. They are the build's
    // unless the press draws fresh ones for its medium. `--embed-image` implies that,
    // because its card stays in the machine beside the disk it installs, and two disks
    // there must not answer to one root PARTUUID.
    let built = ImageIdentity::derive(recipe, &resolved.device);
    let identity = if args.fresh_identity || args.embed_image {
        PressIdentity::Fresh {
            built,
            fresh: ImageIdentity::fresh(&resolved.device)?,
        }
    } else {
        PressIdentity::Built(built)
    };

    let keys = seed_keys(&args.keys)?;
    // What the press reads: the build's artifacts as its inventory records them, under
    // the lock the recipe has now. A dry run checks sizes; a press hashes.
    let inventory = crate::inventory::load(&out_dir, &stem)?;
    let sources = Sources {
        inventory: &inventory,
        lock_sha256: crate::inventory::lock_digest(root, recipe)?,
        out_dir: &out_dir,
        stem: &stem,
        recipe,
        layout: resolved.layout,
        image_build: resolved.produces_image(),
        user: resolved.image.as_ref().map(|i| i.user.clone()),
        password: resolved
            .image
            .as_ref()
            .map(|i| i.first_boot_password.record()),
        hash: !args.dry_run,
    };
    let (additions, embedded) = collect_additions(
        &args,
        &resolved,
        recipe,
        &stem,
        &identity,
        keys.as_ref().and_then(|k| k.hostname.clone()),
        &sources,
    )?;

    // Seed keys and tree additions ride the rootfs; a build whose only artifact
    // is a boot image has nowhere to put either.
    if !roles.iter().any(|r| r.contains_rootfs()) {
        if keys.is_some() {
            return Err("this build presses only a boot image, which has no seed \
                        partition — seed keys do not apply"
                .into());
        }
        if !additions.is_empty() {
            return Err("this build presses only a boot image, which has no rootfs \
                        — tree additions do not apply"
                .into());
        }
        if identity.is_fresh() {
            return Err("this build presses only a boot image, which contains no \
                        partition table or rootfs — a fresh identity does not apply"
                .into());
        }
    }

    let generated = sources
        .password
        .as_ref()
        .is_some_and(|p| p.source == PasswordSourceKind::Generated);
    let plan: Vec<Planned> = bind_outputs(&roles, output, &args)?
        .into_iter()
        .map(|(role, out)| {
            Planned::new(
                role,
                absolutize(out),
                &additions,
                &identity,
                keys.is_some(),
                generated,
            )
        })
        .collect();
    for p in &plan {
        check_image_name(&p.out)?;
    }
    if let (Some(label), false) = (&args.rootfs_label, plan.iter().any(|p| p.reassemble)) {
        return Err(format!(
            "--rootfs-label {label:?} labels a filesystem this press would format, and it \
             formats none: it copies the build's image unchanged. Rebuild with `boot2deb \
             build {recipe} --rootfs-label {label}`, or press with --fresh-identity"
        )
        .into());
    }
    // A streamed image is the build's to the byte, password included, so it is pressed
    // only while the build's password is the recipe's. A re-assembly splices the
    // recipe's own and needs no such check.
    if plan
        .iter()
        .any(|p| !p.reassemble && p.role.contains_rootfs())
    {
        sources.check_password()?;
    }
    // Who besides the presser reads the credential documents this press writes,
    // decided before anything is written.
    let credentials_group = credentials_group(args.credentials_group.as_deref(), &plan, generated)?;
    let protected = protected_inputs(&sources, &stem, &args, embedded.as_deref())?;
    preflight(&plan, &protected, args.overwrite)?;

    if args.dry_run {
        return dry_run(&plan, &sources, &keys, &additions, &identity, &resolved);
    }

    let sink = move |e: Event| print_event_at(verbosity, &e);
    let _reading = if plan.iter().any(|p| p.reassemble) {
        Some(crate::workdir::lock_for_scratch(&work_dir, reading)?)
    } else {
        reading
    };
    let mut staged = Staged::default();
    for p in &plan {
        let output = if p.reassemble {
            reassemble(
                &resolved,
                p,
                &sources,
                &work_dir,
                &args,
                &additions,
                identity,
                credentials_group.as_ref(),
                &mut staged,
                &sink,
            )?
        } else {
            stream(p, &sources, &args, &mut staged, &sink)?
        };
        // A credential document this output does not write is one no password of its
        // image is in, so the name is cleared when the output publishes.
        if let (Some(credential), false) = (&p.credential, p.writes_credential) {
            staged.retire(credential);
        }
        // Personalization is applied to the finished file, whichever path made it —
        // and only to the artifact that contains the seed.
        if p.role.contains_rootfs() {
            if let Some(keys) = &keys {
                seed::rewrite_seed_of(output.file(), &p.out, keys, now_secs())?;
                let step = Step::start(&sink, "press");
                step.log(format!(
                    "personalized {}: {}",
                    p.out.display(),
                    describe_keys(keys)
                ));
                step.finish();
            }
        }
        staged.images.push(output);
    }
    // Every output is produced, verified and personalized: only now does any of it
    // take its name.
    let committed = staged.commit()?;
    let step = Step::start(&sink, "press");
    for path in committed.removed {
        step.log(format!(
            "removed {}: an earlier password document, for no image this press wrote",
            path.display()
        ));
    }
    for path in committed.published {
        step.log(format!("published {}", path.display()));
    }
    step.finish();
    Ok(())
}

/// Where a press reads from: the point's artifact inventory, checked against the current
/// lock.
struct Sources<'a> {
    /// The point's inventory.
    inventory: &'a Inventory,
    /// The digest of the lock the recipe has now.
    lock_sha256: String,
    /// The build's artifact directory.
    out_dir: &'a Path,
    /// The point's artifact stem.
    stem: &'a str,
    /// The point's reference, for the remedies errors name.
    recipe: &'a str,
    /// The layout the recipe resolves to under this press's `--layout`.
    layout: Layout,
    /// Whether the build produces an image; a u-boot deliverable's one artifact is the
    /// u-boot stage's boot image.
    image_build: bool,
    /// The image's default account. `None` for a u-boot deliverable, which has none.
    user: Option<String>,
    /// The first-boot password the recipe resolves to now, as a record. `None` for a
    /// u-boot deliverable.
    password: Option<PasswordRecord>,
    /// Whether to hash each input against its record (a press), or only check its size
    /// (a dry run, which reads nothing it does not have to).
    hash: bool,
}

impl Sources<'_> {
    /// `stage`'s entry, current under the recipe's lock.
    fn entry(&self, stage: Stage) -> Result<&StageEntry> {
        crate::inventory::current(
            self.inventory,
            stage,
            &self.lock_sha256,
            self.out_dir,
            self.recipe,
        )
    }

    /// The image stage's entry, current and laid out as the press resolves.
    fn images(&self) -> Result<&StageEntry> {
        let entry = self.entry(Stage::Image)?;
        match entry.layout {
            Some(built) if built == self.layout => Ok(entry),
            built => Err(format!(
                "the build laid the image out {}, and this press resolves {} — press with \
                 the build's --layout, or rebuild",
                built.map_or_else(|| "with no recorded layout".to_string(), |l| l.to_string()),
                self.layout
            )
            .into()),
        }
    }

    /// Hold the image stage's recorded first-boot password to the one the recipe resolves
    /// to now. The password is config, not a pin, so an image built before the hash or
    /// the expiry changed is still current under the same lock.
    fn check_password(&self) -> Result<()> {
        let now = self
            .password
            .as_ref()
            .ok_or("a u-boot deliverable has no first-boot password")?;
        match &self.images()?.first_boot_password {
            Some(built) => match built.mismatch(now) {
                Some(why) => Err(format!(
                    "{why} — a streamed press copies the build's image as it is; rebuild: \
                     boot2deb build {}",
                    self.recipe
                )
                .into()),
                None => Ok(()),
            },
            None => Err(format!(
                "the build recorded no first-boot password for its image — rebuild: \
                 boot2deb build {}",
                self.recipe
            )
            .into()),
        }
    }

    /// The disk image a build published for `role`, from the stage that publishes it.
    fn disk_image(&self, role: ArtifactRole) -> Result<&InventoryFile> {
        let entry = if self.image_build {
            self.images()?
        } else {
            self.entry(Stage::Uboot)?
        };
        entry.disk_image(role).ok_or_else(|| {
            format!(
                "the build published no {} — run `boot2deb build {}`",
                role.describe(),
                self.recipe
            )
            .into()
        })
    }

    /// `row`'s path, once it matches what the inventory records: hashed for a press,
    /// sized for a dry run.
    fn take(&self, row: &InventoryFile) -> Result<PathBuf> {
        if self.hash {
            crate::inventory::verified(self.out_dir, row)
        } else {
            crate::inventory::present(self.out_dir, row)
        }
    }

    /// The file `stage` published under `name`, taken as [`take`](Self::take) does.
    fn published(&self, stage: Stage, name: &str) -> Result<PathBuf> {
        let entry = match stage {
            Stage::Image => self.images()?,
            other => self.entry(other)?,
        };
        let row = entry.file(name).ok_or_else(|| {
            format!(
                "the {} stage's inventory entry lists no {name} — rebuild it",
                stage.as_str()
            )
        })?;
        self.take(row)
    }
}

/// One output the press produces: which artifact it derives from, how, and every file it
/// writes.
struct Planned {
    /// The artifact this output derives from.
    role: ArtifactRole,
    /// The image file, as named (made absolute).
    out: PathBuf,
    /// Whether it is re-assembled rather than streamed.
    reassemble: bool,
    /// Its rootfs file manifest, `<out>.rootfs.uapi16`, where the role contains a
    /// rootfs.
    listing: Option<PathBuf>,
    /// Its credential document's name, `<out>.credentials.toml`, where the role
    /// contains a rootfs. Part of the output's set whether or not it is written, so an
    /// existing file there needs `--overwrite` like the image does.
    credential: Option<PathBuf>,
    /// Whether the output writes that document: it is re-assembled with a generated
    /// password of its own. Otherwise a file by that name is removed when the output
    /// publishes, since it would describe a password this image does not have.
    writes_credential: bool,
    /// Who can read the image and its listing.
    access: Access,
}

impl Planned {
    /// The plan for `role` written to `out`. `personalized` is whether the press writes
    /// seed keys, and `generated` whether the recipe's first-boot password is one the
    /// build draws.
    fn new(
        role: ArtifactRole,
        out: PathBuf,
        additions: &TreeAdditions,
        identity: &PressIdentity,
        personalized: bool,
        generated: bool,
    ) -> Self {
        let reassemble = reassembles(role, additions, identity);
        Self {
            role,
            listing: role
                .contains_rootfs()
                .then(|| beside(&out, &files::manifest_name(""))),
            credential: role
                .contains_rootfs()
                .then(|| beside(&out, &credential_name(""))),
            writes_credential: reassemble && generated,
            access: if reassemble || (personalized && role.contains_rootfs()) {
                Access::Private
            } else {
                Access::Umask
            },
            reassemble,
            out,
        }
    }

    /// Every file this output writes.
    fn destinations(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(self.out.as_path())
            .chain(self.listing.as_deref())
            .chain(self.credential.as_deref())
    }
}

/// The file written beside `out` under its whole name and `suffix`. Appended rather than
/// swapped for the extension, so `unit.01` and `unit.02` each have their own.
fn beside(out: &Path, suffix: &str) -> PathBuf {
    let mut name = out.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    out.with_file_name(name)
}

/// Extensions that say a file is a container of some kind, which no pressed image is.
const CONTAINER_EXTENSIONS: [&str; 13] = [
    "xz", "gz", "zst", "bz2", "lz4", "lzma", "lz", "zip", "7z", "tar", "tgz", "qcow2", "vmdk",
];

/// Refuse an image output whose name says it is something else: a compressed or other
/// container, which a flasher would try to unpack, or a file a press writes beside an
/// image.
fn check_image_name(out: &Path) -> Result<()> {
    let extension = out
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if CONTAINER_EXTENSIONS.contains(&extension.as_str()) {
        return Err(format!(
            "{} is named as a .{extension} file, and a press writes a raw disk image — \
             name it .img, and compress the pressed file afterwards if you need to",
            out.display()
        )
        .into());
    }
    let name = file_name(out);
    for suffix in [files::manifest_name(""), credential_name("")] {
        if name.ends_with(&suffix) {
            return Err(format!(
                "{} is named as the {suffix} file a press writes beside an image — name \
                 the image .img",
                out.display()
            )
            .into());
        }
    }
    Ok(())
}

/// The stream path: decompress the existing artifact into the output file with a
/// digest tap, then re-read and verify — the fast path a plain card takes. Returns the
/// image, with its listing staged.
fn stream(
    p: &Planned,
    sources: &Sources,
    args: &PressArgs,
    staged: &mut Staged,
    sink: &impl Fn(Event),
) -> Result<OutputFile> {
    let row = sources.disk_image(p.role)?;
    let disk = row
        .disk
        .as_ref()
        .expect("a disk image's inventory row records its disk");
    // Sized now; its digest is taken by the tap as it streams, which spares a second read
    // of the whole container.
    let artifact = crate::inventory::present(sources.out_dir, row)?;
    // Found before anything is written, so a press that cannot give its output a
    // listing fails without leaving an unlisted image behind.
    let listing = p
        .listing
        .as_ref()
        .map(|_| sources.published(Stage::Image, role::FILES_MANIFEST))
        .transpose()?;
    let step = Step::start(sink, "press");
    step.log(format!(
        "{}: {} -> {}",
        p.role.describe(),
        artifact.display(),
        p.out.display()
    ));
    let output = OutputFile::create(&p.out, p.access)?;
    let written = write::stream_image(&artifact, &mut output.file(), &p.out, &step)?;
    output.sync()?;
    // Checked against what the build recorded, not to what this press read: the file as
    // stored, and the disk it decompressed to.
    if written.source_bytes != row.size || written.source_sha256 != row.sha256 {
        return Err(format!(
            "{} is not the file its build recorded (sha256 {}, recorded {}) — it was \
             changed after the build; rebuild",
            artifact.display(),
            short(&written.source_sha256),
            short(&row.sha256)
        )
        .into());
    }
    if written.bytes != disk.bytes || written.sha256 != disk.sha256 {
        return Err(format!(
            "{} decompressed to a {}-byte disk with sha256 {}, and its build recorded {} \
             bytes with sha256 {} — rebuild",
            artifact.display(),
            written.bytes,
            short(&written.sha256),
            disk.bytes,
            short(&disk.sha256)
        )
        .into());
    }
    step.log(format!(
        "wrote {} bytes, the disk the build recorded",
        written.bytes
    ));
    if !args.no_verify {
        step.log("verifying: re-reading what was written");
        verify::verify_digest(output.file(), &p.out, &written, &step)?;
        step.log("verified: digest matches");
    }
    if let (Some(source), Some(dest)) = (listing, &p.listing) {
        let list = std::fs::read(&source)
            .map_err(|e| format!("cannot read {} ({e})", source.display()))?;
        staged.beside(dest, p.access, &list)?;
        step.log(format!(
            "listed: the build's rootfs file manifest, published as {}",
            dest.display()
        ));
    }
    step.finish();
    if let (true, Some(user), Some(password)) =
        (p.role.contains_rootfs(), &sources.user, &sources.password)
    {
        // The stream is the build's image to the byte, password included. A generated
        // one is in the build's credential document and nowhere else.
        let document = sources.out_dir.join(credential_name(sources.stem));
        emit_credential(
            sink,
            "press",
            user,
            password,
            (password.source == PasswordSourceKind::Generated).then_some(document.as_path()),
        );
    }
    Ok(output)
}

/// The group `--credentials-group` gives (`group`), resolved and checked against the
/// presser's own groups, or `None` without the flag.
///
/// Only a re-assembled image with a generated password gets a credential document; a
/// streamed one's password is in the build's. A press whose `plan` writes no document
/// therefore refuses the flag. `generated` is whether the recipe's password is one the
/// build draws, which says why none is written.
///
/// # Errors
///
/// No output writes a document, or the group is unknown or not the presser's
/// ([`CredentialGroup::resolve`]).
fn credentials_group(
    group: Option<&str>,
    plan: &[Planned],
    generated: bool,
) -> Result<Option<CredentialGroup>> {
    let Some(group) = group else {
        return Ok(None);
    };
    if !plan.iter().any(|p| p.writes_credential) {
        return Err(format!(
            "--credentials-group names who reads the credential document a re-assembled \
             image gets, and this press writes none: {}",
            if generated {
                "every output streams the build's image, whose password is in the build's \
                 own document"
            } else {
                "the recipe supplies its first-boot password hash, so no document holds a \
                 password"
            }
        )
        .into());
    }
    Ok(Some(CredentialGroup::resolve(group)?))
}

/// Whether this output is re-assembled rather than streamed: it contains a rootfs, and
/// the press either adds to that rootfs or gives the image a fresh identity. Either one
/// changes bytes the build's artifact fixes, so neither can stream.
fn reassembles(role: ArtifactRole, additions: &TreeAdditions, identity: &PressIdentity) -> bool {
    role.contains_rootfs() && (!additions.is_empty() || identity.is_fresh())
}

/// The re-assembly path: rebuild the image from the kept rootfs tar with the additions
/// merged in, and the identity it contains stamped, writing the output file directly.
/// Returns the image, with its listing and its credential document staged.
#[allow(clippy::too_many_arguments)] // one call site; the args are the press itself
fn reassemble(
    resolved: &ResolvedBuild,
    p: &Planned,
    sources: &Sources,
    work_dir: &Path,
    args: &PressArgs,
    additions: &TreeAdditions,
    identity: PressIdentity,
    credentials_group: Option<&CredentialGroup>,
    staged: &mut Staged,
    sink: &impl Fn(Event),
) -> Result<OutputFile> {
    let rootfs_tar = sources.published(Stage::Rootfs, role::ROOTFS_TAR)?;
    boot2deb_engine::rootfs::validate_tar(&rootfs_tar)?;

    // The boot payload, only where this output places one: a combined image contains
    // it, a split rootfs image is bootloader-agnostic. The u-boot stage's, through its
    // entry, under the same lock as the tar.
    let payloads = match (p.role, &resolved.boot) {
        (ArtifactRole::Combined, boot2deb_core::model::ResolvedBoot::RockchipRkbin(_)) => Some((
            sources.published(Stage::Uboot, role::IDBLOADER)?,
            sources.published(Stage::Uboot, role::UBOOT_ITB)?,
        )),
        _ => None,
    };
    let boot = match (p.role, &resolved.boot, &payloads) {
        (ArtifactRole::Combined, _, Some((idbloader, uboot_itb))) => {
            Some(BootPayload::RockchipRkbin {
                idbloader,
                uboot_itb,
            })
        }
        (ArtifactRole::Combined, boot2deb_core::model::ResolvedBoot::Depthcharge(_), None) => {
            Some(BootPayload::Depthcharge)
        }
        (ArtifactRole::Combined, boot2deb_core::model::ResolvedBoot::RpiFirmware(_), None) => {
            Some(BootPayload::RpiFirmware)
        }
        _ => None,
    };

    // A re-assembly rebuilds a rootfs into a new image, so it needs the image axis; a
    // u-boot deliverable never gets here — `roles` gives it the boot role alone, and
    // this path is only entered for a role that contains a rootfs.
    let image = resolved.as_image().ok_or(
        "a u-boot deliverable has no rootfs to re-assemble; press streams its boot artifact",
    )?;
    let output = OutputFile::create(&p.out, p.access)?;
    let pressed = press_image(
        image,
        &PressOptions {
            rootfs_tar: &rootfs_tar,
            boot,
            role: p.role,
            output: ImageFile {
                file: output.file(),
                name: &p.out,
            },
            work_dir: &work_dir.join("press"),
            rootfs_label: args.rootfs_label.as_deref().unwrap_or("rootfs"),
            identity,
            additions,
        },
        sink,
    )?;
    let listing = p.listing.as_ref().expect("a rootfs-bearing output");
    staged.beside(listing, p.access, &pressed.files_manifest.to_bytes())?;
    let step = Step::start(sink, "press");
    let root = boot2deb_engine::image::part_uuids(image, &identity.pressed())?
        .rootfs
        .to_string();
    if !args.no_verify {
        // The rootfs was scan-verified before it was placed. What is left is the disk as a
        // whole: that its table, its filesystem and the `/etc/fstab` in it are one image's,
        // and that the filesystem is the one this press formatted, file for file.
        step.log("verifying: reading the pressed image back");
        let raw = RawImage::of_file(output.file().try_clone()?, &p.out)?;
        let rooted = inspect::rooted_image(&raw, image, &identity.pressed())?;
        if files::manifest_of_image(&raw, &rooted.rootfs)? != pressed.files_manifest {
            return Err(format!(
                "the rootfs in {} is not the one this press assembled: its files differ from \
                 the listing",
                p.out.display()
            )
            .into());
        }
        step.log(format!(
            "verified: {}, {} entries, rooting on {root}; the rootfs contains the files \
             listed",
            rooted.table.kind,
            rooted.table.entries.len()
        ));
    }
    if let PressIdentity::Fresh { built, .. } = identity {
        step.log(format!(
            "identity: drawn for this medium, root PARTUUID {root} (the build's is {})",
            boot2deb_engine::image::part_uuids(image, &built)?.rootfs
        ));
    }
    step.finish();
    // A generated password is the pressed file's own and exists nowhere else, so it goes
    // to its own private file, and the event gives the file rather than the secret. A
    // supplied hash is the recipe's, spliced as the build splices it.
    let password = image.image.first_boot_password.record();
    let written = match &pressed.password {
        Some(plain) => {
            let credential = p.credential.as_ref().expect("a re-assembled output");
            let document = OutputFile::create(credential, Access::Private)?;
            boot2deb_engine::secret::fill_private(
                document.file(),
                boot2deb_core::credential::FirstBootCredential::new(
                    &file_name(&p.out),
                    &image.image.user,
                    plain,
                    password.expires,
                )
                .to_toml()
                .as_bytes(),
                credentials_group,
            )
            .map_err(|e| format!("cannot write {} ({e})", credential.display()))?;
            staged.beside.push(document);
            Some(credential.as_path())
        }
        None => None,
    };
    emit_credential(sink, "press", &image.image.user, &password, written);
    Ok(output)
}

/// Something a press reads or a file of the build's, which no output may be or link to.
enum Protected {
    /// One file, held by path and by inode.
    File {
        /// The file.
        path: PathBuf,
        /// What it is, for the refusal.
        what: String,
    },
    /// Every file under a directory (`--copy-tree`).
    Tree {
        /// The directory.
        dir: PathBuf,
    },
    /// The build's own files in its artifact directory: every name the point's stem
    /// starts.
    Artifacts {
        /// The artifact directory.
        dir: PathBuf,
        /// The point's artifact stem.
        stem: String,
    },
}

/// What a press may not write to: every file the inventory lists, the build's
/// own names in its artifact directory, the embedded artifact, and every `--copy`,
/// `--deb` and `--copy-tree` source.
fn protected_inputs(
    sources: &Sources,
    stem: &str,
    args: &PressArgs,
    embedded: Option<&Path>,
) -> Result<Vec<Protected>> {
    let mut protected = vec![Protected::Artifacts {
        dir: sources.out_dir.to_path_buf(),
        stem: stem.to_string(),
    }];
    for name in sources.inventory.artifact_names() {
        protected.push(Protected::File {
            path: sources.out_dir.join(name),
            what: format!("artifact {name}"),
        });
    }
    if let Some(path) = embedded {
        protected.push(Protected::File {
            path: path.to_path_buf(),
            what: "embedded artifact".into(),
        });
    }
    for spec in &args.copy {
        if let Some((src, _)) = spec.split_once(':') {
            protected.push(Protected::File {
                path: absolutize(PathBuf::from(src)),
                what: format!("--copy source {src}"),
            });
        }
    }
    for deb in &args.debs {
        protected.push(Protected::File {
            path: absolutize(deb.clone()),
            what: format!("--deb {}", deb.display()),
        });
    }
    for dir in &args.copy_tree {
        protected.push(Protected::Tree {
            dir: absolutize(dir.clone()),
        });
    }
    Ok(protected)
}

/// Hold every file the plan writes, as one set, to what a press may write, before any of
/// it is written.
///
/// A destination must be a regular file or absent: a symlink is not written through, and
/// a device, directory or FIFO is not a file to press to. One that exists is replaced
/// only under `overwrite`. No two destinations may name the same file, by path or by
/// link. None may be, link to, or sit under anything in `protected`.
fn preflight(plan: &[Planned], protected: &[Protected], overwrite: bool) -> Result<()> {
    let mut seen: Vec<(PathBuf, &Path)> = Vec::new();
    for dest in plan.iter().flat_map(Planned::destinations) {
        let canonical = canonical_destination(dest)?;
        let existing = match std::fs::symlink_metadata(dest) {
            Ok(meta) => Some(meta),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("cannot inspect {} ({e})", dest.display()).into()),
        };
        if let Some(meta) = &existing {
            let kind = meta.file_type();
            if kind.is_symlink() {
                return Err(format!(
                    "{} is a symlink — a press writes files of its own and does not write \
                     through links; name the file itself",
                    dest.display()
                )
                .into());
            }
            if !kind.is_file() {
                return Err(format!(
                    "{} is {}, not a regular file. boot2deb does not write devices — press \
                     to a file and hand that to your flasher",
                    dest.display(),
                    describe_kind(meta)
                )
                .into());
            }
            if !overwrite {
                return Err(format!(
                    "{} already exists — pass --overwrite to replace it (it is replaced \
                     whole once the new file is verified, never written into)",
                    dest.display()
                )
                .into());
            }
        }
        if let Some((_, other)) = seen.iter().find(|(c, _)| c == &canonical) {
            return Err(format!(
                "{} and {} name the same file — every output needs a path of its own",
                dest.display(),
                other.display()
            )
            .into());
        }
        for p in protected {
            if let Some(what) = collides(p, dest, &canonical, existing.as_ref()) {
                return Err(format!(
                    "{} would replace {what} — press to a path of its own",
                    dest.display()
                )
                .into());
            }
        }
        seen.push((canonical, dest));
    }
    Ok(())
}

/// What `dest` would replace of `p`, or `None` when it is clear of it. `canonical` is
/// its canonical path, and `existing` its metadata when it exists.
fn collides(
    p: &Protected,
    dest: &Path,
    canonical: &Path,
    existing: Option<&std::fs::Metadata>,
) -> Option<String> {
    match p {
        Protected::File { path, what } => {
            let same_path = std::fs::canonicalize(path).is_ok_and(|c| c == canonical);
            let same_inode = match (existing, std::fs::metadata(path)) {
                (Some(d), Ok(m)) => d.dev() == m.dev() && d.ino() == m.ino(),
                _ => false,
            };
            (same_path || same_inode).then(|| format!("the press's {what} ({})", path.display()))
        }
        Protected::Tree { dir } => std::fs::canonicalize(dir)
            .is_ok_and(|d| canonical.starts_with(&d))
            .then(|| format!("a file under the --copy-tree source {}", dir.display())),
        Protected::Artifacts { dir, stem } => {
            let in_dir =
                std::fs::canonicalize(dir).is_ok_and(|d| canonical.parent() == Some(d.as_path()));
            let name = dest.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let owned =
                name.starts_with(&format!("{stem}.")) || name.starts_with(&format!("{stem}-"));
            (in_dir && owned).then(|| {
                format!(
                    "a name the build owns in its artifact directory {}",
                    dir.display()
                )
            })
        }
    }
}

/// `dest`'s canonical path: its nearest existing ancestor resolved through every link,
/// with the components below it appended. What the file will be once it exists, for
/// comparing two destinations, or a destination with an input, by the file they lead to
/// rather than how they are written.
fn canonical_destination(dest: &Path) -> Result<PathBuf> {
    let mut tail = Vec::new();
    let mut base = dest.to_path_buf();
    loop {
        // The leaf itself is compared by its own name: resolving a link there would
        // compare its target, and a link at a destination is refused regardless.
        if tail.is_empty() {
            if let Some(name) = base.file_name() {
                tail.push(name.to_os_string());
                base.pop();
                continue;
            }
        }
        match std::fs::canonicalize(&base) {
            Ok(resolved) => {
                let mut out = resolved;
                for part in tail.iter().rev() {
                    out.push(part);
                }
                return Ok(out);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let Some(name) = base.file_name() else {
                    return Err(format!("cannot resolve {} ({e})", dest.display()).into());
                };
                tail.push(name.to_os_string());
                base.pop();
            }
            Err(e) => return Err(format!("cannot resolve {} ({e})", dest.display()).into()),
        }
    }
}

/// A file type that is not a regular file, for a refusal.
fn describe_kind(meta: &std::fs::Metadata) -> &'static str {
    use std::os::unix::fs::FileTypeExt;
    let kind = meta.file_type();
    if kind.is_dir() {
        "a directory"
    } else if kind.is_block_device() {
        "a block device"
    } else if kind.is_char_device() {
        "a character device"
    } else if kind.is_fifo() {
        "a FIFO"
    } else if kind.is_socket() {
        "a socket"
    } else {
        "not a regular file"
    }
}

/// The finished files of a press, none of which has its name yet. Dropped without a
/// commit, every one is gone: a failed press leaves no partial output behind.
#[derive(Default)]
struct Staged {
    /// The files written beside the images: listings and credential documents.
    beside: Vec<OutputFile>,
    /// The images.
    images: Vec<OutputFile>,
    /// Destinations this press clears rather than writes: a credential document beside
    /// an output that has none of its own.
    retired: Vec<PathBuf>,
}

/// What [`Staged::commit`] did.
#[derive(Default)]
struct Committed {
    /// The files that took their names, in the order they did.
    published: Vec<PathBuf>,
    /// The retired names that held a file, now removed.
    removed: Vec<PathBuf>,
}

impl Staged {
    /// Stage a file written beside an image, with `contents`.
    fn beside(&mut self, dest: &Path, access: Access, contents: &[u8]) -> Result<()> {
        let output = OutputFile::create(dest, access)?;
        output
            .file()
            .write_all(contents)
            .map_err(|e| format!("cannot write {} ({e})", dest.display()))?;
        self.beside.push(output);
        Ok(())
    }

    /// Clear `dest` when the press publishes, rather than write it.
    fn retire(&mut self, dest: &Path) {
        self.retired.push(dest.to_path_buf());
    }

    /// Give every file its name and clear the retired names: the files written beside an
    /// image first, then the retired names, then the images. An image never takes its name
    /// ahead of its listing, or while a stale password document still stands beside it.
    ///
    /// All of them are on disk before the first takes its name, so a disk that fails late
    /// publishes nothing.
    fn commit(self) -> Result<Committed> {
        for output in self.beside.iter().chain(&self.images) {
            output.sync()?;
        }
        let mut committed = Committed::default();
        for output in self.beside {
            let dest = output.dest().to_path_buf();
            output.publish()?;
            committed.published.push(dest);
        }
        for dest in self.retired {
            if crate::fsutil::remove_if_present(&dest)? {
                committed.removed.push(dest);
            }
        }
        for output in self.images {
            let dest = output.dest().to_path_buf();
            output.publish()?;
            committed.published.push(dest);
        }
        Ok(committed)
    }
}

/// Bind each resolved role to its output path: the positional for
/// a single-artifact build, `--boot-out` + `--rootfs-out` for a split build —
/// refusing the mixed forms so a half-specified press fails whole.
fn bind_outputs(
    roles: &[ArtifactRole],
    output: Option<PathBuf>,
    args: &PressArgs,
) -> Result<Vec<(ArtifactRole, PathBuf)>> {
    if roles.len() == 1 {
        if args.boot_out.is_some() || args.rootfs_out.is_some() {
            return Err(format!(
                "this build presses one file (the {}) — name it as the positional \
                 output, not with --boot-out/--rootfs-out",
                roles[0].describe()
            )
            .into());
        }
        let out = output
            .ok_or_else(|| format!("press needs an output path for the {}", roles[0].describe()))?;
        return Ok(vec![(roles[0], out)]);
    }
    if output.is_some() {
        return Err(
            "this build is a split layout: two artifacts, two files. Name both \
                    outputs with --boot-out and --rootfs-out instead of one positional"
                .into(),
        );
    }
    let boot_out = args
        .boot_out
        .clone()
        .ok_or("the boot image needs --boot-out <file>")?;
    let rootfs_out = args
        .rootfs_out
        .clone()
        .ok_or("the rootfs image needs --rootfs-out <file>")?;
    Ok(vec![
        (ArtifactRole::Boot, boot_out),
        (ArtifactRole::Rootfs, rootfs_out),
    ])
}

/// The dry run: everything the press would produce, nothing written.
fn dry_run(
    plan: &[Planned],
    sources: &Sources,
    keys: &Option<SeedKeys>,
    additions: &TreeAdditions,
    identity: &PressIdentity,
    resolved: &ResolvedBuild,
) -> Result<()> {
    for p in plan {
        if p.reassemble {
            println!(
                "{}: re-assemble from {} -> {}",
                p.role.describe(),
                sources
                    .published(Stage::Rootfs, role::ROOTFS_TAR)?
                    .display(),
                p.out.display()
            );
            for line in additions.describe() {
                println!("  {line}");
            }
            if let (PressIdentity::Fresh { built, .. }, Some(image)) =
                (identity, resolved.as_image())
            {
                println!(
                    "  identity: fresh, drawn when the image is written (the build's root \
                     PARTUUID is {})",
                    boot2deb_engine::image::part_uuids(image, built)?.rootfs
                );
            }
        } else {
            let row = sources.disk_image(p.role)?;
            println!(
                "{}: stream {} -> {}",
                p.role.describe(),
                sources.take(row)?.display(),
                p.out.display()
            );
            if let Some(disk) = &row.disk {
                println!("  needs a medium of at least {} bytes", disk.bytes);
            }
        }
        if let Some(listing) = &p.listing {
            println!("  beside it: {}", listing.display());
        }
        if let Some(credential) = &p.credential {
            if p.writes_credential {
                println!(
                    "  beside it: {} (its own first-boot password)",
                    credential.display()
                );
            } else if credential.symlink_metadata().is_ok() {
                println!(
                    "  removes {}: no password of this image is in it",
                    credential.display()
                );
            }
        }
        if p.role.contains_rootfs() {
            println!(
                "  seed: {}",
                keys.as_ref().map_or_else(
                    || "the empty template (no keys named)".into(),
                    describe_keys
                )
            );
        }
    }
    println!("dry run: nothing was written");
    Ok(())
}

/// Validate and collect the seed keys named on the command line. `None` when no
/// key was named at all — the pressed file then keeps its built-in empty seed.
pub(crate) fn seed_keys(args: &SeedKeyArgs) -> Result<Option<SeedKeys>> {
    if args.is_empty() {
        return Ok(None);
    }
    if let Some(hostname) = &args.hostname {
        boot2deb_core::hostname::check(hostname)
            .map_err(|why| format!("--hostname {hostname:?}: {why}"))?;
    }
    for key in &args.ssh_keys {
        boot2deb_core::authkeys::check_authorized_key(key)
            .map_err(|why| format!("--ssh-key: {why}"))?;
    }
    if let Some(ssid) = &args.wifi_ssid {
        boot2deb_core::wifi::check_ssid(ssid).map_err(|why| format!("--wifi-ssid: {why}"))?;
    }
    let wifi_psk = match (&args.wifi_psk, &args.wifi_psk_file) {
        (Some(psk), _) => Some(("--wifi-psk".to_string(), psk.clone())),
        (None, Some(path)) => Some((
            format!("--wifi-psk-file {}", path.display()),
            first_line(path)?,
        )),
        (None, None) => None,
    };
    if let Some((flag, psk)) = &wifi_psk {
        boot2deb_core::wifi::check_psk(psk).map_err(|why| format!("{flag}: {why}"))?;
    }
    if let Some(ip) = &args.static_ip {
        boot2deb_core::staticip::check(ip).map_err(|why| format!("--static-ip: {why}"))?;
    }
    if let Some(interface) = &args.static_ip_interface {
        boot2deb_core::staticip::check_interface(interface)
            .map_err(|why| format!("--static-ip-interface {interface:?}: {why}"))?;
    }
    Ok(Some(SeedKeys {
        hostname: args.hostname.clone(),
        authorized_keys: args.ssh_keys.clone(),
        wifi_ssid: args.wifi_ssid.clone(),
        wifi_psk: wifi_psk.map(|(_, psk)| psk),
        static_ip: args.static_ip.clone(),
        static_ip_interface: args.static_ip_interface.clone(),
    }))
}

/// The first line of the file at `path`, or of standard input for `-`, without its line
/// ending. The passphrase `--wifi-psk-file` gives.
fn first_line(path: &Path) -> Result<String> {
    let mut line = String::new();
    let read = if path == Path::new("-") {
        std::io::stdin().lock().read_line(&mut line)
    } else {
        std::fs::File::open(path).and_then(|f| std::io::BufReader::new(f).read_line(&mut line))
    };
    read.map_err(|e| format!("--wifi-psk-file {}: {e}", path.display()))?;
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

/// Collect the tree additions named on the command line, resolving `--embed-image` to
/// the build's own compressed artifact through its inventory. Returns the additions,
/// and the embedded artifact's path when there is one.
fn collect_additions(
    args: &PressArgs,
    resolved: &ResolvedBuild,
    recipe: &str,
    stem: &str,
    identity: &PressIdentity,
    seed_hostname: Option<String>,
    sources: &Sources,
) -> Result<(TreeAdditions, Option<PathBuf>)> {
    let mut additions = TreeAdditions::new(stem, recipe, identity).seed_hostname(seed_hostname);
    for spec in &args.copy {
        let Some((src, dest)) = spec.split_once(':') else {
            return Err(format!("--copy takes SRC:DEST, got {spec:?}").into());
        };
        additions.copy(Path::new(src), dest)?;
    }
    for dir in &args.copy_tree {
        additions.copy_tree(dir)?;
    }
    for deb in &args.debs {
        additions.deb(deb)?;
    }
    let mut embedded = None;
    if args.embed_image {
        if resolved.layout != Layout::Combined || !resolved.produces_image() {
            return Err(
                "--embed-image includes the recipe's own installable artifact, \
                        which only a combined-layout image build has"
                    .into(),
            );
        }
        // Compressed only, because the embedded copy is decompressed by the board at
        // install time and a raw multi-gigabyte payload would double the pressed image
        // for nothing. The first container in the build's own preference order.
        let row = sources
            .images()?
            .containers(ArtifactRole::Combined)
            .next()
            .ok_or(
                "--embed-image includes the build's compressed image, and the build kept \
                 none — build with compression on (the default)",
            )?;
        let path = sources.take(row)?;
        additions.embed_image(
            &path,
            &row.sha256,
            row.disk
                .as_ref()
                .expect("a disk image's inventory row records its disk"),
        )?;
        embedded = Some(path);
    }
    Ok((additions, embedded))
}

/// What the seed will say, for logs and the dry run.
pub(crate) fn describe_keys(keys: &SeedKeys) -> String {
    if keys.is_empty() {
        return "reset to the empty template".into();
    }
    let mut parts = Vec::new();
    if let Some(h) = &keys.hostname {
        parts.push(format!("hostname={h}"));
    }
    if !keys.authorized_keys.is_empty() {
        parts.push(format!("{} ssh key(s)", keys.authorized_keys.len()));
    }
    if let Some(ssid) = &keys.wifi_ssid {
        parts.push(format!(
            "wifi {ssid:?} ({})",
            if keys.wifi_psk.is_some() {
                "wpa"
            } else {
                "open"
            }
        ));
    }
    if let Some(ip) = &keys.static_ip {
        parts.push(match &keys.static_ip_interface {
            Some(interface) => format!("static ip {ip} on {interface}"),
            None => format!("static ip {ip}"),
        });
    }
    parts.join(", ")
}

/// The final component of `path`, for names derived from it.
fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The first 12 hex digits of a digest, for messages.
fn short(hex: &str) -> &str {
    hex.get(..12).unwrap_or(hex)
}

/// The wall clock, for the seed FAT's timestamp — per-unit data, not a
/// reproducible artifact.
pub(crate) fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(role: ArtifactRole, out: &Path) -> Planned {
        Planned {
            role,
            out: out.to_path_buf(),
            reassemble: false,
            listing: role
                .contains_rootfs()
                .then(|| beside(out, ".rootfs.uapi16")),
            credential: None,
            writes_credential: false,
            access: Access::Umask,
        }
    }

    /// A press never writes onto the build's image, a compressed copy of it, a name the
    /// build uses, or, through its listing, the build's file manifest. A path of its own,
    /// even in the same directory, is fine.
    #[test]
    fn a_press_output_never_overwrites_the_builds_artifacts() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("artifacts");
        std::fs::create_dir(&out_dir).unwrap();
        std::fs::write(out_dir.join("board-forky.img.xz"), b"xz").unwrap();
        let protected = vec![
            Protected::Artifacts {
                dir: out_dir.clone(),
                stem: "board-forky".into(),
            },
            Protected::File {
                path: out_dir.join("board-forky.img.xz"),
                what: "artifact board-forky.img.xz".into(),
            },
        ];
        let press = |role, out: &Path| preflight(&[plan(role, out)], &protected, true);
        assert!(press(ArtifactRole::Combined, &out_dir.join("board-forky.img")).is_err());
        assert!(press(ArtifactRole::Combined, &out_dir.join("board-forky.img.xz")).is_err());
        assert!(press(
            ArtifactRole::Rootfs,
            &out_dir.join("board-forky-rootfs.img")
        )
        .is_err());
        assert!(press(ArtifactRole::Combined, &out_dir.join("card.img")).is_ok());
        assert!(press(ArtifactRole::Combined, &tmp.path().join("board-forky.img")).is_ok());
    }

    /// An alias of a protected input is caught by the file it leads to, not how it is
    /// written: a symlinked directory leading to the input, and a hard link to it.
    #[test]
    fn an_alias_of_an_input_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir(&src).unwrap();
        let input = src.join("site.conf");
        std::fs::write(&input, b"site").unwrap();
        let protected = vec![Protected::File {
            path: input.clone(),
            what: "--copy source".into(),
        }];
        std::os::unix::fs::symlink(&src, tmp.path().join("via")).unwrap();
        let err = preflight(
            &[plan(ArtifactRole::Boot, &tmp.path().join("via/site.conf"))],
            &protected,
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("would replace"), "{err}");

        let hard = tmp.path().join("hard.img");
        std::fs::hard_link(&input, &hard).unwrap();
        let err = preflight(&[plan(ArtifactRole::Boot, &hard)], &protected, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("would replace"), "{err}");

        let tree = vec![Protected::Tree { dir: src.clone() }];
        assert!(preflight(
            &[plan(ArtifactRole::Boot, &src.join("new.img"))],
            &tree,
            true
        )
        .is_err());
    }

    /// Two outputs that name one file are refused before anything is written: the two
    /// split roles on one path, and an output on another output's listing.
    #[test]
    fn outputs_that_collide_are_refused_as_a_set() {
        let tmp = tempfile::tempdir().unwrap();
        let same = tmp.path().join("disk.img");
        let err = preflight(
            &[
                plan(ArtifactRole::Boot, &same),
                plan(ArtifactRole::Rootfs, &same),
            ],
            &[],
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("name the same file"), "{err}");

        let card = tmp.path().join("card.img");
        let on_listing = tmp.path().join("card.img.rootfs.uapi16");
        assert!(preflight(
            &[
                plan(ArtifactRole::Rootfs, &card),
                plan(ArtifactRole::Boot, &on_listing)
            ],
            &[],
            false
        )
        .is_err());
        assert!(!card.exists() && !on_listing.exists());
    }

    /// A destination that is not a regular file is refused before it is opened: a
    /// symlink, a directory, a FIFO, and a character device. An existing regular file
    /// needs `--overwrite`.
    #[test]
    fn a_destination_must_be_a_regular_file_or_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        std::fs::write(&target, b"keep").unwrap();
        let link = tmp.path().join("link.img");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let dir = tmp.path().join("dir.img");
        std::fs::create_dir(&dir).unwrap();
        let fifo = tmp.path().join("fifo.img");
        assert!(std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .is_ok_and(|s| s.success()));
        let check = |p: &Path, overwrite| preflight(&[plan(ArtifactRole::Boot, p)], &[], overwrite);
        assert!(check(&link, true)
            .unwrap_err()
            .to_string()
            .contains("symlink"));
        assert!(check(&dir, true)
            .unwrap_err()
            .to_string()
            .contains("a directory"));
        assert!(check(&fifo, true)
            .unwrap_err()
            .to_string()
            .contains("a FIFO"));
        assert!(check(Path::new("/dev/null"), true)
            .unwrap_err()
            .to_string()
            .contains("character device"));
        assert!(check(&target, false)
            .unwrap_err()
            .to_string()
            .contains("--overwrite"));
        assert!(check(&target, true).is_ok());
        assert_eq!(std::fs::read(&target).unwrap(), b"keep");
    }

    /// A staged output takes its name only on commit; dropped, it leaves nothing.
    #[test]
    fn staged_outputs_publish_on_commit_and_vanish_on_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out/card.img");
        let image = |bytes: &[u8]| {
            let output = OutputFile::create(&dest, Access::Private).unwrap();
            output.file().write_all(bytes).unwrap();
            output
        };
        {
            let mut staged = Staged::default();
            staged.images.push(image(b"half"));
        }
        assert!(!dest.exists());
        assert_eq!(
            std::fs::read_dir(tmp.path().join("out")).unwrap().count(),
            0
        );

        let mut staged = Staged::default();
        staged.images.push(image(b"whole"));
        let listing = beside(&dest, ".rootfs.uapi16");
        staged.beside(&listing, Access::Private, b"list").unwrap();
        // A credential document left by an earlier press, beside an image that has none.
        let stale = beside(&dest, ".credentials.toml");
        std::fs::write(&stale, b"old").unwrap();
        staged.retire(&stale);
        let committed = staged.commit().unwrap();
        assert_eq!(
            committed.published,
            [listing, dest.clone()],
            "the image is published last"
        );
        assert_eq!(std::fs::read(&dest).unwrap(), b"whole");
        assert_eq!(committed.removed, std::slice::from_ref(&stale));
        assert!(!stale.exists());
    }

    /// The files beside an output are named by its whole name, so two outputs that differ
    /// only in what looks like an extension share none.
    #[test]
    fn outputs_never_share_the_files_beside_them() {
        let kept = PressIdentity::Built(ImageIdentity::derive("turing-rk1/forky", "turing-rk1"));
        let empty = TreeAdditions::new("turing-rk1-forky", "turing-rk1/forky", &kept);
        let named = |out: &str| {
            let p = Planned::new(
                ArtifactRole::Combined,
                PathBuf::from(out),
                &empty,
                &kept,
                false,
                true,
            );
            p.destinations().map(Path::to_path_buf).collect::<Vec<_>>()
        };
        let first = named("/x/unit.01");
        assert_eq!(first[2], Path::new("/x/unit.01.credentials.toml"));
        for other in ["/x/unit.02", "/x/unit", "/x/unit.01.img"] {
            assert!(named(other).iter().all(|d| !first.contains(d)), "{other}");
        }
    }

    /// An image is not named as a container or as a file written beside one. The format it
    /// is written in is in the refusal.
    #[test]
    fn an_image_named_as_something_else_is_refused() {
        for bad in ["card.img.xz", "card.img.GZ", "card.zst", "card.zip"] {
            let err = check_image_name(Path::new(bad)).unwrap_err().to_string();
            assert!(err.contains("raw disk image"), "{err}");
        }
        for bad in ["card.img.credentials.toml", "card.img.rootfs.uapi16"] {
            assert!(check_image_name(Path::new(bad)).is_err(), "{bad}");
        }
        for good in ["card.img", "unit.01", "card", "card.xz.img", "disk.raw"] {
            assert!(check_image_name(Path::new(good)).is_ok(), "{good}");
        }
    }

    /// The passphrase is the first line of its file, without the line ending, and is held
    /// to the same rules as one given on the command line. No refusal repeats it.
    #[test]
    fn a_wifi_passphrase_is_read_from_the_first_line_of_a_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("psk");
        let keys = |text: &str| {
            std::fs::write(&path, text).unwrap();
            seed_keys(&SeedKeyArgs {
                hostname: None,
                ssh_keys: Vec::new(),
                wifi_ssid: Some("lab".into()),
                wifi_psk: None,
                wifi_psk_file: Some(path.clone()),
                static_ip: None,
                static_ip_interface: None,
            })
            .map(|k| k.unwrap().wifi_psk)
            .map_err(|e| e.to_string())
        };
        let psk = Some("pass phrase".to_string());
        assert_eq!(keys("pass phrase\r\nmore\n"), Ok(psk.clone()));
        assert_eq!(keys("pass phrase"), Ok(psk));
        for bad in ["", "\nafter\n", "hunter2\n", "hunter2 hunter2 \n"] {
            let err = keys(bad).unwrap_err();
            assert!(err.contains("--wifi-psk-file"), "{err}");
            assert!(!err.contains("hunter2"), "{err}");
        }
        std::fs::remove_file(&path).unwrap();
        assert!(first_line(&path).is_err());
    }

    /// An output re-assembles when the press adds to its rootfs or draws a fresh identity,
    /// and only an output that contains a rootfs can. Everything else streams the build's
    /// bytes.
    #[test]
    fn an_addition_or_a_fresh_identity_re_assembles_and_nothing_else_does() {
        let built = ImageIdentity::derive("turing-rk1/forky", "turing-rk1");
        let kept = PressIdentity::Built(built);
        let fresh = PressIdentity::Fresh {
            built,
            fresh: ImageIdentity::derive("a fresh seed", "turing-rk1"),
        };
        let empty = TreeAdditions::new("turing-rk1-forky", "turing-rk1/forky", &kept);
        assert!(!reassembles(ArtifactRole::Combined, &empty, &kept));
        assert!(reassembles(ArtifactRole::Combined, &empty, &fresh));
        assert!(reassembles(ArtifactRole::Rootfs, &empty, &fresh));
        assert!(!reassembles(ArtifactRole::Boot, &empty, &fresh));

        let tmp = tempfile::tempdir().unwrap();
        let site = tmp.path().join("site.conf");
        std::fs::write(&site, b"site\n").unwrap();
        let mut added = TreeAdditions::new("turing-rk1-forky", "turing-rk1/forky", &kept);
        added.copy(&site, "/etc/site.conf").unwrap();
        assert!(reassembles(ArtifactRole::Combined, &added, &kept));
        assert!(!reassembles(ArtifactRole::Boot, &added, &kept));
        // Every output with a rootfs has the credential name in its set. Only a
        // re-assembly under a generated password writes it; any other output clears it.
        let named = Some(tmp.path().join("c.img.credentials.toml"));
        let card = |additions, generated| {
            Planned::new(
                ArtifactRole::Combined,
                tmp.path().join("c.img"),
                additions,
                &kept,
                false,
                generated,
            )
        };
        for (additions, generated, writes) in [
            (&added, true, true),
            (&added, false, false),
            (&empty, true, false),
            (&empty, false, false),
        ] {
            let p = card(additions, generated);
            assert_eq!(p.credential, named);
            assert_eq!(p.writes_credential, writes, "generated {generated}");
            assert!(p.destinations().any(|d| Some(d) == named.as_deref()));
        }
        let boot = Planned::new(
            ArtifactRole::Boot,
            tmp.path().join("b.img"),
            &added,
            &kept,
            true,
            true,
        );
        assert!(boot.credential.is_none() && !boot.writes_credential);
        // Only an unchanged copy of the build's image is for anyone to read.
        assert_eq!(boot.access, Access::Umask);
        assert_eq!(card(&empty, true).access, Access::Umask);
        assert_eq!(card(&added, true).access, Access::Private);
        let personalized = Planned::new(
            ArtifactRole::Combined,
            tmp.path().join("c.img"),
            &empty,
            &kept,
            true,
            true,
        );
        assert!(!personalized.reassemble);
        assert_eq!(personalized.access, Access::Private);
    }

    /// `--credentials-group` resolves only for a press that writes a credential
    /// document, and its refusal says why none is written.
    #[test]
    fn a_credentials_group_needs_an_output_that_writes_a_document() {
        let tmp = tempfile::tempdir().unwrap();
        let kept = PressIdentity::Built(ImageIdentity::derive("turing-rk1/forky", "turing-rk1"));
        let empty = TreeAdditions::new("turing-rk1-forky", "turing-rk1/forky", &kept);
        let site = tmp.path().join("site.conf");
        std::fs::write(&site, b"site\n").unwrap();
        let mut added = TreeAdditions::new("turing-rk1-forky", "turing-rk1/forky", &kept);
        added.copy(&site, "/etc/site.conf").unwrap();
        let plan = |additions, generated| {
            vec![Planned::new(
                ArtifactRole::Combined,
                tmp.path().join("c.img"),
                additions,
                &kept,
                false,
                generated,
            )]
        };
        // The process's own effective group, which `/proc/self` is owned by.
        let egid = std::fs::metadata("/proc/self").unwrap().gid();

        assert_eq!(
            credentials_group(None, &plan(&empty, true), true).unwrap(),
            None
        );
        let group = credentials_group(Some(&egid.to_string()), &plan(&added, true), true)
            .unwrap()
            .expect("a re-assembly with a generated password writes a document");
        assert_eq!(group.gid(), egid);

        let streamed = credentials_group(Some(&egid.to_string()), &plan(&empty, true), true)
            .unwrap_err()
            .to_string();
        assert!(streamed.contains("streams the build's image"), "{streamed}");
        let supplied = credentials_group(Some(&egid.to_string()), &plan(&added, false), false)
            .unwrap_err()
            .to_string();
        assert!(
            supplied.contains("supplies its first-boot password hash"),
            "{supplied}"
        );
    }
}
