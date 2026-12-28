//! The identifiers a pressed image contains: the build's, or a set drawn for one medium.
//!
//! Every build of a recipe derives the same identifiers
//! ([`ImageIdentity::derive`]). Every medium written from its image therefore contains the
//! same GPT disk GUID, root PARTUUID, ext4 UUID, seed serial, and kernel-slot GUIDs. Two
//! such media in one machine look the same to the initramfs. It roots on the first
//! partition it finds with the PARTUUID it was given, which can be the other disk's.
//!
//! A press with [`PressIdentity::Fresh`] gives its one medium identifiers no other image
//! contains. The re-assembly stamps them into the GPT, the superblock, and the seed volume
//! as it lays those out. The tree is the rest of the work, because the build wrote the
//! root PARTUUID into it:
//!
//! | File | Who wrote the build's identifiers there | What the press does |
//! | --- | --- | --- |
//! | `/etc/fstab` | the rootfs node | swaps the root `PARTUUID=`, and the boot volume's where the image has one |
//! | `/boot/extlinux/extlinux.conf` | `mk_extlinux`, from fstab, under the `extlinux` loader | swaps every `root=PARTUUID=` |
//! | `/boot/grub/grub.cfg` | `update-grub`, under the `efi` loader | swaps every root PARTUUID and every ext4 UUID |
//! | `/boot/firmware/cmdline.txt` | the `rpi-firmware` kernel hook, from fstab | swaps the `root=PARTUUID=` |
//! | `/boot/depthcharge/*.img` | `depthchargectl`, from fstab, on a `depthcharge` board | replaces it with the kernel re-signed for the new root |
//!
//! Under an MBR every PARTUUID is the disk signature and an entry number, so a fresh
//! signature changes each of them. The press rewrites each where the tree contains it.
//! An EFI system partition's files contain no identifier: GRUB's core image finds the
//! rootfs as a partition number on the disk it was loaded from. The press formats the
//! boot volume afresh, under the fresh PARTUUID and serial.
//!
//! The press then checks every file under `/etc` and `/boot` for any of the build's
//! identifiers, and refuses the image when one is left. A file nothing here rewrites is
//! one the press cannot vouch for.

use crate::error::EngineError;
use crate::image::{ImageIdentity, PartUuids};
use boot2deb_core::model::{ImageBuild, Loader, ResolvedBoot};
use ferrosys::{EntryKind, FileContent, FileRange, SourceEntry};
use std::collections::HashMap;
use std::path::PathBuf;
use uuid::Uuid;

/// The identifiers a pressed image contains.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PressIdentity {
    /// The build's own identifiers, derived from the recipe. A streamed press keeps
    /// these by construction, because it copies the build's bytes.
    Built(ImageIdentity),
    /// Identifiers drawn for this one medium ([`ImageIdentity::fresh`]), which replace
    /// the build's in the GPT, the superblock, the seed volume, and the tree. Only a
    /// re-assembly can write them.
    Fresh {
        /// The identifiers the build derived. The kept rootfs contains them, and the
        /// press replaces them.
        built: ImageIdentity,
        /// The identifiers this medium contains instead.
        fresh: ImageIdentity,
    },
}

impl PressIdentity {
    /// The identifiers the pressed image contains on disk.
    #[must_use]
    pub fn pressed(&self) -> ImageIdentity {
        match self {
            PressIdentity::Built(identity) => *identity,
            PressIdentity::Fresh { fresh, .. } => *fresh,
        }
    }

    /// The identifiers the build derived, which the kept artifacts contain.
    #[must_use]
    pub fn built(&self) -> ImageIdentity {
        match self {
            PressIdentity::Built(identity)
            | PressIdentity::Fresh {
                built: identity, ..
            } => *identity,
        }
    }

    /// Whether this press draws identifiers of its own.
    #[must_use]
    pub fn is_fresh(&self) -> bool {
        matches!(self, PressIdentity::Fresh { .. })
    }
}

/// The root entry in `/etc/fstab`, which the rootfs node writes on every image.
const FSTAB: &[u8] = b"/etc/fstab";

/// The u-boot menu `mk_extlinux` writes under the `extlinux` loader.
const EXTLINUX_CONF: &[u8] = b"/boot/extlinux/extlinux.conf";

/// The GRUB menu `update-grub` writes under the `efi` loader.
const GRUB_CFG: &[u8] = b"/boot/grub/grub.cfg";

