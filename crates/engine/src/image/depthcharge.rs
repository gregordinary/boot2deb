//! The depthcharge boot payload: the vboot-signed kernel FIT that goes into the
//! ChromeOS kernel partition.
//!
//! Unlike a bootloader boot2deb compiles, this payload is produced **inside the rootfs**,
//! by `depthchargectl`, during the rootfs customize step. That is deliberate. The
//! same packaged tool re-signs and re-writes the kernel partition through its
//! `/etc/kernel/postinst.d` hook, whenever the kernel is upgraded on the running
//! board. It reads the same `/etc/fstab` either way. Producing the image's payload any other way would
//! mean the shipped image and the installed system disagreed the first time `apt`
//! touched the kernel.
//!
//! So the image node's job here is narrow. It takes the blob out of the rootfs
//! tree, checks that it is one *this* image can actually boot, and places it.
//! A press that gives its image a fresh identity also re-signs it under the new root
//! ([`SignedKernel::resign`]). It signs with the key the board's own kernel upgrades use.

use crate::error::EngineError;
use crate::event::Step;
use crate::press::printable;
use cros_kpart::{KernelPartition, SigningKey};
use ferrosys::ext::{EntryKind, SourceEntry};
use uuid::Uuid;

/// The directory `depthchargectl` writes what it builds in. The file's name contains the
/// kernel version, so the payload is found by its `.img` suffix rather than by name.
const KPART_DIR: &str = "/boot/depthcharge";

/// The directories `depthcharge-tools` takes its signing keys from, in its own search
/// order. It signs with the first one that contains any of [`KEY_FILES`], which on a
/// boot2deb image is the vboot developer key directory.
const KEY_DIRS: [&str; 3] = [
    "/etc/depthcharge-tools",
    "/usr/share/vboot/devkeys",
    "/usr/local/share/vboot/devkeys",
];

/// The files that make a directory in [`KEY_DIRS`] the one `depthcharge-tools` uses:
/// the keyblock, the private data key, and the public subkey. Only the private key is
/// read here, because the keyblock is inside the partition already.
const KEY_FILES: [&str; 3] = ["kernel.keyblock", PRIVATE_KEY_FILE, "kernel_subkey.vbpubk"];

/// The private data key's file name, one of [`KEY_FILES`].
const PRIVATE_KEY_FILE: &str = "kernel_data_key.vbprivk";

/// The signed kernel a rootfs tree contains, and where in the tree it is.
pub(crate) struct SignedKernel {
    /// Its path in the tree. The kernel slot and this file contain the same bytes.
    pub(crate) path: Vec<u8>,
    /// The kernel, its signatures verified.
    partition: KernelPartition,
}

impl SignedKernel {
    /// The one signed kernel in the rootfs `tree`.
    ///
    /// # Errors
    ///
    /// - [`EngineError::ArtifactMissing`] when there is none. `depthchargectl build` did not
    ///   run, or failed, inside the rootfs, and the image would have an empty kernel
    ///   partition.
    /// - [`EngineError::KpartInvalid`] when there is more than one, or the one there is does
    ///   not verify.
    pub(crate) fn of_tree(tree: &[SourceEntry]) -> Result<Self, EngineError> {
        let mut found = tree.iter().filter(|entry| {
            let name = entry
                .path
                .strip_prefix(KPART_DIR.as_bytes())
                .and_then(|rest| rest.strip_prefix(b"/"));
            matches!(entry.kind, EntryKind::File(_))
                && name.is_some_and(|name| name.ends_with(b".img") && !name.contains(&b'/'))
        });
        let kernel = found.next().ok_or_else(|| EngineError::ArtifactMissing {
            what: "the signed kernel partition — `depthchargectl build` did not run in the \
                   rootfs, so this image has no kernel to boot"
                .into(),
            location: format!("{KPART_DIR}/*.img in the rootfs"),
        })?;
        let others = found.count();
        if others > 0 {
            // Which one the firmware should boot would be a guess. The rootfs stage installs
            // exactly one kernel, so something else put another there.
            return Err(EngineError::KpartInvalid {
                detail: format!(
                    "the rootfs contains {} signed kernel images under {KPART_DIR} — exactly \
                     one kernel is expected, so which would boot is ambiguous",
                    others + 1
                ),
            });
        }
        let partition =
            KernelPartition::parse(content(kernel)?).map_err(|e| EngineError::KpartInvalid {
                detail: format!("{}: {e}", printable(&kernel.path)),
            })?;
        Ok(SignedKernel {
            path: kernel.path.clone(),
            partition,
        })
    }

