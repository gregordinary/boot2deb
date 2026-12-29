//! `try`: boot a built image under QEMU before it is flashed. See
//! [`boot2deb_engine::tryboot`] for what the run asserts and how the guest is
//! driven.
//!
//! This module handles the config half. It locates the recipe's image artifact through
//! the point's artifact inventory. It checks the first-boot password the image stage
//! recorded against the one the recipe resolves to now. It takes the password to log in with
//! from the image's credential document, or for a supplied password from the operator's
//! `--password-file`. It says where the fixture root is provisioned from, and reports the
//! result.

use crate::args::TryArgs;
use crate::fsutil::absolutize;
use crate::render::{print_event_at, Verbosity};
use boot2deb_core::model::{Overrides, PasswordRecord, PasswordSource, ResolvedImage};
use boot2deb_core::{resolve_recipe, ConfigRoot};
use boot2deb_engine::event::Event;
use boot2deb_engine::tryboot;
use std::path::Path;
use std::time::Duration;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub(crate) fn run(
    root: &ConfigRoot,
    recipe: &str,
    args: TryArgs,
    verbosity: Verbosity,
) -> Result<()> {
    let point = crate::config::build_point(recipe, Vec::new())?;
    let reference = point.reference();
    let recipe = reference.as_str();
    let stem = point.artifact_stem();

    let resolved = resolve_recipe(root, recipe, &Overrides::default())?;
    let Some(resolved_image) = resolved.image.as_ref() else {
        return Err(format!(
            "'{recipe}' builds only a bootloader — there is no image to boot; \
             `try` tests the userland of an image build"
        )
        .into());
    };

    let work_dir = crate::workdir::work_dir_for(root, recipe, args.work_dir.clone());
    let reading = crate::workdir::lock_for_reading(&work_dir, false)?;
    let out_dir = absolutize(
        args.out_dir
            .clone()
            .unwrap_or_else(|| work_dir.join("artifacts")),
    );

    // The artifact that contains the rootfs — on a split build the boot image is
    // not bootable under `-M virt` and is not what `try` tests. Taken through the
    // point's artifact inventory: the image stage's entry for the current lock and
    // layout, and the file's bytes as that entry records them.
    let role = boot2deb_core::press::roles(&resolved)
        .into_iter()
        .find(|r| r.contains_rootfs())
        .expect("an image build has a rootfs-containing artifact");
    let inventory = crate::inventory::load(&out_dir, &stem)?;
    let entry = crate::inventory::current(
        &inventory,
        boot2deb_core::inventory::Stage::Image,
        &crate::inventory::lock_digest(root, &point)?,
        &out_dir,
        recipe,
    )?;
    if entry.layout != Some(resolved.layout) {
        return Err(format!(
            "the build laid the image out {}, and the recipe resolves {} — rebuild it",
            entry
                .layout
                .map_or_else(|| "with no recorded layout".to_string(), |l| l.to_string()),
            resolved.layout
        )
        .into());
    }
    let row = entry.disk_image(role).ok_or_else(|| {
        format!(
            "the build published no {} — run `boot2deb build {recipe}`",
            role.describe()
        )
    })?;
    let image = crate::inventory::verified(&out_dir, row)?;

    // The image must still have the password the recipe resolves to. The password is
    // config, not a pin, so an image built before the hash or the expiry changed is still
    // current under the same lock, and would otherwise fail as a login that does not work.
    check_password(
        entry.first_boot_password.as_ref(),
        &resolved_image.first_boot_password.record(),
        recipe,
    )?;

    // `try` logs in with the first-boot password, which is the assertion that it works.
    let cred_path = out_dir.join(boot2deb_core::credential::credential_name(&stem));
    let (user, password) = login_credential(
        resolved_image,
        args.password_file.as_deref(),
        &cred_path,
        &role.file_name(&stem),
        recipe,
    )?;

    // Where the fixture root is provisioned from. It is the image's own suite and
    // architecture, resolved against the same archive and cached in the same download
    // cache the build's provisioner runs use — but it is a root of `try`'s own, for
    // the reason [`tryboot::FixtureSpec`] gives.
    let keyring = crate::sandboxes::keyring(root, &resolved.distro, args.keyring.clone(), false)?;
    let archive = boot2deb_engine::Archive::resolve(
        &resolved.distro,
        None,
        boot2deb_core::lock::SnapshotMode::Off,
    )?;
    let _reading = crate::workdir::lock_for_scratch(&work_dir, reading)?;
    let try_dir = work_dir.join("try");
    let _trial = crate::workdir::lock_trial(&try_dir)?;

    let sink = move |e: Event| print_event_at(verbosity, &e);
    let fixture = {
        let step = boot2deb_engine::Step::start(&sink, tryboot::FIXTURE_STAGE);
        let fixture = tryboot::fixture_kernel(
            &tryboot::FixtureSpec {
                arch: resolved.arch,
                kernel: tryboot::fixture_package(&resolved.distro, resolved.arch)?,
                archive: &archive,
                components: &resolved.distro.components,
                keyring: &keyring,
                packages: &crate::config::package_cache(root),
                scratch_dir: &try_dir,
                // The firmware the UEFI phase boots an efi image's ESP under.
                uefi: resolved_image
                    .loader
                    .as_ref()
                    .is_some_and(|l| l.efi().is_some()),
            },
            &try_dir.join("fixture"),
            args.refresh_fixture,
            &step,
        )?;
        step.finish();
        fixture
    };

    // A distro-package kernel build boots the same kernel it ships; say so, per
    // the honest framing that the kernel here is a fixture.
    if let Some(boot2deb_core::model::ResolvedKernel::Distro(k)) =
        resolved.image.as_ref().map(|i| &i.kernel)
    {
        println!(
            "note: this build ships {} itself, so the fixture kernel and the shipped \
             kernel coincide",
            k.package
        );
    }

    let opts = tryboot::TryOptions {
        build: &resolved,
        resolved_image,
        identity: boot2deb_engine::image::ImageIdentity::derive(recipe, &resolved.device),
        image: &image,
        disk: try_dir.join(format!("{stem}.try.img")),
        fixture: &fixture,
        user: &user,
        password: &password,
        boot_timeout: Duration::from_secs(args.timeout),
        keep_disk: args.keep_disk,
    };
    let report = tryboot::try_boot(&opts, &sink)?;

    println!("try {recipe}: PASS");
    if let Some(uefi) = &report.uefi {
        println!(
            "  UEFI boot    firmware -> GRUB (removable path) -> Linux {} running ({})",
            uefi.kernel, uefi.cpu
        );
    }
    println!(
        "  first boot   {}, first-boot completed, selftest: {}",
        report.first.state, report.first.selftest
    );
    println!(
        "  second boot  {}, first-boot did not re-run, selftest: {}",
        report.second.state, report.second.selftest
    );
    if args.keep_disk {
        let password = match &report.disk_password {
            Some(password) => format!("password now '{password}'"),
            // The operator's own or the credentials file's, and not repeated here.
            None => "with the image's first-boot password".to_string(),
        };
        println!(
            "  disk kept at {} (account '{user}', {password})",
            opts.disk.display()
        );
    }
    Ok(())
}

