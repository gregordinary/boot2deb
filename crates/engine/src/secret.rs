//! Per-image build secrets.
//!
//! Unless the config supplies a hash, the shipped image's default account gets a
//! **unique per built image** first-boot password. It is generated here from the kernel
//! CSPRNG (`/dev/urandom`), so there is no guessable root-capable login on
//! the network before the forced change (`passwd -e`). This is side-effecting (it reads
//! the RNG), hence in the engine rather than the pure core.
//!
//! A fresh secret per build deliberately places the rootfs `/etc/shadow` outside the
//! byte-reproducibility claim. The package content-pin is unaffected. A supplied hash is
//! the same in every image, so it leaves `/etc/shadow` reproducible.
//!
//! Expiry forces the *operator* to replace the password. It does not hold off anyone
//! else, since a login against an expired account is allowed to set the new password.
//! That is what the length is for. It is also why the length is a validated config
//! value rather than a preference. An unguessable secret is the only thing between
//! the board and whoever else connects to it first.
//!
//! Both the draw and the hash are in-process. Nothing on the credential path shells
//! out to a host binary. What is written to the image's `/etc/shadow` therefore does not
//! depend on which host built it. The one host query here is
//! [`CredentialGroup::resolve`], which decides who on the build host can read the
//! credential document. It changes nothing in the image.

use crate::error::EngineError;
use boot2deb_core::model::{FirstBootPassword, PasswordSource};
use sha_crypt::{PasswordHasher, ShaCrypt};
use std::fs::File;
use std::io::Read;
use std::path::Path;

/// Password alphabet: mixed case + digits with the visually ambiguous characters
/// (`0`/`O`/`o`, `1`/`l`/`I`) removed, so the one-time secret transcribes cleanly
/// at a console. 56 symbols; the character class is a legibility choice, not a safety
/// one. No shell or other program parses the password: the hash is computed in this
/// process, and the plaintext goes only to the image's private credential document.
const ALPHABET: &[u8] = b"abcdefghijkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
/// Raw salt bytes drawn per hash. `sha512crypt` encodes the salt in its 6-bit crypt
/// alphabet, so 12 bytes become the 16 salt characters the format allows at most.
const SALT_BYTES: usize = 12;

/// Fill `buf` from the kernel CSPRNG. Fails only if `/dev/urandom` cannot be read,
/// which on Linux means something is wrong that no fallback should paper over.
pub(crate) fn fill_random(buf: &mut [u8]) -> Result<(), EngineError> {
    let path = Path::new("/dev/urandom");
    File::open(path)
        .and_then(|mut f| f.read_exact(buf))
        .map_err(|s| EngineError::io(path, s))
}

/// Generate a fresh per-image password of `len` symbols from `/dev/urandom`.
///
/// Uniform over the 56-symbol unambiguous alphabet by rejection sampling. Bytes at or
/// above the largest multiple of the alphabet length are discarded, so `byte % len`
/// maps no symbol more often than another (no modulo bias).
///
/// Each symbol encodes log2(56) ≈ 5.81 bits, so the length the config resolved to
/// *is* the entropy statement. Fails only if the CSPRNG cannot be read.
///
/// `len` comes from a generated
/// [`PasswordSource`](boot2deb_core::model::PasswordSource::Generated), whose length
/// resolution has already bounded — so this imposes no minimum of its own. It has
/// no business second-guessing a validated config value, and a second, quieter bound
/// here would be a place for the two to disagree.
pub fn generate_password(len: usize) -> Result<String, EngineError> {
    let n = ALPHABET.len();
    // Reject bytes >= this so `byte % n` is unbiased (each symbol equally likely).
    let limit = (256 / n) * n;
    let mut out = String::with_capacity(len);
    let mut buf = [0u8; 64];
    while out.len() < len {
        fill_random(&mut buf)?;
        for &b in &buf {
            if out.len() == len {
                break;
            }
            let b = b as usize;
            if b < limit {
                out.push(ALPHABET[b % n] as char);
            }
        }
    }
    Ok(out)
}