    /// Check that this is a kernel an image whose rootfs partition is `rootfs_partuuid` can
    /// boot ([`verify_kpart`]).
    pub(crate) fn verify(&self, rootfs_partuuid: Uuid) -> Result<(), EngineError> {
        verify_kpart(&self.partition, rootfs_partuuid)
    }

    /// Re-sign the kernel, so its command line roots on `to` instead of `from`. The caller
    /// checks the result with [`verify`](Self::verify) for `to`, as it does an unchanged one.
    ///
    /// The signing key is the one the board itself would use, read out of `tree` by
    /// `depthcharge-tools`' own search order ([`KEY_DIRS`]). That keeps the pressed kernel
    /// and the next on-device upgrade signed alike. A key that is not the one the kernel was
    /// signed with is refused rather than used. Everything outside the `root=` value is
    /// kept unchanged, `kern_guid=%U` included.
    ///
    /// # Errors
    ///
    /// [`EngineError::KpartResign`] when the image contains no signing key, the command line
    /// does not name `root=PARTUUID=<from>` exactly once, or the partition cannot be
    /// re-signed (see [`KernelPartition::resign`]).
    pub(crate) fn resign(
        &mut self,
        tree: &[SourceEntry],
        from: Uuid,
        to: Uuid,
        step: &Step,
    ) -> Result<(), EngineError> {
        let (key_dir, key) = signing_key(tree)?;
        let old = format!("root=PARTUUID={from}");
        let new = format!("root=PARTUUID={to}");
        let cmdline = self.partition.cmdline()?;
        let count = cmdline.matches(&old).count();
        if count != 1 {
            return Err(EngineError::KpartResign {
                detail: format!(
                    "its signed command line names `{old}` {count} time(s), where the build \
                     writes it exactly once: `{cmdline}`"
                ),
            });
        }
        let cmdline = cmdline.replace(&old, &new);
        self.partition.resign(&cmdline, &key)?;
        step.log(format!(
            "re-signed the kernel partition for `{new}` with the image's own key ({key_dir})"
        ));
        Ok(())
    }

    /// The kernel's bytes, as a kernel slot contains them.
    pub(crate) fn into_bytes(self) -> Vec<u8> {
        self.partition.into_bytes()
    }
}