/// The kernel command line the `rpi-firmware` kernel hook writes onto the boot volume.
const FIRMWARE_CMDLINE: &[u8] = b"/boot/firmware/cmdline.txt";

/// The tree prefixes [`TreeRekey::check`] reads. Configuration lives in the first, and
/// the boot payloads and bootloader menu in the second.
const CHECKED_PREFIXES: [&[u8]; 2] = [b"/etc/", b"/boot/"];

/// How often a rewritten file contains the build's root PARTUUID.
#[derive(Debug, Clone, Copy)]
enum Occurrences {
    /// Exactly once, as the one root line of `/etc/fstab`.
    Once,
    /// One or more times: one per boot entry of a menu, and more where GRUB's menu
    /// identifies the filesystem it searches for.
    AtLeastOnce,
}

/// The rewrite a fresh identity makes to the tree a press re-assembles.
///
/// Built by [`press_image`](crate::image::press_image) and applied through the format's
/// entry list, so every change happens to the parsed tree and no file is staged on disk.
/// The one exception is the signed kernel, which the image node re-signs before the format
/// because the kernel slot needs it too.
#[derive(Debug)]
pub(crate) struct TreeRekey {
    /// The identifiers the build derived, and the PARTUUIDs they give the image's
    /// partitions, which the tree contains.
    built: (ImageIdentity, PartUuids),
    /// The identifiers and PARTUUIDs that replace them.
    fresh: (ImageIdentity, PartUuids),
    /// The image's loader, which decides the menu that identifies the root. `None`
    /// under a boot method whose firmware loads the kernel itself.
    loader: Option<Loader>,
    /// Whether the image boots through `rpi-firmware`, whose kernel hook writes the root
    /// PARTUUID into the boot volume's `cmdline.txt`.
    firmware_cmdline: bool,
    /// The tree path of the signed kernel image, and the re-signed file that replaces it.
    kpart: Option<(Vec<u8>, PathBuf)>,
}

impl TreeRekey {
    /// The rewrite from `built` to `fresh` for `ib`'s image, each identity paired with
    /// the PARTUUIDs it gives the image's partitions
    /// ([`part_uuids`](crate::image::part_uuids)).
    pub(crate) fn new(
        ib: ImageBuild,
        built: (ImageIdentity, PartUuids),
        fresh: (ImageIdentity, PartUuids),
    ) -> Self {
        TreeRekey {
            built,
            fresh,
            loader: ib.image.loader.as_ref().map(|l| l.loader()),
            firmware_cmdline: matches!(ib.build.boot, ResolvedBoot::RpiFirmware(_)),
            kpart: None,
        }
    }

    /// Replace the tree's signed kernel image at `tree_path` with `resigned`, the file
    /// the image node re-signed for the fresh root and places in the kernel slot.
    pub(crate) fn with_kpart(mut self, tree_path: Vec<u8>, resigned: PathBuf) -> Self {
        self.kpart = Some((tree_path, resigned));
        self
    }