/// Hash `pass` into a `sha512crypt` (`$6$`) entry for `/etc/shadow`, over a fresh
/// random salt — so the same password hashes differently each time.
///
/// Computed in-process by the pure-Rust `sha-crypt` implementation at the format's
/// standard 5000 rounds. The alternative, `openssl passwd -6`, would put a host
/// binary on the one security-relevant path in an otherwise in-process pipeline, and
/// it is not portable: LibreSSL's `openssl passwd` has no `-6`, so a macOS host would
/// fail here at image assembly with the whole build already done.
///
/// The emitted string states its round count (`$6$rounds=5000$…`) rather than leaving
/// it implied. glibc, musl, and `libxcrypt` all read that form and it is what the
/// account's own hash records — an explicit parameter beats a defaulted one in a file
/// that outlives the tool that wrote it.
///
/// The image stage splices the result into the default account's shadow line; the
/// plaintext is surfaced to the operator once and committed nowhere.
pub(crate) fn crypt_password(pass: &str) -> Result<String, EngineError> {
    let mut salt = [0u8; SALT_BYTES];
    fill_random(&mut salt)?;
    let hash = ShaCrypt::SHA512
        .hash_password_with_salt(pass.as_bytes(), &salt)
        .map_err(|e| EngineError::Secret {
            context: "hash the first-boot password".into(),
            message: e.to_string(),
        })?;
    let hash = hash.as_str().to_string();
    // The prefix is the one thing `/etc/shadow` reads to pick the algorithm, so a
    // string that is not `$6$` would silently install as something else entirely.
    if !hash.starts_with("$6$") {
        return Err(EngineError::Secret {
            context: "hash the first-boot password".into(),
            message: format!("expected a sha512crypt ($6$) hash, got {hash}"),
        });
    }
    Ok(hash)
}

/// The first-boot credential an assembled image gets: the hash spliced into its
/// `/etc/shadow`, and the plaintext when the build drew the password itself.
#[derive(Debug)]
pub(crate) struct FirstBootSecret {
    /// The crypt hash for the account's shadow line.
    pub(crate) hash: String,
    /// The generated password, for the image's credential document. `None` for a
    /// supplied hash, whose plaintext the build never sees.
    pub(crate) password: Option<String>,
}

/// The credential for one assembled image under the resolved `password`.
///
/// A generated source draws a fresh password of its resolved length and hashes it, so
/// every image a build or a press assembles gets its own. A supplied source passes the
/// operator's hash through as given: resolution already checked its shape
/// ([`CryptHash::parse`](boot2deb_core::crypthash::CryptHash::parse)), and the image has
/// to contain the string in the config, byte for byte.
pub(crate) fn first_boot_secret(
    password: &FirstBootPassword,
) -> Result<FirstBootSecret, EngineError> {
    match &password.source {
        PasswordSource::Generated { length } => {
            let plain = generate_password(*length as usize)?;
            Ok(FirstBootSecret {
                hash: crypt_password(&plain)?,
                password: Some(plain),
            })
        }
        PasswordSource::Supplied { hash } => Ok(FirstBootSecret {
            hash: hash.shadow_field().to_string(),
            password: None,
        }),
    }
}

/// A group on the build host that can read a credential document besides its owner.
///
/// Resolved before a build or press writes anything. An unknown group, or one the
/// builder is not in, then fails before an image is assembled. A non-root owner can give
/// a file only a group it is in. The membership check is therefore the one the write
/// would make at the end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialGroup {
    /// The group's name, as the host's name service reports it.
    name: String,
    /// Its numeric id, which the document is given.
    gid: u32,
}

