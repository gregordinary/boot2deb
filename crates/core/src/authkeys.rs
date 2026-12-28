//! The shape of an `authorized_keys` entry.
//!
//! Its own module because the check has to be strict about one thing in particular.
//! The value is authored as an SSH key. It is written to the file that decides who can log
//! in as the image's default account.
//!
//! A malformed entry is not a cosmetic problem. `sshd` skips a line it cannot parse
//! and says so only in its own log, on a board that might have no console. The failure
//! surfaces as "my key does not work" with nothing to read. Everything checkable
//! offline is therefore checked here, at resolution, where the message can name the
//! line.
//!
//! Pure and host-independent. Nothing here touches the filesystem or the network.

/// Key types `sshd` accepts and this builder will write. `ssh-dss` is deliberately
/// absent: OpenSSH removed DSA support entirely, so a DSA line in the file is one
/// nothing on the image can authenticate with.
pub const KEY_TYPES: &[&str] = &[
    "ssh-ed25519",
    "ssh-rsa",
    "ecdsa-sha2-nistp256",
    "ecdsa-sha2-nistp384",
    "ecdsa-sha2-nistp521",
    "sk-ssh-ed25519@openssh.com",
    "sk-ecdsa-sha2-nistp256@openssh.com",
];

/// Check `entry` against the shape of an `authorized_keys` line, which is:
///
/// - A key type from [`KEY_TYPES`].
/// - A base64 key blob whose *own* embedded type name agrees with it.
/// - An optional trailing comment.
///
/// Returns `Err` with a terse clause naming the offending property. The caller wraps
/// it in the typed error that suits where the value was authored, the same convention
/// as [`crate::hostname::check`].
///
/// Four rejections matter more than the rest:
///
///  - **Private key material.** A `-----BEGIN … PRIVATE KEY-----` block here means the
///    author reached for `id_ed25519` instead of `id_ed25519.pub`. The consequence is a
///    private key baked into every copy of a distributable image. This is checked
///    before anything else so the message is about *that* and not about field count.
///  - **Options prefixes** (`restrict`, `command="…"`, `from="…"`). `sshd` accepts them
///    and this does not. Their syntax is quoted, comma-separated, and shell-adjacent,
///    and a builder that half-understood them would silently write a weaker restriction
///    than the author wrote. An entry here is a bare key.
///  - **A blob that is not a whole key of its type.** The wire encoding of every accepted
///    key is a list of length-prefixed fields that starts with the type. Every field is
///    read, and they must use up the blob exactly and have the type's own sizes. A
///    truncated or line-wrapped paste is therefore caught here rather than at first
///    login.
///  - **Embedded newlines.** One entry is one line. A value containing a newline would
///    become two lines in the file, the second of them unvalidated.
pub fn check_authorized_key(entry: &str) -> Result<(), &'static str> {
    // Before field-splitting: a pasted private key is the one error whose real cause is
    // invisible in any message about structure.
    if entry.contains("PRIVATE KEY") {
        return Err(
            "this is private key material — authorize the public key (the '.pub' file) instead",
        );
    }
    if entry.contains('\n') || entry.contains('\r') {
        return Err("contains a newline; one entry is one line");
    }
    if entry.trim().is_empty() {
        return Err("empty");
    }
    // Leading/trailing space would survive into the file; require the authored value to
    // be the line, so what is validated is what is written.
    if entry != entry.trim() {
        return Err("has leading or trailing whitespace");
    }

    let mut fields = entry.splitn(3, ' ');
    let key_type = fields.next().unwrap_or_default();
    let blob = fields.next().unwrap_or_default();
    let comment = fields.next();

    if blob.is_empty() {
        // An options prefix is the likely cause of a one-field line, and it is worth
        // naming: the author wrote something sshd would accept.
        if key_type.contains('=') || key_type.contains(',') {
            return Err(
                "looks like an options prefix; write a bare '<type> <base64> [comment]' entry",
            );
        }
        return Err("expected '<type> <base64-key> [comment]'");
    }
    if !KEY_TYPES.contains(&key_type) {
        // An options prefix with a key after it gets to this branch, since the first
        // field is then the options rather than a type.
        return Err(
            "unknown key type — expected one of ssh-ed25519, ssh-rsa, ecdsa-sha2-nistp256/384/521, \
             or their sk- security-key forms (an options prefix is not accepted)",
        );
    }
    let decoded = crate::base64::decode(blob)
        .filter(|d| !d.is_empty())
        .ok_or("key blob is not valid base64")?;
    check_key_blob(key_type, &decoded)?;
    // The comment is passed to no shell as source (the build writes the file with
    // `printf '%s'`), so it only has to be printable and single-line.
    match comment {
        Some(c) if c.chars().any(|ch| ch.is_control()) => {
            Err("comment contains a control character")
        }
        _ => Ok(()),
    }
}

