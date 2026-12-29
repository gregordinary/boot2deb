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
use crate::published::{read_secret, Check, PublishedImage};
use crate::render::{advise, print_event_at, Verbosity};
use boot2deb_core::model::{PasswordSource, ResolvedImage, ResolvedKernel};
use boot2deb_core::{BuildPoint, ConfigRoot};
use boot2deb_engine::event::Event;
use boot2deb_engine::tryboot;
use std::path::Path;
use std::time::Duration;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Run `try <recipe>`.
pub(crate) fn run(
    root: &ConfigRoot,
    point: BuildPoint,
    args: TryArgs,
    verbosity: Verbosity,
) -> Result<()> {
    let mut built = PublishedImage::load(root, point, &args.dirs)?;
    let reading = built.reading.take();
    let pinned = &built.pinned;
    let recipe = pinned.reference.as_str();
    let resolved = &pinned.build;
    // On a split build the boot image is not bootable under `-M virt`, and is not what
    // `try` tests.
    let (Some(resolved_image), Some(role)) = (&resolved.image, built.rootfs_role()) else {
        return Err(format!(
            "'{recipe}' builds only a bootloader — there is no image to boot; \
             `try` tests the userland of an image build"
        )
        .into());
    };
    let (row, _) = built.disk_image(role)?;
    let image = built.take(row, Check::Digest)?;

    // An image with another password would otherwise fail as a login that does not work.
    // `try` logs in with the first-boot password, which is the assertion that it works.
    built.check_password()?;
    let stem = &pinned.stem;
    let (user, password) = login_credential(
        resolved_image,
        args.password_file.as_deref(),
        &built
            .out_dir
            .join(boot2deb_core::credential::credential_name(stem)),
        &role.file_name(stem),
        recipe,
    )?;

    // The fixture root has the image's own suite and architecture, and the package cache
    // is the one every provisioner fills. It is still a root of `try`'s own, for the
    // reason [`tryboot::FixtureSpec`] gives, and it is no part of the build. So it comes
    // from the live archive whatever snapshot the lock captured.
    let keyring = crate::sandboxes::keyring(root, &resolved.distro, &args.keyring)?;
    let archive = crate::sandboxes::archive_for(resolved, None, None)?;
    let _reading = crate::workdir::lock_for_scratch(&built.work_dir, reading)?;
    let try_dir = built.work_dir.trial();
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
    if let ResolvedKernel::Distro(k) = &resolved_image.kernel {
        advise(format!(
            "this build ships {} itself, so the fixture kernel and the shipped kernel \
             coincide",
            k.package
        ));
    }

    let opts = tryboot::TryOptions {
        build: resolved,
        resolved_image,
        identity: built.identity(),
        image: &image,
        disk: try_dir.join(format!("{stem}.try.img")),
        fixture: &fixture,
        user: &user,
        password: &password,
        boot_timeout: Duration::from_secs(args.timeout),
        keep_disk: args.keep_disk,
    };
    let report = tryboot::try_boot(&opts, &sink)?;
    print_report(recipe, &report, args.keep_disk.then_some(&opts));
    Ok(())
}

/// Print what the boots of `recipe`'s image showed. `kept` is the run whose disk is still
/// there.
fn print_report(recipe: &str, report: &tryboot::TryReport, kept: Option<&tryboot::TryOptions>) {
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
    if let Some(opts) = kept {
        let password = match &report.disk_password {
            Some(password) => format!("password now '{password}'"),
            // The operator's own or the credentials file's, and not repeated here.
            None => "with the image's first-boot password".to_string(),
        };
        println!(
            "  disk kept at {} (account '{}', {password})",
            opts.disk.display(),
            opts.user
        );
    }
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
            let password = read_secret(path, "--password-file")?;
            Ok((image.user.clone(), password))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boot2deb_core::model::{Overrides, PasswordSourceKind};
    use boot2deb_core::resolve_recipe;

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
                .to_toml()
                .unwrap(),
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
}