/// Check that a signed kernel is one *this* image can boot.
///
/// The cmdline is baked into the vboot signature, so it cannot be repaired after the
/// fact — and every way it can be wrong produces the same symptom on the hardware: a
/// board that powers up, finds no root filesystem, and reboots without a word (there
/// is no serial console on these units). Each check below is one of those silent
/// failures, turned into a build error:
///
///  - **`root=PARTUUID=<rootfs>`.** `depthchargectl` derives root from the image's
///    `/etc/fstab`; this asserts the fstab it read points to the partition this image
///    actually writes. A mismatch is an image that boots its kernel and then cannot
///    find its own disk.
///  - **`kern_guid=%U`.** The firmware substitutes the booted kernel partition's
///    PARTUUID here, and `depthchargectl` reads it back out of `/proc/cmdline` to know
///    which partition to re-sign on a kernel upgrade. Without it, on-device upgrades
///    have no target.
///  - **No `PARTNROFF`.** A regression guard. `root=PARTUUID=%U/PARTNROFF=1` is the
///    idiom every Veyron guide uses, and it cannot work on a Debian initramfs:
///    initramfs-tools has no PARTNROFF support at all, so root never resolves.
pub(crate) fn verify_kpart(
    kernel: &KernelPartition,
    rootfs_partuuid: Uuid,
) -> Result<(), EngineError> {
    let bad = |detail: String| Err(EngineError::KpartInvalid { detail });
    let cmdline = kernel.cmdline().map_err(|e| EngineError::KpartInvalid {
        detail: e.to_string(),
    })?;
    let root = format!("root=PARTUUID={rootfs_partuuid}");
    if !cmdline.contains(&root) {
        return bad(format!(
            "its signed command line does not contain `{root}` — depthchargectl derives root \
             from the image's /etc/fstab, so the fstab it read names a different partition \
             than the one this image writes"
        ));
    }
    if !cmdline.contains("kern_guid=%U") {
        return bad(
            "its signed command line does not contain `kern_guid=%U`, which the firmware \
             substitutes with the booted kernel partition's PARTUUID — without it, an \
             on-device kernel upgrade has no partition to re-sign"
                .into(),
        );
    }
    if cmdline.contains("PARTNROFF") {
        return bad(
            "its signed command line uses `PARTNROFF`, which initramfs-tools cannot \
             resolve — root would never be found. Use a concrete root=PARTUUID (which is \
             what depthchargectl derives from /etc/fstab)"
                .into(),
        );
    }
    Ok(())
}

/// The private kernel data key `depthcharge-tools` would sign with: the one in the first
/// directory of [`KEY_DIRS`] that contains any of [`KEY_FILES`]. Returned with that
/// directory, for the log.
fn signing_key(tree: &[SourceEntry]) -> Result<(&'static str, SigningKey), EngineError> {
    let file = |dir: &str, name: &str| {
        let path = format!("{dir}/{name}").into_bytes();
        tree.iter()
            .find(|e| e.path == path && matches!(e.kind, EntryKind::File(_)))
    };
    let dir = KEY_DIRS
        .into_iter()
        .find(|dir| KEY_FILES.iter().any(|name| file(dir, name).is_some()))
        .ok_or_else(|| EngineError::KpartResign {
            detail: format!(
                "the image contains no kernel signing key in any directory depthcharge-tools \
                 searches ({})",
                KEY_DIRS.join(", ")
            ),
        })?;
    let key = file(dir, PRIVATE_KEY_FILE).ok_or_else(|| EngineError::KpartResign {
        detail: format!(
            "{dir} is the directory depthcharge-tools signs from, and it holds no \
             {PRIVATE_KEY_FILE}"
        ),
    })?;
    Ok((dir, SigningKey::from_vbprivk(&content(key)?)?))
}