impl CredentialGroup {
    /// Resolve `group`, a group name or numeric id, and hold it to the builder's groups.
    ///
    /// The lookup goes through the host's name service with `getent group`, so a group
    /// from LDAP or `sssd` resolves as readily as one in `/etc/group`. The builder is in
    /// the group when it is the process's effective group or one of its supplementary
    /// groups.
    ///
    /// # Errors
    ///
    /// [`EngineError::CredentialGroup`] for a malformed or unknown group, one the builder
    /// is not in, or a lookup that cannot run.
    pub fn resolve(group: &str) -> Result<Self, EngineError> {
        let fail = |why: String| EngineError::CredentialGroup {
            group: group.to_string(),
            why,
        };
        if !plausible_group(group) {
            return Err(fail(
                "a group is a name or numeric id made of letters, digits, `.`, `_`, `-` \
                 and `$`, and does not start with `-`"
                    .into(),
            ));
        }
        let out = std::process::Command::new("getent")
            .args(["group", group])
            .output()
            .map_err(|e| fail(format!("`getent` cannot run to look it up ({e})")))?;
        match out.status.code() {
            Some(0) => {}
            Some(2) => {
                return Err(fail(
                    "no group by that name or id exists on this host".into(),
                ))
            }
            _ => {
                return Err(fail(format!(
                    "`getent group` failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                )))
            }
        }
        let (name, gid) = parse_group_entry(&String::from_utf8_lossy(&out.stdout))
            .ok_or_else(|| fail("`getent group` printed no entry this can read".into()))?;
        let groups = rustix::process::getgroups()
            .map_err(|e| fail(format!("this process's groups cannot be read ({e})")))?;
        let egid = rustix::process::getegid().as_raw();
        if !is_member(gid, egid, groups.iter().map(|g| g.as_raw())) {
            return Err(fail(format!(
                "this builder is not in group {name} ({gid}), so it cannot give a file to it"
            )));
        }
        Ok(Self { name, gid })
    }

    /// The group's name, for the report of who can read the document.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The group's numeric id.
    pub fn gid(&self) -> u32 {
        self.gid
    }
}

/// The group that can also read the credential document at `path`. It is the name of
/// the file's group when the mode grants that group read. `None` when the mode does not,
/// or when the file cannot be read. The name comes from `getent group`, or is the
/// numeric id when the host has no name for it.
///
/// Read from the file, not passed from the write. A report about a document another
/// command wrote, such as the build's under a streamed press, then describes it as it
/// is.
pub fn document_group(path: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    if meta.mode() & 0o040 == 0 {
        return None;
    }
    let gid = meta.gid().to_string();
    let name = std::process::Command::new("getent")
        .args(["group", &gid])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| parse_group_entry(&String::from_utf8_lossy(&out.stdout)))
        .map(|(name, _)| name);
    Some(name.unwrap_or(gid))
}

/// Whether `group` has the shape of a group name or id. Holding it to one keeps it a
/// single argument `getent` reads as a key, never an option.
fn plausible_group(group: &str) -> bool {
    !group.is_empty()
        && group.len() <= 256
        && !group.starts_with('-')
        && group
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'$'))
}

/// The name and id in the first `group(5)` line of `text`, `name:password:gid:members`.
fn parse_group_entry(text: &str) -> Option<(String, u32)> {
    let mut fields = text.lines().next()?.split(':');
    let name = fields.next().filter(|n| !n.is_empty())?;
    let gid = fields.nth(1)?.parse().ok()?;
    Some((name.to_string(), gid))
}

/// Whether a process whose effective group is `egid` and whose supplementary groups are
/// `groups` is in group `gid`.
fn is_member(gid: u32, egid: u32, groups: impl IntoIterator<Item = u32>) -> bool {
    gid == egid || groups.into_iter().any(|g| g == gid)
}

/// Remove the access ACL a directory's default ACL gave `file`, so the mode bits are the
/// whole statement of who can read it. A file with no ACL, on a filesystem with or
/// without ACL support, is already that.
fn strip_access_acl(file: &File) -> std::io::Result<()> {
    use rustix::io::Errno;
    match rustix::fs::fremovexattr(file, "system.posix_acl_access") {
        Err(e) if e != Errno::NODATA && e != Errno::NOTSUP => Err(e.into()),
        _ => Ok(()),
    }
}

/// Write `contents` to the empty `file`, which the caller created at mode `0600`, and sync
/// it. Who can read it is decided before anything is written. Any access ACL its directory
/// gave it is removed, and `group`, if any, is given the file and its read bit.
///
/// # Errors
///
/// The [`std::io::Error`] of the step that failed. Without `group`'s membership that is
/// the change of group.
pub fn fill_private(
    mut file: &File,
    contents: &[u8],
    group: Option<&CredentialGroup>,
) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    strip_access_acl(file)?;
    let mode = match group {
        Some(group) => {
            std::os::unix::fs::fchown(file, None, Some(group.gid))?;
            0o640
        }
        None => 0o600,
    };
    file.set_permissions(std::fs::Permissions::from_mode(mode))?;
    file.write_all(contents)?;
    file.sync_all()
}