    /// Rewrite the tree's references to the build's root PARTUUID. Returns one log line
    /// per file changed.
    ///
    /// Each rewritten entry keeps its mode, ownership, times, and extended attributes, so
    /// only its content differs from the build's.
    ///
    /// # Errors
    ///
    /// [`EngineError::IdentityRewrite`] when a file the loader or boot method writes is
    /// missing, is not a regular file, or does not name the build's identifiers the way
    /// the build writes them.
    pub(crate) fn apply(&self, entries: &mut [SourceEntry]) -> Result<Vec<String>, EngineError> {
        let ((built, built_ids), (fresh, fresh_ids)) = (&self.built, &self.fresh);
        let old = built_ids.rootfs.to_string();
        let new = fresh_ids.rootfs.to_string();
        let mut log = Vec::new();

        let count = rewrite_text(
            entries,
            FSTAB,
            &format!("PARTUUID={old}"),
            &format!("PARTUUID={new}"),
            Occurrences::Once,
        )?;
        log.push(format!(
            "rewrote /etc/fstab: root PARTUUID {old} is now {new} ({count} line)"
        ));
        if let (Some(volume_old), Some(volume_new)) = (built_ids.boot_volume, fresh_ids.boot_volume)
        {
            rewrite_text(
                entries,
                FSTAB,
                &format!("PARTUUID={volume_old}"),
                &format!("PARTUUID={volume_new}"),
                Occurrences::Once,
            )?;
            log.push(format!(
                "rewrote /etc/fstab: boot volume PARTUUID {volume_old} is now {volume_new}"
            ));
        }
        if self.firmware_cmdline {
            rewrite_text(
                entries,
                FIRMWARE_CMDLINE,
                &format!("root=PARTUUID={old}"),
                &format!("root=PARTUUID={new}"),
                Occurrences::Once,
            )?;
            log.push(format!(
                "rewrote /boot/firmware/cmdline.txt: the kernel roots on {new}"
            ));
        }
        match self.loader {
            Some(Loader::Extlinux) => {
                let count = rewrite_text(
                    entries,
                    EXTLINUX_CONF,
                    &format!("root=PARTUUID={old}"),
                    &format!("root=PARTUUID={new}"),
                    Occurrences::AtLeastOnce,
                )?;
                log.push(format!(
                    "rewrote /boot/extlinux/extlinux.conf: {count} boot entry(ies) root on {new}"
                ));
            }
            Some(Loader::Efi) => {
                // update-grub writes the root partition on each boot entry's command line
                // and the root filesystem in the search that finds /boot, so both
                // identifiers move, every time either appears.
                let roots = rewrite_text(entries, GRUB_CFG, &old, &new, Occurrences::AtLeastOnce)?;
                let (fs_old, fs_new) = (hyphenated(built.ext4_uuid), hyphenated(fresh.ext4_uuid));
                let searches = rewrite_text(
                    entries,
                    GRUB_CFG,
                    &fs_old,
                    &fs_new,
                    Occurrences::AtLeastOnce,
                )?;
                log.push(format!(
                    "rewrote /boot/grub/grub.cfg: {roots} root PARTUUID(s) and {searches} \
                     filesystem UUID(s) now name {new} and {fs_new}"
                ));
            }
            None => {}
        }
        if let Some((tree_path, resigned)) = &self.kpart {
            let len = std::fs::metadata(resigned)
                .map_err(|s| EngineError::io(resigned, s))?
                .len();
            let entry = regular_file(entries, tree_path)?;
            entry.kind = EntryKind::File(FileContent::Range(FileRange::at_path(
                resigned.clone(),
                0,
                len,
            )));
            log.push(format!(
                "replaced {} with the kernel partition re-signed for {new}",
                printable(tree_path)
            ));
        }
        Ok(log)
    }

    /// Refuse a tree in which a file under `/etc` or `/boot` still contains one of the
    /// build's identifiers.
    ///
    /// It runs over the merged tree, additions included, so it also catches a copied file
    /// that contains the build's root identifier. It reads every regular file under the
    /// two prefixes, and matches each identifier as the build writes it (a hyphenated
    /// UUID, or an MBR PARTUUID), in either case.
    ///
    /// # Errors
    ///
    /// [`EngineError::IdentityRewrite`] giving each file found and the identifier it
    /// contains. [`EngineError::Ext4Format`] when a file's content cannot be read.
    pub(crate) fn check(&self, entries: &[SourceEntry]) -> Result<(), EngineError> {
        let names = identifier_names(&self.built.0, &self.built.1);
        let mut found = Vec::new();
        for entry in entries {
            if !CHECKED_PREFIXES.iter().any(|p| entry.path.starts_with(p)) {
                continue;
            }
            let EntryKind::File(content) = &entry.kind else {
                continue;
            };
            let bytes = content.read().map_err(|s| EngineError::Ext4Format {
                detail: format!("reading {}: {s}", printable(&entry.path)),
            })?;
            if let Some(name) = first_identifier(&bytes, &names) {
                found.push(format!("{} (the build's {name})", printable(&entry.path)));
            }
        }
        if found.is_empty() {
            return Ok(());
        }
        Err(EngineError::IdentityRewrite {
            detail: format!(
                "{} still name the build's identifiers, and the press does not rewrite them: {}",
                if found.len() == 1 { "a file" } else { "files" },
                found.join(", ")
            ),
        })
    }
}