/// Hold the first-boot password the image stage recorded (`built`) to the one the recipe
/// resolves to now, refusing with "rebuild" when they differ or nothing was recorded.
fn check_password(
    built: Option<&PasswordRecord>,
    now: &PasswordRecord,
    recipe: &str,
) -> Result<()> {
    let why = match built {
        Some(built) => match built.mismatch(now) {
            Some(why) => why,
            None => return Ok(()),
        },
        None => "the build recorded no first-boot password for its image".to_string(),
    };
    Err(format!("{why} — rebuild: boot2deb build {recipe}").into())
}

/// The account and password `try` logs in with.
///
/// A generated password is read from the image's credential document at `cred_path`, its
/// only source, which must name `image_file` as the image it opens. A supplied one is the
/// first line of `password_file`, since the build never saw it. Each source refuses the
/// other's input: a password file beside a generated password would test a password the
/// image does not have.
fn login_credential(
    image: &ResolvedImage,
    password_file: Option<&Path>,
    cred_path: &Path,
    image_file: &str,
    recipe: &str,
) -> Result<(String, String)> {
    match (&image.first_boot_password.source, password_file) {
        (PasswordSource::Generated { .. }, Some(_)) => Err(format!(
            "--password-file is for a supplied first-boot password, and {recipe} generates \
             one: `try` logs in with the password in {}",
            cred_path.display()
        )
        .into()),
        (PasswordSource::Generated { .. }, None) => {
            let text = std::fs::read_to_string(cred_path).map_err(|e| {
                format!(
                    "no credential document at {} ({e}) — `try` logs in with the generated \
                     first-boot password recorded there; run `boot2deb build {recipe}` first",
                    cred_path.display()
                )
            })?;
            let credential = boot2deb_core::credential::FirstBootCredential::from_toml_str(
                &text,
                &cred_path.display().to_string(),
            )?;
            if credential.image != image_file {
                return Err(format!(
                    "{} is the password for {}, not for {image_file} — rebuild: boot2deb \
                     build {recipe}",
                    cred_path.display(),
                    credential.image,
                )
                .into());
            }
            Ok((credential.user, credential.password))
        }
        (PasswordSource::Supplied { .. }, None) => Err(format!(
            "{recipe}'s first-boot password is supplied, so the build never saw it — pass \
             the plaintext's file: boot2deb try {recipe} --password-file <path>"
        )
        .into()),
        (PasswordSource::Supplied { .. }, Some(path)) => {
            let text = std::fs::read_to_string(path)
                .map_err(|e| format!("cannot read --password-file {} ({e})", path.display()))?;
            let line = text.lines().next().unwrap_or_default();
            if line.is_empty() {
                return Err(format!(
                    "--password-file {}: the first line is empty; it holds the plaintext of \
                     the supplied first-boot password",
                    path.display()
                )
                .into());
            }
            Ok((image.user.clone(), line.to_string()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boot2deb_core::model::PasswordSourceKind;

    const HASH: &str = "$y$j9T$gvKlIol.znHQIkCtXFT1S0$.30Z0ypfuSvsVWCFep4UYIalkRvfBr.AlJ7HbK6P8a3";

    /// The fixture recipe's image, with its first-boot password from `overrides`.
    fn image(overrides: Overrides) -> ResolvedImage {
        resolve_recipe(
            &crate::testsupport::repo_root(),
            "turing-rk1/forky",
            &overrides,
        )
        .unwrap()
        .image
        .unwrap()
    }

    fn supplied() -> Overrides {
        Overrides {
            first_boot_password: Some(PasswordSourceKind::Supplied),
            first_boot_password_hash: Some(HASH.to_string()),
            ..Overrides::default()
        }
    }

    /// A supplied password comes from the operator's file and nowhere else; a generated
    /// one from the credential document and nowhere else.
    #[test]
    fn each_source_takes_its_password_from_its_own_place() {
        let tmp = tempfile::tempdir().unwrap();
        let cred = tmp.path().join("p.credentials.toml");
        let file = tmp.path().join("pw");
        std::fs::write(&file, "correct horse\nignored\n").unwrap();

        let supplied = image(supplied());
        let err = login_credential(&supplied, None, &cred, "p.img", "r/x")
            .unwrap_err()
            .to_string();
        assert!(err.contains("--password-file <path>"), "{err}");
        assert_eq!(
            login_credential(&supplied, Some(&file), &cred, "p.img", "r/x").unwrap(),
            ("debian".to_string(), "correct horse".to_string())
        );
        std::fs::write(&file, "\nsecond line\n").unwrap();
        assert!(
            login_credential(&supplied, Some(&file), &cred, "p.img", "r/x")
                .unwrap_err()
                .to_string()
                .contains("first line is empty")
        );

        let generated = image(Overrides::default());
        let err = login_credential(&generated, Some(&file), &cred, "p.img", "r/x")
            .unwrap_err()
            .to_string();
        assert!(err.contains("generates one"), "{err}");
        std::fs::write(
            &cred,
            boot2deb_core::credential::FirstBootCredential::new("p.img", "debian", "Kp7", true)
                .to_toml(),
        )
        .unwrap();
        assert_eq!(
            login_credential(&generated, None, &cred, "p.img", "r/x").unwrap(),
            ("debian".to_string(), "Kp7".to_string())
        );
        // A document for another image is not this image's password.
        assert!(login_credential(&generated, None, &cred, "q.img", "r/x")
            .unwrap_err()
            .to_string()
            .contains("not for q.img"));
    }

    /// An image whose recorded password is not the recipe's is refused before booting,
    /// and the refusal names both, never the hash.
    #[test]
    fn an_image_built_with_another_password_is_refused_before_booting() {
        let now = image(supplied()).first_boot_password.record();
        assert!(check_password(Some(&now), &now, "r/x").is_ok());

        let generated = image(Overrides::default()).first_boot_password.record();
        let err = check_password(Some(&generated), &now, "r/x")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("the image's first-boot password is generated"),
            "{err}"
        );
        assert!(err.ends_with("rebuild: boot2deb build r/x"), "{err}");
        assert!(!err.contains(HASH), "{err}");

        let mut standing = now.clone();
        standing.expires = false;
        assert!(check_password(Some(&standing), &now, "r/x").is_err());
        assert!(check_password(None, &now, "r/x")
            .unwrap_err()
            .to_string()
            .contains("recorded no first-boot password"));
    }
}