/// Write `contents` to `path` readable and writable by its owner only, or with `group`
/// also readable by that group, replacing any file there.
///
/// The file is created private rather than made private afterwards. A temporary file in
/// the same directory is created exclusively at mode `0600`. Before anything is written,
/// any access ACL the directory gave it is removed and it is given `group`, if any. Its
/// mode is then set explicitly, `0640` with a group and `0600` without, so no umask
/// widens it.
///
/// It is then written, synced, and renamed over `path`. At no moment are the contents
/// readable by anyone but the owner and `group`. A reader of `path` sees the old file or
/// the new one, never a partial write. A symlink at `path` is replaced, not followed.
///
/// # Errors
///
/// [`EngineError::Io`] when the directory cannot be written, the file cannot be given
/// `group`, or the rename fails. The temporary file is removed on every failure after
/// it was created.
pub fn write_private(
    path: &Path,
    contents: &[u8],
    group: Option<&CredentialGroup>,
) -> Result<(), EngineError> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut suffix = [0u8; 6];
    fill_random(&mut suffix)?;
    let tmp = dir.join(format!(
        ".{name}.{}.{}.partial",
        std::process::id(),
        boot2deb_core::hex::encode(&suffix)
    ));
    let written = (|| {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        fill_private(&file, contents, group)?;
        std::fs::rename(&tmp, path)
    })();
    written.map_err(|s| {
        let _ = std::fs::remove_file(&tmp);
        EngineError::io(path, s)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A private file is owner-only however permissive the process umask is, and it
    /// replaces whatever was at the path rather than writing through it: a symlink there
    /// is not followed, and the file it pointed at keeps its contents and mode.
    ///
    /// The umask is process-wide, so the write runs in a child of this test binary
    /// started under `umask 000`, which leaves the other tests' umask alone.
    #[test]
    fn a_private_file_is_owner_only_under_a_permissive_umask() {
        use std::os::unix::fs::PermissionsExt;
        const CHILD: &str = "BOOT2DEB_TEST_WRITE_PRIVATE";
        if let Some(path) = std::env::var_os(CHILD) {
            write_private(Path::new(&path), b"secret\n", None).unwrap();
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("x.credentials.toml");
        let outside = tmp.path().join("outside");
        std::fs::write(&outside, b"public\n").unwrap();
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::os::unix::fs::symlink(&outside, &path).unwrap();

        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(
                "umask 000 && exec \"$0\" --exact \
                 secret::tests::a_private_file_is_owner_only_under_a_permissive_umask --quiet",
            )
            .arg(std::env::current_exe().unwrap())
            .env(CHILD, &path)
            .status()
            .unwrap();
        assert!(status.success(), "the child write failed");

        let meta = std::fs::symlink_metadata(&path).unwrap();
        assert!(meta.file_type().is_file(), "the symlink was replaced");
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read(&path).unwrap(), b"secret\n");
        let kept = std::fs::metadata(&outside).unwrap();
        assert_eq!(std::fs::read(&outside).unwrap(), b"public\n");
        assert_eq!(kept.permissions().mode() & 0o777, 0o644);
        let leftovers = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .contains(".partial")
            })
            .count();
        assert_eq!(leftovers, 0);
    }

    /// A group is one argument `getent` reads as a key: never empty, never an option,
    /// and nothing a `group(5)` line could not hold.
    #[test]
    fn a_group_is_a_name_or_id_and_never_an_option() {
        for good in [
            "video",
            "1000",
            "build-ops",
            "ci_runners",
            "a.b",
            "machine$",
        ] {
            assert!(plausible_group(good), "{good}");
        }
        for bad in ["", "-x", "--help", "a:b", "a b", "a/b", "grüppe", "a\n"] {
            assert!(!plausible_group(bad), "{bad:?}");
        }
        assert!(!plausible_group(&"g".repeat(257)));
    }

    #[test]
    fn a_group_entry_gives_its_name_and_id() {
        assert_eq!(
            parse_group_entry("video:x:44:alice,bob\n"),
            Some(("video".into(), 44))
        );
        assert_eq!(parse_group_entry("ci:x:2001:\n"), Some(("ci".into(), 2001)));
        for bad in ["", "video", "video:x", "video:x:forty:", ":x:44:"] {
            assert_eq!(parse_group_entry(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn the_builder_is_in_its_effective_group_and_its_supplementary_ones() {
        assert!(is_member(100, 100, []));
        assert!(is_member(44, 100, [27, 44]));
        assert!(!is_member(44, 100, [27, 46]));
    }

    /// The builder's own effective group resolves by id to itself; a name no host has,
    /// and a value shaped as an option, are refused.
    #[test]
    fn the_builders_own_group_resolves_and_an_unknown_one_is_refused() {
        let egid = rustix::process::getegid().as_raw();
        let own = CredentialGroup::resolve(&egid.to_string()).unwrap();
        assert_eq!(own.gid(), egid);
        assert!(!own.name().is_empty());
        let unknown = CredentialGroup::resolve("boot2deb-test-no-such-group").unwrap_err();
        assert!(unknown.to_string().contains("no group"), "{unknown}");
        let option = CredentialGroup::resolve("--help").unwrap_err();
        assert!(
            option.to_string().contains("does not start with `-`"),
            "{option}"
        );
    }

    /// A document handed to a group is `0640` and that group's, and it is readable by
    /// nobody else even in a directory whose default ACL names another user.
    #[test]
    fn a_group_document_is_the_groups_and_no_one_elses() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let egid = rustix::process::getegid().as_raw();
        let group = CredentialGroup {
            name: "own".into(),
            gid: egid,
        };
        let tmp = tempfile::tempdir().unwrap();
        // A default ACL granting a named user read: what a shared output directory
        // might hold. Linux's xattr form is a version word, then (tag, perm, id)
        // entries in tag order: user_obj, user, group_obj, mask, other.
        let mut acl = 2u32.to_le_bytes().to_vec();
        for (tag, perm, id) in [
            (0x01u16, 6u16, u32::MAX),
            (0x02, 4, 65534),
            (0x04, 4, u32::MAX),
            (0x10, 4, u32::MAX),
            (0x20, 0, u32::MAX),
        ] {
            acl.extend(tag.to_le_bytes());
            acl.extend(perm.to_le_bytes());
            acl.extend(id.to_le_bytes());
        }
        let acl_set = rustix::fs::setxattr(
            tmp.path(),
            "system.posix_acl_default",
            &acl,
            rustix::fs::XattrFlags::empty(),
        )
        .is_ok();
        // Only meaningful where a file created here does inherit the ACL.
        let probe = tmp.path().join("probe");
        std::fs::write(&probe, b"").unwrap();
        let inherits =
            acl_set && rustix::fs::getxattr_query(&probe, "system.posix_acl_access").is_ok();

        let path = tmp.path().join("x.credentials.toml");
        write_private(&path, b"secret\n", Some(&group)).unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o640);
        assert_eq!(meta.gid(), egid);
        assert_eq!(std::fs::read(&path).unwrap(), b"secret\n");
        if inherits {
            assert_eq!(
                rustix::fs::getxattr_query(&path, "system.posix_acl_access").unwrap_err(),
                rustix::io::Errno::NODATA,
                "the inherited ACL was removed"
            );
        } else {
            eprintln!("this filesystem gives new files no ACL; the ACL half was not run");
        }
        let reported = document_group(&path).expect("a 0640 document has a group reader");
        assert_eq!(
            reported,
            CredentialGroup::resolve(&egid.to_string()).unwrap().name()
        );
        // Without a group the same write is owner-only, and reported so.
        write_private(&path, b"secret\n", None).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(document_group(&path), None);
        assert_eq!(document_group(&tmp.path().join("absent")), None);
    }

    /// The length the config asked for is the length that comes out, across the range
    /// resolution allows and at both of its ends. The generator refills its random
    /// buffer in 64-byte blocks, so a length near one block is a distinct case from a
    /// short one.
    #[test]
    fn password_has_the_requested_length_and_alphabet() {
        use boot2deb_core::model::{
            DEFAULT_PASSWORD_LENGTH, MAX_PASSWORD_LENGTH, MIN_PASSWORD_LENGTH,
        };
        for len in [
            MIN_PASSWORD_LENGTH,
            DEFAULT_PASSWORD_LENGTH,
            32,
            MAX_PASSWORD_LENGTH,
        ] {
            let p = generate_password(len as usize).unwrap();
            assert_eq!(p.chars().count(), len as usize, "length {len}");
            // Every character is drawn from the unambiguous alphabet.
            for c in p.chars() {
                assert!(ALPHABET.contains(&(c as u8)), "char {c:?} not in alphabet");
            }
            // None of the excluded ambiguous characters leaked in.
            for bad in ['0', 'O', 'o', '1', 'l', 'I'] {
                assert!(!p.contains(bad), "ambiguous char {bad:?} present");
            }
        }
    }

    #[test]
    fn passwords_are_unique() {
        // Two 70-bit draws colliding is a broken-RNG signal, not a flake.
        let len = boot2deb_core::model::DEFAULT_PASSWORD_LENGTH as usize;
        assert_ne!(
            generate_password(len).unwrap(),
            generate_password(len).unwrap()
        );
    }

    /// A generated source draws a password of its length and a hash the supplied-hash
    /// check would also admit. A supplied source passes the operator's hash through as
    /// given and draws nothing, so there is no plaintext to write anywhere.
    #[test]
    fn the_first_boot_secret_follows_the_resolved_source() {
        use boot2deb_core::crypthash::CryptHash;
        let generated = first_boot_secret(&FirstBootPassword {
            source: PasswordSource::Generated { length: 14 },
            expire: true,
        })
        .unwrap();
        let plain = generated.password.as_deref().unwrap();
        assert_eq!(plain.len(), 14);
        assert!(
            CryptHash::parse(&generated.hash).is_ok(),
            "{}",
            generated.hash
        );

        const HASH: &str =
            "$y$j9T$gvKlIol.znHQIkCtXFT1S0$.30Z0ypfuSvsVWCFep4UYIalkRvfBr.AlJ7HbK6P8a3";
        let supplied = first_boot_secret(&FirstBootPassword {
            source: PasswordSource::Supplied {
                hash: CryptHash::parse(HASH).unwrap(),
            },
            expire: false,
        })
        .unwrap();
        assert_eq!(supplied.hash, HASH);
        assert!(supplied.password.is_none());
    }

    /// The hash the image's `/etc/shadow` contains: `sha512crypt`, salted per call,
    /// and computed with no host tool involved (so this test cannot skip).
    #[test]
    fn crypt_password_produces_a_sha512crypt_hash() {
        let hash = crypt_password("Example116BitSecret").unwrap();
        assert!(hash.starts_with("$6$"), "sha512crypt hash, got {hash}");
        // Same password, fresh salt each call — two accounts never share a hash.
        let again = crypt_password("Example116BitSecret").unwrap();
        assert_ne!(hash, again);
        // The shape `/etc/shadow` and every crypt(3) reader parse:
        // `$6$rounds=5000$<salt>$<checksum>`, salt and checksum in the crypt alphabet.
        let fields: Vec<&str> = hash.split('$').collect();
        assert_eq!(fields.len(), 5, "five `$`-separated fields, got {hash}");
        assert_eq!(fields[1], "6");
        assert_eq!(fields[2], "rounds=5000");
        assert_eq!(fields[3].len(), 16, "the format's maximum salt length");
        assert_eq!(fields[4].len(), 86, "a base64 sha512 checksum");
        for field in [fields[3], fields[4]] {
            assert!(
                field
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'/'),
                "outside the crypt(3) alphabet: {field}"
            );
        }
    }

    /// The hash a board's `login` recomputes must be the one this build wrote.
    ///
    /// Shape alone proves nothing: an implementation that emitted *a* well-formed
    /// `$6$` string over the wrong digest would lock every image out of its own
    /// console, with a build that reported success. Two properties are asserted:
    ///
    ///  1. **Known answer.** The reference vector from Ulrich Drepper's sha512crypt
    ///     specification — the algorithm glibc, musl, and `libxcrypt` implement —
    ///     verifies. That fixes the digest, the round count, and the base64 ordering
    ///     against something outside this codebase.
    ///  2. **Round trip.** A hash this module produces verifies for its own password
    ///     and not for another, which is exactly what `login` does on the board.
    #[test]
    fn the_hash_is_the_one_a_board_will_check_against() {
        use sha_crypt::{PasswordHashRef, PasswordVerifier, ShaCrypt};

        let reference = "$6$saltstring$svn8UoSVapNtMuq1ukKS4tPQd8iKwSMHWjl/O817G3uBnIF\
                         NjnQJuesI68u4OTLiBFdcbYEdFCoEOfaS35inz1";
        let parsed = PasswordHashRef::new(reference).expect("the spec vector parses");
        ShaCrypt::SHA512
            .verify_password(b"Hello world!", parsed)
            .expect("the spec vector's own password verifies");
        assert!(
            ShaCrypt::SHA512
                .verify_password(b"Hello world", parsed)
                .is_err(),
            "a different password must not verify"
        );

        let mine = crypt_password("Example116BitSecret").unwrap();
        let mine = PasswordHashRef::new(&mine).expect("what we write parses as crypt(3)");
        ShaCrypt::SHA512
            .verify_password(b"Example116BitSecret", mine)
            .expect("the account's own password opens the account");
        assert!(
            ShaCrypt::SHA512.verify_password(b"wrong", mine).is_err(),
            "another password must not open it"
        );
    }
}