/// Check that `decoded` is one whole public key of type `key_type`, in the SSH wire
/// encoding: the type name, then the fields that type has.
///
///  - `ssh-ed25519`: a 32-byte key.
///  - `sk-ssh-ed25519@openssh.com`: a 32-byte key and an application string.
///  - `ecdsa-sha2-<curve>`: the curve name and an uncompressed point of its size.
///  - `sk-ecdsa-sha2-nistp256@openssh.com`: the same, and an application string.
///  - `ssh-rsa`: an exponent and a modulus.
///
/// Whether the numbers are a usable key (a point on the curve, a modulus long enough for
/// `sshd`) is not checked.
fn check_key_blob(key_type: &str, decoded: &[u8]) -> Result<(), &'static str> {
    let fields = wire_fields(decoded).ok_or("key blob is truncated or not an SSH key encoding")?;
    let (embedded, rest) = fields
        .split_first()
        .ok_or("key blob is truncated or not an SSH key encoding")?;
    if *embedded != key_type.as_bytes() {
        return Err(
            "key blob does not match its type name — the value looks truncated or re-wrapped",
        );
    }
    let whole = match (key_type, rest) {
        ("ssh-ed25519", [key]) => key.len() == 32,
        ("sk-ssh-ed25519@openssh.com", [key, app]) => key.len() == 32 && !app.is_empty(),
        ("ssh-rsa", [e, n]) => !e.is_empty() && !n.is_empty(),
        ("ecdsa-sha2-nistp256", [curve, point]) => is_curve_point(curve, point, b"nistp256", 65),
        ("ecdsa-sha2-nistp384", [curve, point]) => is_curve_point(curve, point, b"nistp384", 97),
        ("ecdsa-sha2-nistp521", [curve, point]) => is_curve_point(curve, point, b"nistp521", 133),
        ("sk-ecdsa-sha2-nistp256@openssh.com", [curve, point, app]) => {
            is_curve_point(curve, point, b"nistp256", 65) && !app.is_empty()
        }
        _ => false,
    };
    if whole {
        Ok(())
    } else {
        Err("key blob is not a whole key of its type — the value looks truncated")
    }
}

/// Whether `curve` is the name `name`, and `point` an uncompressed point (`0x04`, then
/// both coordinates) of `len` bytes.
fn is_curve_point(curve: &[u8], point: &[u8], name: &[u8], len: usize) -> bool {
    curve == name && point.len() == len && point[0] == 4
}