/// The bytes of the regular file `entry`.
fn content(entry: &SourceEntry) -> Result<Vec<u8>, EngineError> {
    let EntryKind::File(content) = &entry.kind else {
        unreachable!("the caller matched a regular file");
    };
    content
        .read()
        .map(|bytes| bytes.into_owned())
        .map_err(|s| EngineError::Ext4Format {
            detail: format!("reading {}: {s}", printable(&entry.path)),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrosys::ext::{FileContent, Metadata};
    use ferrosys::Timestamp;

    const SIGNED: &[u8] = include_bytes!("../../../cros-kpart/testdata/signed.kpart");
    const DATA_KEY: &[u8] = include_bytes!("../../../cros-kpart/testdata/kernel_data_key.vbprivk");

    /// The root the fixture kernel was signed for.
    const ROOT: Uuid = Uuid::from_u128(0x0a6f3e5c_2b1d_4c8e_9f70_1a2b3c4d5e6f);

    fn file(path: &str, content: &[u8]) -> SourceEntry {
        SourceEntry::new(
            path,
            EntryKind::File(FileContent::Owned(content.to_vec())),
            Metadata::new(0o644, Timestamp::from_secs(0)),
        )
    }

    /// The fixture kernel with `cmdline` in place of its own.
    fn kernel(cmdline: &str) -> KernelPartition {
        let mut kernel = KernelPartition::parse(SIGNED.to_vec()).unwrap();
        let key = SigningKey::from_vbprivk(DATA_KEY).unwrap();
        kernel.resign(cmdline, &key).unwrap();
        kernel
    }

    #[test]
    fn a_signed_cmdline_that_would_silently_fail_to_boot_is_refused() {
        verify_kpart(&KernelPartition::parse(SIGNED.to_vec()).unwrap(), ROOT).unwrap();
        let other = Uuid::from_bytes([0xcc; 16]);
        for (cmdline, why) in [
            // The fstab and the partition table disagreed.
            (
                format!("kern_guid=%U console=tty1 ro root=PARTUUID={other}"),
                "does not contain `root=",
            ),
            (
                "kern_guid=%U console=tty1 ro".into(),
                "does not contain `root=",
            ),
            // Boots once, and on-device kernel upgrades then have no target.
            (format!("ro root=PARTUUID={ROOT}"), "kern_guid=%U"),
            (
                format!("kern_guid=%U root=PARTUUID={ROOT} root=PARTUUID=%U/PARTNROFF=1"),
                "PARTNROFF",
            ),
        ] {
            let err = verify_kpart(&kernel(&cmdline), ROOT).unwrap_err();
            assert!(err.to_string().contains(why), "{cmdline}: {err}");
        }
    }

    /// The payload is the one `.img` directly in the directory `depthchargectl` writes to,
    /// and it has to verify.
    #[test]
    fn a_tree_has_exactly_one_signed_kernel() {
        let of = |files: &[(&str, &[u8])]| {
            let tree: Vec<_> = files.iter().map(|(path, body)| file(path, body)).collect();
            SignedKernel::of_tree(&tree).map(|k| k.path)
        };
        let kernel = ("/boot/depthcharge/7.4-1-armv7.img", SIGNED);
        let beside = [
            kernel,
            ("/boot/depthcharge/notes.txt", b"x".as_slice()),
            ("/boot/depthcharge/old/7.3.img", b"x"),
            ("/boot/depthcharged/7.3.img", b"x"),
        ];
        assert_eq!(of(&beside).unwrap(), kernel.0.as_bytes());
        assert!(matches!(
            of(&beside[1..]),
            Err(EngineError::ArtifactMissing { .. })
        ));
        for bad in [
            &[kernel, ("/boot/depthcharge/7.3.img", SIGNED)][..],
            // An unsigned kernel, and one whose signed bytes changed.
            &[(kernel.0, b"\x1f\x8b\x08not a keyblock")],
            &[(
                kernel.0,
                &[
                    SIGNED[..SIGNED.len() - 1].to_vec(),
                    vec![!SIGNED[SIGNED.len() - 1]],
                ]
                .concat(),
            )],
        ] {
            assert!(matches!(of(bad), Err(EngineError::KpartInvalid { .. })));
        }
    }

    /// The key is the first directory's that has any of the three files, as
    /// depthcharge-tools chooses it, even when that directory has no private key.
    #[test]
    fn the_signing_key_follows_the_boards_search_order() {
        let devkey = file("/usr/share/vboot/devkeys/kernel_data_key.vbprivk", DATA_KEY);
        let (dir, _) = signing_key(std::slice::from_ref(&devkey)).unwrap();
        assert_eq!(dir, "/usr/share/vboot/devkeys");
        let site = file("/etc/depthcharge-tools/kernel.keyblock", b"x");
        for tree in [vec![], vec![devkey, site]] {
            assert!(matches!(
                signing_key(&tree),
                Err(EngineError::KpartResign { .. })
            ));
        }
    }
}
