//! `seed`: rewrite the per-unit seed partition of an already-pressed image file.
//!
//! The smaller half of `press`'s personalization, for the file that already exists.
//! No recipe, and no artifacts: the file is the whole input. The seed partition is
//! found in the file's own partition table. That is by its label (`b2d-seed`) on a GPT
//! disk, and by its FAT12 type on an MBR one. With no keys the seed resets to the empty
//! template.
//!
//! Deliberately a *file* operation. boot2deb does not write devices, so a block
//! device is refused by name. A card that is already written is re-personalized by
//! editing `seed.txt` on its `B2D-SEED` volume from any machine, which is the
//! seed's whole design.
//!
//! A file that is given a Wi-Fi passphrase is made readable by its owner only, before the
//! passphrase is written.

use crate::args::SeedArgs;
use crate::render::{print_event_at, Verbosity};
use boot2deb_engine::event::{Event, Step};
use boot2deb_engine::press::seed;
use std::path::Path;

/// Run `seed <image-file> [...]`.
pub(crate) fn run(
    image: &Path,
    args: SeedArgs,
    verbosity: Verbosity,
) -> Result<(), Box<dyn std::error::Error>> {
    let meta =
        std::fs::metadata(image).map_err(|e| format!("cannot read {}: {e}", image.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "{} is not a regular file. boot2deb does not write devices — for a card \
             that is already written, edit seed.txt on its B2D-SEED volume directly",
            image.display()
        )
        .into());
    }

    let keys = super::press::seed_keys(&args.keys)?.unwrap_or_default();
    if args.dry_run {
        println!(
            "would rewrite the seed partition of {}: {}",
            image.display(),
            describe(&keys)
        );
        println!("dry run: nothing was written");
        return Ok(());
    }

    let sink = move |e: Event| print_event_at(verbosity, &e);
    let step = Step::start(&sink, "seed");
    if keys.wifi_psk.is_some() {
        if let Err(e) = make_private(image, &meta) {
            step.log(format!(
                "warning: {} will contain the Wi-Fi passphrase, and it stays readable by \
                 other users ({e})",
                image.display()
            ));
        }
    }
    seed::rewrite_seed(image, &keys, super::press::now_secs())?;
    step.log(format!(
        "rewrote the seed partition of {}: {}",
        image.display(),
        describe(&keys)
    ));
    step.finish();
    Ok(())
}

/// Take `image`, whose metadata is `meta`, away from every user but its owner.
fn make_private(image: &Path, meta: &std::fs::Metadata) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = meta.permissions().mode() & 0o7777;
    if mode & 0o077 == 0 {
        return Ok(());
    }
    std::fs::set_permissions(image, std::fs::Permissions::from_mode(mode & !0o077))
}

/// What the seed now says, for the log line and the dry run.
fn describe(keys: &seed::SeedKeys) -> String {
    if keys.is_empty() {
        "reset to the empty template".into()
    } else {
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
            parts.push(format!("static ip {ip}"));
        }
        parts.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Only the other users' access goes. The owner's stays as it was.
    #[test]
    fn a_file_given_a_secret_is_taken_from_every_user_but_its_owner() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("card.img");
        std::fs::write(&image, b"disk").unwrap();
        for (before, after) in [(0o644, 0o600), (0o770, 0o700), (0o400, 0o400)] {
            std::fs::set_permissions(&image, std::fs::Permissions::from_mode(before)).unwrap();
            make_private(&image, &std::fs::metadata(&image).unwrap()).unwrap();
            let mode = std::fs::metadata(&image).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, after);
        }
    }
}