/// The fields of an SSH wire encoding: each a 32-bit big-endian length and that many
/// bytes. `None` when a length runs past the end, or bytes are left over that hold no
/// whole field.
fn wire_fields(mut data: &[u8]) -> Option<Vec<&[u8]>> {
    let mut fields = Vec::new();
    while !data.is_empty() {
        let (len, rest) = data.split_first_chunk::<4>()?;
        let len = usize::try_from(u32::from_be_bytes(*len)).ok()?;
        let (field, rest) = rest.split_at_checked(len)?;
        fields.push(field);
        data = rest;
    }
    Some(fields)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real ed25519 public key, as `ssh-keygen` writes it.
    const ED25519: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBl5Nn9dY/aLK4WVQ5c4tYlYCkkC1J3Ry+d0nc3TgtDe operator@workstation";
    /// The same key with no comment — `authorized_keys` does not require one.
    const ED25519_NO_COMMENT: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBl5Nn9dY/aLK4WVQ5c4tYlYCkkC1J3Ry+d0nc3TgtDe";

    #[test]
    fn accepts_a_real_key_with_and_without_a_comment() {
        assert_eq!(check_authorized_key(ED25519), Ok(()));
        assert_eq!(check_authorized_key(ED25519_NO_COMMENT), Ok(()));
    }

    /// The decode is only trustworthy if it agrees with the encoding `ssh-keygen`
    /// produces, so assert the field it exists to read.
    #[test]
    fn reads_the_type_name_out_of_a_real_key_blob() {
        let blob = ED25519.split(' ').nth(1).unwrap();
        let decoded = crate::base64::decode(blob).expect("a real key blob decodes");
        let fields = wire_fields(&decoded).expect("a real key blob is whole fields");
        assert_eq!(fields[0], b"ssh-ed25519");
        assert_eq!((fields.len(), fields[1].len()), (2, 32));
    }

    /// The catastrophic paste: a private key would otherwise be baked into every copy
    /// of a distributable image.
    #[test]
    fn rejects_private_key_material_by_name() {
        let private =
            "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaA==\n-----END OPENSSH PRIVATE KEY-----";
        let why = check_authorized_key(private).expect_err("private key material is refused");
        assert!(why.contains("private key material"), "unhelpful: {why}");
        // Even reduced to one line — the check must not depend on the newline.
        let one_line = "-----BEGIN OPENSSH PRIVATE KEY----- b3BlbnNzaA==";
        assert!(check_authorized_key(one_line).is_err());
    }

    #[test]
    fn rejects_a_blob_that_disagrees_with_its_type_name() {
        // An rsa blob under an ed25519 type name. Both halves are individually
        // well-formed — the base64 decodes, and it decodes to a real SSH encoding whose
        // own first field reads `ssh-rsa` — so only the cross-check catches it.
        let mismatched = "ssh-ed25519 AAAAB3NzaC1yc2E=";
        assert_eq!(
            wire_fields(&crate::base64::decode("AAAAB3NzaC1yc2E=").unwrap()),
            Some(vec![&b"ssh-rsa"[..]]),
            "the fixture must really contain the other type"
        );
        let why = check_authorized_key(mismatched).expect_err("mismatch is refused");
        assert!(why.contains("does not match its type name"), "got: {why}");
    }

    #[test]
    fn rejects_a_truncated_or_rewrapped_blob() {
        // Line-wrapped by a mail client: the second half became a comment, and what is
        // left decodes to bytes that are no longer a key.
        assert!(check_authorized_key("ssh-ed25519 AAAAC3NzaC1lZDI1").is_err());
        // Not base64 at all.
        assert_eq!(
            check_authorized_key("ssh-ed25519 not-base64!!"),
            Err("key blob is not valid base64")
        );
    }

    /// An entry of type `key_type` whose blob encodes `fields` after the type name.
    fn entry(key_type: &str, fields: &[&[u8]]) -> String {
        let mut blob = Vec::new();
        for field in std::iter::once(key_type.as_bytes()).chain(fields.iter().copied()) {
            blob.extend((field.len() as u32).to_be_bytes());
            blob.extend(field);
        }
        format!("{key_type} {}", crate::base64::encode(&blob))
    }

    /// An uncompressed point of `len` bytes.
    fn point(len: usize) -> Vec<u8> {
        let mut p = vec![7; len];
        p[0] = 4;
        p
    }

    #[test]
    fn accepts_a_whole_key_of_every_type() {
        let key = [7u8; 32];
        let app = b"ssh:";
        let (p256, p384, p521) = (point(65), point(97), point(133));
        let entries = [
            entry("ssh-ed25519", &[&key]),
            entry("ssh-rsa", &[&[1, 0, 1], &[7; 385]]),
            entry("ecdsa-sha2-nistp256", &[b"nistp256", &p256]),
            entry("ecdsa-sha2-nistp384", &[b"nistp384", &p384]),
            entry("ecdsa-sha2-nistp521", &[b"nistp521", &p521]),
            entry("sk-ssh-ed25519@openssh.com", &[&key, app]),
            entry(
                "sk-ecdsa-sha2-nistp256@openssh.com",
                &[b"nistp256", &p256, app],
            ),
        ];
        assert_eq!(entries.len(), KEY_TYPES.len());
        for e in entries {
            assert_eq!(check_authorized_key(&e), Ok(()), "{e}");
        }
    }

    /// A type name with no key after it, a field cut short, a field missing, one too
    /// many, and bytes left over: each has the right type name and is no key.
    #[test]
    fn rejects_a_blob_that_is_not_a_whole_key_of_its_type() {
        let key = [7u8; 32];
        let p256 = point(65);
        let mut compressed = p256.clone();
        compressed[0] = 2;
        let mut refused = vec![
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5".to_string(),
            entry("ssh-ed25519", &[&key[..31]]),
            entry("ssh-ed25519", &[&key, b"extra"]),
            entry("sk-ssh-ed25519@openssh.com", &[&key]),
            entry("sk-ssh-ed25519@openssh.com", &[&key, b""]),
            entry("ssh-rsa", &[&[1, 0, 1]]),
            entry("ssh-rsa", &[&[1, 0, 1], b""]),
            entry("ssh-rsa", &[b"", &[7; 385]]),
            entry("ecdsa-sha2-nistp256", &[b"nistp256"]),
            entry("ecdsa-sha2-nistp256", &[b"nistp384", &p256]),
            entry("ecdsa-sha2-nistp256", &[b"nistp256", &p256[..64]]),
            entry("ecdsa-sha2-nistp256", &[b"nistp256", b""]),
            entry("ecdsa-sha2-nistp256", &[b"nistp256", &compressed]),
            entry("ecdsa-sha2-nistp384", &[b"nistp384", &p256]),
            entry("sk-ecdsa-sha2-nistp256@openssh.com", &[b"nistp256", &p256]),
        ];
        // The real key with its last bytes cut off, and with bytes after it.
        let blob = crate::base64::decode(ED25519.split(' ').nth(1).unwrap()).unwrap();
        let mut longer = blob.clone();
        longer.extend([0, 0]);
        for bytes in [&blob[..blob.len() - 3], &longer] {
            refused.push(format!("ssh-ed25519 {}", crate::base64::encode(bytes)));
        }
        for e in refused {
            assert!(check_authorized_key(&e).is_err(), "accepted {e}");
        }
    }

    #[test]
    fn rejects_shapes_that_are_not_a_bare_key() {
        // Missing the blob.
        assert!(check_authorized_key("ssh-ed25519").is_err());
        // DSA: sshd cannot authenticate it at all, so accepting it would ship a line
        // that silently never works.
        assert!(check_authorized_key("ssh-dss AAAAB3NzaC1kc3MAAACBAaaa").is_err());
        // An options prefix is refused, and says so.
        let why = check_authorized_key(&format!("restrict {ED25519}"))
            .expect_err("options prefixes are refused");
        assert!(why.contains("options prefix"), "got: {why}");
        // A one-field options line gives the same cause.
        let why = check_authorized_key("command=\"/bin/true\"").expect_err("refused");
        assert!(why.contains("options prefix"), "got: {why}");
    }

    #[test]
    fn rejects_whitespace_and_control_characters() {
        assert!(check_authorized_key("").is_err());
        assert!(check_authorized_key("   ").is_err());
        assert!(check_authorized_key(&format!("  {ED25519}")).is_err());
        assert!(check_authorized_key(&format!("{ED25519}\n")).is_err());
        // Two keys in one entry: the second line would reach the file unvalidated.
        assert!(check_authorized_key(&format!("{ED25519}\n{ED25519}")).is_err());
        assert!(check_authorized_key(&format!("{ED25519_NO_COMMENT} tab\there")).is_err());
    }
}