/// Replace every `old` in the text file at `path` with `new`, holding the count to
/// `rule`. Returns the count.
fn rewrite_text(
    entries: &mut [SourceEntry],
    path: &[u8],
    old: &str,
    new: &str,
    rule: Occurrences,
) -> Result<usize, EngineError> {
    let entry = regular_file(entries, path)?;
    let EntryKind::File(content) = &entry.kind else {
        unreachable!("regular_file returns only regular files");
    };
    let bytes = content.read().map_err(|s| EngineError::Ext4Format {
        detail: format!("reading {}: {s}", printable(path)),
    })?;
    let text = String::from_utf8(bytes.into_owned()).map_err(|_| EngineError::IdentityRewrite {
        detail: format!("{} is not UTF-8 text", printable(path)),
    })?;
    let count = text.matches(old).count();
    let expected = match rule {
        Occurrences::Once => count == 1,
        Occurrences::AtLeastOnce => count >= 1,
    };
    if !expected {
        return Err(EngineError::IdentityRewrite {
            detail: format!(
                "{} names `{old}` {count} time(s), where the build writes it {}",
                printable(path),
                match rule {
                    Occurrences::Once => "exactly once",
                    Occurrences::AtLeastOnce => "at least once",
                }
            ),
        });
    }
    entry.kind = EntryKind::File(FileContent::Owned(text.replace(old, new).into_bytes()));
    Ok(count)
}

/// The regular-file entry at `path`.
fn regular_file<'a>(
    entries: &'a mut [SourceEntry],
    path: &[u8],
) -> Result<&'a mut SourceEntry, EngineError> {
    let entry = entries.iter_mut().find(|e| e.path == path).ok_or_else(|| {
        EngineError::IdentityRewrite {
            detail: format!(
                "the rootfs contains no {}, which the build writes the root PARTUUID into",
                printable(path)
            ),
        }
    })?;
    if !matches!(entry.kind, EntryKind::File(_)) {
        return Err(EngineError::IdentityRewrite {
            detail: format!("{} in the rootfs is not a regular file", printable(path)),
        });
    }
    Ok(entry)
}

/// Every identifier the build wrote, as text, grouped by length: each length maps the
/// lowercase spellings to what they identify.
type Identifiers = Vec<(usize, HashMap<Vec<u8>, &'static str>)>;

/// Each of `identity`'s identifiers in lowercase hyphenated form, and each PARTUUID in
/// `ids` as the kernel writes it, mapped to its name.
fn identifier_names(identity: &ImageIdentity, ids: &PartUuids) -> Identifiers {
    let mut by_len: std::collections::BTreeMap<usize, HashMap<Vec<u8>, &'static str>> =
        std::collections::BTreeMap::new();
    let mut add = |text: String, name: &'static str| {
        by_len
            .entry(text.len())
            .or_default()
            .insert(text.into_bytes(), name);
    };
    add(hyphenated(identity.ext4_uuid), "ext4 UUID");
    add(hyphenated(identity.disk_guid), "disk GUID");
    for slot in identity.kpart_guids {
        add(hyphenated(slot), "kernel-slot GUID");
    }
    add(hyphenated(identity.rootfs_partuuid), "root PARTUUID");
    add(hyphenated(identity.seed_partuuid), "seed PARTUUID");
    add(
        hyphenated(identity.boot_volume_partuuid),
        "boot volume PARTUUID",
    );
    for (id, name) in ids.named() {
        add(id.to_string(), name);
    }
    by_len.into_iter().collect()
}

/// The name of the first identifier in `names` that `bytes` contains, in either case.
///
/// One pass per length: a window is compared only where its ninth byte is a hyphen, as
/// it is in both a UUID's spelling and an MBR PARTUUID's.
fn first_identifier(bytes: &[u8], names: &Identifiers) -> Option<&'static str> {
    names.iter().find_map(|(len, spellings)| {
        bytes.windows(*len).find_map(|window| {
            if window[8] != b'-' {
                return None;
            }
            spellings.get(&window.to_ascii_lowercase()).copied()
        })
    })
}

/// A UUID in the lowercase hyphenated form the build writes everywhere it uses one.
fn hyphenated(uuid: Uuid) -> String {
    uuid.hyphenated().to_string().to_ascii_lowercase()
}

/// An entry path for a message.
fn printable(path: &[u8]) -> String {
    String::from_utf8_lossy(path).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use boot2deb_core::{resolve_recipe, ConfigRoot, Overrides};
    use ferrosys::{Metadata, Timestamp};

    fn repo_root() -> ConfigRoot {
        ConfigRoot::new(
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .ancestors()
                .nth(2)
                .unwrap()
                .to_path_buf(),
        )
    }

    /// The rewrite from `built` to `fresh` for `recipe`'s image under `loader`, with the
    /// PARTUUIDs each identity gives its partitions.
    fn rekey_of(
        recipe: &str,
        loader: Option<Loader>,
        built: ImageIdentity,
        fresh: ImageIdentity,
    ) -> TreeRekey {
        let build = resolve_recipe(
            &repo_root(),
            recipe,
            &Overrides {
                loader,
                ..Overrides::default()
            },
        )
        .unwrap();
        let ib = build.as_image().expect("an image recipe");
        let ids = |identity| crate::image::part_uuids(ib, &identity).unwrap();
        TreeRekey::new(ib, (built, ids(built)), (fresh, ids(fresh)))
    }

    fn file(path: &str, body: &str) -> SourceEntry {
        SourceEntry::new(
            path,
            EntryKind::File(FileContent::Owned(body.as_bytes().to_vec())),
            Metadata::new(0o644, Timestamp::from_secs(1_700_000_000)),
        )
    }

    fn body(entries: &[SourceEntry], path: &str) -> String {
        let entry = entries.iter().find(|e| e.path == path.as_bytes()).unwrap();
        let EntryKind::File(content) = &entry.kind else {
            panic!("{path} is a file");
        };
        String::from_utf8(content.read().unwrap().into_owned()).unwrap()
    }

    fn identities() -> (ImageIdentity, ImageIdentity) {
        (
            ImageIdentity::derive("turing-rk1/forky", "turing-rk1"),
            ImageIdentity::derive("a fresh seed", "turing-rk1"),
        )
    }

    fn fstab(root: Uuid) -> String {
        format!(
            "# regenerate extlinux.conf via /boot/mk_extlinux after editing the root entry\n\
             PARTUUID={}\t/\text4\terrors=remount-ro\t0      1\n\
             LABEL=data\t/srv\text4\tnofail\t0 2\n",
            hyphenated(root)
        )
    }

    fn extlinux(root: Uuid) -> String {
        format!(
            "default l0\nlabel l0\n\tappend root=PARTUUID={0} rw rootwait\n\
             label l1\n\tappend root=PARTUUID={0} rw rootwait single\n",
            hyphenated(root)
        )
    }

    #[test]
    fn a_fresh_identity_contains_the_fresh_ids_and_remembers_the_builds() {
        let (built, fresh) = identities();
        let id = PressIdentity::Fresh { built, fresh };
        assert_eq!(id.pressed(), fresh);
        assert_eq!(id.built(), built);
        assert!(id.is_fresh());
        let id = PressIdentity::Built(built);
        assert_eq!(id.pressed(), built);
        assert!(!id.is_fresh());
    }

    #[test]
    fn an_rkbin_tree_has_its_fstab_and_every_extlinux_entry_rewritten() {
        let (built, fresh) = identities();
        let mut entries = vec![
            file("/etc/fstab", &fstab(built.rootfs_partuuid)),
            file(
                "/boot/extlinux/extlinux.conf",
                &extlinux(built.rootfs_partuuid),
            ),
            file("/etc/hostname", "turing-rk1\n"),
        ];
        let rekey = rekey_of("turing-rk1/forky", None, built, fresh);
        rekey.apply(&mut entries).unwrap();
        assert_eq!(body(&entries, "/etc/fstab"), fstab(fresh.rootfs_partuuid));
        assert_eq!(
            body(&entries, "/boot/extlinux/extlinux.conf"),
            extlinux(fresh.rootfs_partuuid)
        );
        // The rest of the tree is the build's.
        assert_eq!(body(&entries, "/etc/hostname"), "turing-rk1\n");
        rekey.check(&entries).unwrap();
    }

    #[test]
    fn a_file_that_does_not_name_the_builds_root_as_the_build_writes_it_is_refused() {
        let (built, fresh) = identities();
        let rekey = rekey_of("turing-rk1/forky", None, built, fresh);

        // An fstab already naming another root: this is not the build's tree.
        let mut entries = vec![
            file("/etc/fstab", &fstab(fresh.rootfs_partuuid)),
            file(
                "/boot/extlinux/extlinux.conf",
                &extlinux(built.rootfs_partuuid),
            ),
        ];
        assert!(matches!(
            rekey.apply(&mut entries),
            Err(EngineError::IdentityRewrite { .. })
        ));

        // Two root lines, where the build writes one.
        let doubled = format!("{0}{0}", fstab(built.rootfs_partuuid));
        let mut entries = vec![
            file("/etc/fstab", &doubled),
            file(
                "/boot/extlinux/extlinux.conf",
                &extlinux(built.rootfs_partuuid),
            ),
        ];
        assert!(rekey.apply(&mut entries).is_err());

        // A rockchip-rkbin tree with no extlinux menu cannot boot the fresh root.
        let mut entries = vec![file("/etc/fstab", &fstab(built.rootfs_partuuid))];
        assert!(rekey.apply(&mut entries).is_err());
    }

    #[test]
    fn a_depthcharge_tree_has_its_fstab_rewritten_and_its_kernel_replaced() {
        let (built, fresh) = identities();
        let tmp = tempfile::tempdir().unwrap();
        let resigned = tmp.path().join("7.2.9-1-armv7.img");
        std::fs::write(
            &resigned,
            format!("signed for {}", hyphenated(fresh.rootfs_partuuid)),
        )
        .unwrap();
        let mut entries = vec![
            file("/etc/fstab", &fstab(built.rootfs_partuuid)),
            file(
                "/boot/depthcharge/7.2.9-1-armv7.img",
                &format!("signed for {}", hyphenated(built.rootfs_partuuid)),
            ),
        ];
        let rekey = rekey_of("asus-c201/forky", None, built, fresh).with_kpart(
            b"/boot/depthcharge/7.2.9-1-armv7.img".to_vec(),
            resigned.clone(),
        );
        rekey.apply(&mut entries).unwrap();
        assert_eq!(body(&entries, "/etc/fstab"), fstab(fresh.rootfs_partuuid));
        assert_eq!(
            body(&entries, "/boot/depthcharge/7.2.9-1-armv7.img"),
            std::fs::read_to_string(&resigned).unwrap()
        );
        rekey.check(&entries).unwrap();
    }

    #[test]
    fn a_file_left_naming_any_build_identifier_fails_the_check() {
        let (built, fresh) = identities();
        let rekey = rekey_of("asus-c201/forky", None, built, fresh);
        let upper = hyphenated(built.disk_guid).to_ascii_uppercase();
        let entries = vec![
            file("/etc/fstab", &fstab(fresh.rootfs_partuuid)),
            file("/etc/site.conf", &format!("disk = {upper}\n")),
            // Outside /etc and /boot, so not read: an embedded install image contains
            // the build's identity by design.
            file(
                "/var/lib/boot2deb/install/note",
                &hyphenated(built.rootfs_partuuid),
            ),
        ];
        let Err(EngineError::IdentityRewrite { detail }) = rekey.check(&entries) else {
            panic!("the check passed a tree naming the build's disk GUID");
        };
        assert!(
            detail.contains("/etc/site.conf (the build's disk GUID)"),
            "{detail}"
        );
        assert!(!detail.contains("/var/lib"), "{detail}");
    }

    fn efi_fstab(root: Uuid, esp: Uuid) -> String {
        format!(
            "PARTUUID={}\t/\text4\terrors=remount-ro\t0      1\n\
             PARTUUID={}\t/boot/efi\tvfat\tumask=0077,nofail\t0      2\n",
            hyphenated(root),
            hyphenated(esp)
        )
    }

    /// The shape update-grub writes: the filesystem UUID in the entry ids and the
    /// search, the root PARTUUID on each linux line.
    fn grub_cfg(root: Uuid, fs: Uuid) -> String {
        let (root, fs) = (hyphenated(root), hyphenated(fs));
        format!(
            "menuentry 'Debian GNU/Linux' $menuentry_id_option 'gnulinux-simple-{fs}' {{\n\
             \tsearch --no-floppy --fs-uuid --set=root {fs}\n\
             \tlinux /boot/vmlinuz-7.3.4-1-arm64 root=PARTUUID={root} ro rw rootwait\n}}\n\
             menuentry 'Debian GNU/Linux (recovery mode)' {{\n\
             \tsearch --no-floppy --fs-uuid --set=root {fs}\n\
             \tlinux /boot/vmlinuz-7.3.4-1-arm64 root=PARTUUID={root} ro single\n}}\n"
        )
    }

    #[test]
    fn an_efi_tree_has_its_fstab_and_grub_menu_rewritten() {
        let (built, fresh) = identities();
        let mut entries = vec![
            file(
                "/etc/fstab",
                &efi_fstab(built.rootfs_partuuid, built.boot_volume_partuuid),
            ),
            file(
                "/boot/grub/grub.cfg",
                &grub_cfg(built.rootfs_partuuid, built.ext4_uuid),
            ),
            file("/boot/efi/EFI/BOOT/BOOTAA64.EFI", "MZ"),
        ];
        let rekey = rekey_of("turing-rk1/forky", Some(Loader::Efi), built, fresh);
        rekey.apply(&mut entries).unwrap();
        assert_eq!(
            body(&entries, "/etc/fstab"),
            efi_fstab(fresh.rootfs_partuuid, fresh.boot_volume_partuuid)
        );
        assert_eq!(
            body(&entries, "/boot/grub/grub.cfg"),
            grub_cfg(fresh.rootfs_partuuid, fresh.ext4_uuid)
        );
        rekey.check(&entries).unwrap();
    }

    #[test]
    fn an_efi_tree_without_its_grub_menu_or_esp_line_is_refused() {
        let (built, fresh) = identities();
        let rekey = rekey_of("turing-rk1/forky", Some(Loader::Efi), built, fresh);
        let mut no_menu = vec![file(
            "/etc/fstab",
            &efi_fstab(built.rootfs_partuuid, built.boot_volume_partuuid),
        )];
        assert!(rekey.apply(&mut no_menu).is_err());
        let mut no_esp = vec![
            file("/etc/fstab", &fstab(built.rootfs_partuuid)),
            file(
                "/boot/grub/grub.cfg",
                &grub_cfg(built.rootfs_partuuid, built.ext4_uuid),
            ),
        ];
        assert!(rekey.apply(&mut no_esp).is_err());
        // The check reports a leftover ESP PARTUUID like any other identifier.
        let left = vec![file(
            "/etc/site.conf",
            &hyphenated(built.boot_volume_partuuid),
        )];
        let Err(EngineError::IdentityRewrite { detail }) = rekey.check(&left) else {
            panic!("the check passed a tree naming the build's ESP");
        };
        assert!(detail.contains("boot volume PARTUUID"), "{detail}");
    }

    /// Under an MBR every PARTUUID is the disk signature and an entry number. A fresh
    /// identity's signature moves the root and boot volume lines of fstab and the root
    /// in the boot volume's `cmdline.txt`, and the check reports any form left behind.
    #[test]
    fn an_rpi_firmware_tree_has_its_fstab_and_cmdline_rewritten() {
        let (built, fresh) = identities();
        let rekey = rekey_of("raspberrypi-zero-w/forky", None, built, fresh);
        let (b, f) = (rekey.built.1, rekey.fresh.1);
        assert_eq!(
            b.rootfs.to_string(),
            format!("{:08x}-03", built.mbr_signature())
        );
        let fstab = |ids: &PartUuids| {
            format!(
                "PARTUUID={}\t/\text4\terrors=remount-ro\t0      1\n\
                 PARTUUID={}\t/boot/firmware\tvfat\tumask=0077,nofail\t0      2\n",
                ids.rootfs,
                ids.boot_volume.unwrap()
            )
        };
        let cmdline =
            |ids: &PartUuids| format!("root=PARTUUID={} rw rootwait loglevel=4\n", ids.rootfs);
        let mut entries = vec![
            file("/etc/fstab", &fstab(&b)),
            file("/boot/firmware/cmdline.txt", &cmdline(&b)),
            file(
                "/boot/firmware/config.txt",
                "enable_uart=1\nkernel=vmlinuz\n",
            ),
        ];
        rekey.apply(&mut entries).unwrap();
        assert_eq!(body(&entries, "/etc/fstab"), fstab(&f));
        assert_eq!(body(&entries, "/boot/firmware/cmdline.txt"), cmdline(&f));
        rekey.check(&entries).unwrap();

        // A cmdline.txt the hook did not write is refused rather than left rooting on
        // the build's partition.
        let mut no_cmdline = vec![file("/etc/fstab", &fstab(&b))];
        assert!(rekey.apply(&mut no_cmdline).is_err());

        // The check reads an MBR PARTUUID in either case.
        let left = vec![file(
            "/boot/firmware/notes.txt",
            &b.seed.to_string().to_ascii_uppercase(),
        )];
        let Err(EngineError::IdentityRewrite { detail }) = rekey.check(&left) else {
            panic!("the check passed a tree naming the build's seed PARTUUID");
        };
        assert!(detail.contains("seed PARTUUID"), "{detail}");
    }
}
