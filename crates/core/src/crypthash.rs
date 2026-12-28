//! An operator-supplied crypt hash for the first-boot password, and the structural check
//! that accepts one.
//!
//! A config root can choose an image's first-boot password by naming its hash
//! (`first_boot_password = "supplied"` with `first_boot_password_hash`). The build
//! splices that hash into the default account's `/etc/shadow` line as given, and never
//! sees the plaintext. See [`ResolvedImage::first_boot_password`] for how the setting
//! resolves.
//!
//! Two schemes are accepted. Debian's and Ubuntu's `passwd` write yescrypt (`$y$`), as
//! does `mkpasswd -m yescrypt`. `openssl passwd -6` and `mkpasswd -m sha-512` write
//! sha512crypt (`$6$`). libxcrypt reads both on every suite boot2deb builds. Every other
//! scheme is refused, and the refusal gives the two commands.
//!
//! The check is on the hash's shape, not on what it decodes to. It refuses anything that
//! would change the shadow line around it: a `:`, whitespace, or a control character. It
//! also refuses a lock marker, and any string that is not one of the two schemes'
//! encodings. It does not decode yescrypt's parameter string. The guest's libxcrypt is
//! the authority on that, and `boot2deb try` is the end-to-end check.
//!
//! A [`CryptHash`] never appears in boot2deb's output. Its `Debug` and its serialized
//! form name the scheme and a [fingerprint](CryptHash::fingerprint), and no error quotes
//! the value. A CI log of a supplied build therefore never contains the hash. A human-chosen
//! password's hash is the one thing in such an image worth attacking offline.
//!
//! Pure: parsing, the fingerprint, and the redacted forms.
//!
//! [`ResolvedImage::first_boot_password`]: crate::model::ResolvedImage::first_boot_password

use serde::ser::SerializeStruct;
use serde::{Serialize, Serializer};
use sha2::{Digest, Sha256};
use std::fmt;

/// The characters of the crypt base64 alphabet, the only ones a salt or a digest of
/// either accepted scheme contains.
fn is_crypt64(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '.' || c == '/'
}

/// The length of a yescrypt digest: 256 bits in the crypt base64 alphabet.
const YESCRYPT_DIGEST_LEN: usize = 43;

/// The length of a sha512crypt digest: 512 bits in the crypt base64 alphabet.
const SHA512CRYPT_DIGEST_LEN: usize = 86;

/// The most salt characters sha512crypt reads. glibc and libxcrypt truncate a longer
/// salt, so a longer one would install as a different string than the config names.
const SHA512CRYPT_MAX_SALT: usize = 16;

/// The round counts sha512crypt honours as written. Outside this range glibc and
/// libxcrypt clamp the count, so the image would hash with a count the config does not
/// say.
const SHA512CRYPT_ROUNDS: std::ops::RangeInclusive<u64> = 1_000..=999_999_999;

/// How many hex digits of the sha256 the [fingerprint](CryptHash::fingerprint) keeps.
const FINGERPRINT_HEX: usize = 16;

/// A crypt scheme boot2deb accepts for a supplied first-boot password.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CryptScheme {
    /// yescrypt (`$y$`): the scheme Debian's and Ubuntu's `passwd` write.
    Yescrypt,
    /// sha512crypt (`$6$`): what `openssl passwd -6` writes.
    Sha512crypt,
}

impl CryptScheme {
    /// The scheme's name as boot2deb's output writes it.
    pub fn as_str(self) -> &'static str {
        match self {
            CryptScheme::Yescrypt => "yescrypt",
            CryptScheme::Sha512crypt => "sha512crypt",
        }
    }
}

impl fmt::Display for CryptScheme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why a string is not an accepted crypt hash.
///
/// No variant contains any part of the string. A rejected value can be a mistyped hash
/// or a plaintext password pasted into the wrong key. An error that quoted either would
/// put it in a log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CryptHashError {
    /// The value is empty.
    Empty,
    /// The value is a lock marker (`!`, `*`, or a hash behind `!`). A locked account is
    /// a different policy from a supplied password.
    LockMarker,
    /// The value contains `:`, the `/etc/shadow` field separator.
    FieldSeparator,
    /// The value contains whitespace or a control character. A newline would start a
    /// second shadow line.
    Whitespace,
    /// The value does not start with `$`, so it is no modern crypt hash: plaintext, or
    /// the 13-character DES form.
    NotAHash,
    /// The value uses a scheme boot2deb does not accept.
    Scheme(&'static str),
    /// The value uses an accepted scheme but does not have its shape.
    Malformed(CryptScheme, &'static str),
}

impl fmt::Display for CryptHashError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CryptHashError::Empty => f.write_str("the value is empty"),
            CryptHashError::LockMarker => f.write_str(
                "the value is a lock marker (`!` or `*`), which locks the account rather \
                 than setting a password",
            ),
            CryptHashError::FieldSeparator => f.write_str(
                "the value contains `:`, which would split the /etc/shadow line into other \
                 fields",
            ),
            CryptHashError::Whitespace => f.write_str(
                "the value contains whitespace or a control character, which would rewrite \
                 other /etc/shadow fields or lines",
            ),
            CryptHashError::NotAHash => f.write_str(
                "the value is not a crypt hash (it does not start with `$`); the key holds \
                 a hash, never the password itself",
            ),
            CryptHashError::Scheme(name) => {
                write!(
                    f,
                    "the value is a {name} hash, which boot2deb does not accept"
                )
            }
            CryptHashError::Malformed(scheme, why) => {
                write!(f, "the value is not a well-formed {scheme} hash: {why}")
            }
        }
    }
}

impl std::error::Error for CryptHashError {}

/// A validated crypt hash of a first-boot password, in one of the accepted
/// [schemes](CryptScheme).
///
/// Built only by [`parse`](Self::parse), so holding one means the string passed the
/// structural check. Its `Debug` and its serialized form show the scheme and the
/// [fingerprint](Self::fingerprint), never the hash. The one reader of the hash itself
/// is [`shadow_field`](Self::shadow_field), which the image stage splices into
/// `/etc/shadow`.
#[derive(Clone, PartialEq, Eq)]
pub struct CryptHash {
    /// The hash, exactly as the config gave it.
    text: String,
    /// Its scheme, read from the prefix.
    scheme: CryptScheme,
}

impl CryptHash {
    /// Check `value` and admit it as a hash, or say why it is refused.
    ///
    /// # Errors
    ///
    /// A [`CryptHashError`] naming the first rule `value` breaks, never quoting it.
    pub fn parse(value: &str) -> Result<Self, CryptHashError> {
        if value.is_empty() {
            return Err(CryptHashError::Empty);
        }
        if value.starts_with('!') || value.starts_with('*') {
            return Err(CryptHashError::LockMarker);
        }
        // Whitespace first: a newline starts a second shadow line, and the line it
        // starts usually contains `:` as well. Naming the newline is the useful answer.
        if value.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(CryptHashError::Whitespace);
        }
        if value.contains(':') {
            return Err(CryptHashError::FieldSeparator);
        }
        let Some(rest) = value.strip_prefix('$') else {
            return Err(CryptHashError::NotAHash);
        };
        let fields: Vec<&str> = rest.split('$').collect();
        let scheme = match fields[0] {
            "y" => {
                check_yescrypt(&fields[1..])?;
                CryptScheme::Yescrypt
            }
            "6" => {
                check_sha512crypt(&fields[1..])?;
                CryptScheme::Sha512crypt
            }
            other => return Err(CryptHashError::Scheme(scheme_name(other))),
        };
        Ok(Self {
            text: value.to_string(),
            scheme,
        })
    }

    /// The hash's scheme.
    pub fn scheme(&self) -> CryptScheme {
        self.scheme
    }

    /// A short, stable name for this hash that does not contain it. It is `sha256:` and
    /// the first 16 hex digits of the sha256 of the hash string.
    ///
    /// It tells two hashes apart. A record can then say which one an image has, and a
    /// check can say whether the image still has the one the config specifies. It is no
    /// help to an attacker: testing a guessed password against it needs the salt, which
    /// only the hash contains.
    pub fn fingerprint(&self) -> String {
        let digest = Sha256::digest(self.text.as_bytes());
        let hex: String = digest
            .iter()
            .take(FINGERPRINT_HEX / 2)
            .map(|b| format!("{b:02x}"))
            .collect();
        format!("sha256:{hex}")
    }

    /// The hash itself, for the password field of the account's `/etc/shadow` line.
    ///
    /// The structural check guarantees it contains no `:`, whitespace or control
    /// character, so it cannot spill into another field or line.
    pub fn shadow_field(&self) -> &str {
        &self.text
    }
}

impl fmt::Debug for CryptHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CryptHash")
            .field("scheme", &self.scheme)
            .field("fingerprint", &self.fingerprint())
            .finish()
    }
}

/// Serialized as `{ scheme, fingerprint }`, the same redacted form as `Debug`, so
/// `resolve --json` shows which hash a point resolves to and not the hash.
impl Serialize for CryptHash {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut s = serializer.serialize_struct("CryptHash", 2)?;
        s.serialize_field("scheme", &self.scheme)?;
        s.serialize_field("fingerprint", &self.fingerprint())?;
        s.end()
    }
}

/// The name of a scheme boot2deb refuses, by its crypt prefix. A prefix this does not
/// know is named generically, since it may be the start of a mistyped password.
fn scheme_name(id: &str) -> &'static str {
    match id {
        "1" => "md5crypt ($1$)",
        "2a" | "2b" | "2x" | "2y" => "bcrypt ($2b$)",
        "5" => "sha256crypt ($5$)",
        "7" => "scrypt ($7$)",
        "gy" => "gost-yescrypt ($gy$)",
        "sha1" => "sha1crypt ($sha1$)",
        "md5" => "SunMD5 ($md5$)",
        _ => "unrecognized",
    }
}

/// Check a yescrypt hash's fields after `$y$`: a parameter string, a salt and a
/// 43-character digest, each non-empty and in the crypt alphabet.
fn check_yescrypt(fields: &[&str]) -> Result<(), CryptHashError> {
    let bad = |why| Err(CryptHashError::Malformed(CryptScheme::Yescrypt, why));
    let [params, salt, digest] = fields else {
        return bad("it needs exactly three `$`-separated fields after `$y$`");
    };
    if params.is_empty() || salt.is_empty() {
        return bad("its parameter string and salt must not be empty");
    }
    if !params.chars().chain(salt.chars()).all(is_crypt64) {
        return bad("its parameter string or salt has a character outside ./0-9A-Za-z");
    }
    if digest.len() != YESCRYPT_DIGEST_LEN || !digest.chars().all(is_crypt64) {
        return bad("its digest is not 43 characters of ./0-9A-Za-z");
    }
    Ok(())
}

/// Check a sha512crypt hash's fields after `$6$`: an optional `rounds=N`, a salt of 1 to
/// 16 characters and an 86-character digest, in the crypt alphabet.
fn check_sha512crypt(fields: &[&str]) -> Result<(), CryptHashError> {
    let bad = |why| Err(CryptHashError::Malformed(CryptScheme::Sha512crypt, why));
    let (salt, digest) = match fields {
        [salt, digest] => (salt, digest),
        [rounds, salt, digest] => {
            let Some(n) = rounds.strip_prefix("rounds=") else {
                return bad("its first of three fields after `$6$` is not `rounds=N`");
            };
            if n.is_empty() || !n.chars().all(|c| c.is_ascii_digit()) {
                return bad("its round count is not a decimal number");
            }
            // libxcrypt refuses to hash with such a setting, so no password would match.
            if n.starts_with('0') {
                return bad("its round count starts with a zero, which crypt does not read");
            }
            match n.parse::<u64>() {
                Ok(n) if SHA512CRYPT_ROUNDS.contains(&n) => {}
                _ => return bad("its round count is outside 1000..=999999999"),
            }
            (salt, digest)
        }
        _ => return bad("it needs a salt and a digest after `$6$`, with an optional rounds=N"),
    };
    if salt.is_empty() || salt.len() > SHA512CRYPT_MAX_SALT || !salt.chars().all(is_crypt64) {
        return bad("its salt is not 1 to 16 characters of ./0-9A-Za-z");
    }
    if digest.len() != SHA512CRYPT_DIGEST_LEN || !digest.chars().all(is_crypt64) {
        return bad("its digest is not 86 characters of ./0-9A-Za-z");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `mkpasswd -m yescrypt` (whois 5.5.22, libxcrypt 4.4.36).
    const YESCRYPT: &str =
        "$y$j9T$gvKlIol.znHQIkCtXFT1S0$.30Z0ypfuSvsVWCFep4UYIalkRvfBr.AlJ7HbK6P8a3";
    /// `mkpasswd -m sha-512`.
    const SHA512: &str = "$6$WYejYKy2EumNZL76$4zEK.INdhPcf9raavyyrVWeRuh2xedu.pO4TwGllspDn9o06zL21F4DtfoyeMSd2GlaORiFJ4K9SNX6JxJi4s.";
    /// `mkpasswd -m sha-512 -R 10000`.
    const SHA512_ROUNDS: &str = "$6$rounds=10000$IdyqoRVcJjU2WZ73$iY7.3EqzCKcU7WViV2Wwsu5PP5arF4MaY8mR6qh9j0654ADCql4HfDiGIXFIR2Y8u1YpouvblT5CpWt.CwEAv.";
    /// `openssl passwd -6 -salt ab`: a short salt.
    const OPENSSL_SHORT_SALT: &str = "$6$ab$td.Yv18i64fuHSCSFfhcg9cvGN/q.1N72dPYEBvvVyQIQbX2mVX2dRrHRg.vLlqSchKS1d4urAkRbfv.vYLNE1";
    /// `openssl passwd -6`.
    const OPENSSL: &str = "$6$FK8WduPH.b/hF0FW$n8fKsNlTnvqQTkw94a/lfBm6pr7jTSw8RNg4B24xNAdZdJRtprCJuZmJ8Vf51b09Wm6IBgagkN2li37LvV6I90";

    #[test]
    fn the_hashes_the_named_tools_write_are_accepted() {
        assert_eq!(
            CryptHash::parse(YESCRYPT).unwrap().scheme(),
            CryptScheme::Yescrypt
        );
        for h in [SHA512, SHA512_ROUNDS, OPENSSL_SHORT_SALT, OPENSSL] {
            assert_eq!(
                CryptHash::parse(h).unwrap().scheme(),
                CryptScheme::Sha512crypt,
                "{h}"
            );
        }
        // The value goes into the shadow line exactly as given.
        assert_eq!(CryptHash::parse(SHA512).unwrap().shadow_field(), SHA512);
    }

    #[test]
    fn other_schemes_are_refused_by_name() {
        for (hash, name) in [
            ("$1$AdX9.aFA$/TROfTNbJ3ZrKWTQgNMSC/", "md5crypt"),
            (
                "$2b$05$IUx2PR1NzeTv1TGf9ggoI./vJUj6/fdbHhAWvXBx9alEMycve1JFy",
                "bcrypt",
            ),
            (
                "$5$gpzf5k3No0cipIGJ$AaLN6W4uuYWiRcNH9bL3z7NQHAhhA7WJLTG3fviY6R5",
                "sha256crypt",
            ),
            (
                "$gy$j9T$3Fc4N6ldhLwDJ0gsNu0mq1$DpsfnAIR4YfeITNbYRXo.Q3GIpaJp1ZPkKKih3FvTE3",
                "gost-yescrypt",
            ),
            (
                "$7$CU..../..../F6Kqr.flbwFR3uIwZv4A1$DLW7yVlyBQw.j63mgVQNIAgSjrRm7FVPl1e.CxpOOyD",
                "scrypt",
            ),
        ] {
            let err = CryptHash::parse(hash).unwrap_err();
            assert!(matches!(err, CryptHashError::Scheme(_)), "{hash}");
            assert!(err.to_string().contains(name), "{err}");
        }
        // DES has no `$` prefix at all, and neither does a pasted password.
        for value in ["SmhwaxgH/JHXk", "correct-horse-battery"] {
            assert_eq!(CryptHash::parse(value), Err(CryptHashError::NotAHash));
        }
        // An unknown prefix is named generically: it may be a password starting with `$`.
        let err = CryptHash::parse("$ecretPassw0rd").unwrap_err();
        assert_eq!(err, CryptHashError::Scheme("unrecognized"));
        assert!(!err.to_string().contains("ecret"));
    }

    #[test]
    fn values_that_would_change_the_shadow_line_are_refused() {
        assert_eq!(CryptHash::parse(""), Err(CryptHashError::Empty));
        for lock in ["!", "*", "!!", &format!("!{SHA512}"), "*LK*"] {
            assert_eq!(
                CryptHash::parse(lock),
                Err(CryptHashError::LockMarker),
                "{lock}"
            );
        }
        assert_eq!(
            CryptHash::parse(&format!("{YESCRYPT}:0:0")),
            Err(CryptHashError::FieldSeparator)
        );
        for spill in [
            format!("{YESCRYPT}\nroot::0:0:99999:7:::"),
            format!("{YESCRYPT} "),
            format!(" {YESCRYPT}"),
            format!("{YESCRYPT}\t"),
            format!("{YESCRYPT}\r"),
        ] {
            assert_eq!(
                CryptHash::parse(&spill),
                Err(CryptHashError::Whitespace),
                "{spill:?}"
            );
        }
    }

    #[test]
    fn a_malformed_hash_of_an_accepted_scheme_is_refused() {
        let malformed =
            |v: &str| matches!(CryptHash::parse(v), Err(CryptHashError::Malformed(_, _)));
        // A digest one character short, and one long.
        assert!(malformed(&YESCRYPT[..YESCRYPT.len() - 1]));
        assert!(malformed(&format!("{YESCRYPT}a")));
        assert!(malformed(&SHA512[..SHA512.len() - 1]));
        // A missing field, an empty parameter string, an empty salt.
        assert!(malformed(
            "$y$j9T$.30Z0ypfuSvsVWCFep4UYIalkRvfBr.AlJ7HbK6P8a3"
        ));
        assert!(malformed(
            "$y$$gvKlIol.znHQIkCtXFT1S0$.30Z0ypfuSvsVWCFep4UYIalkRvfBr.AlJ7HbK6P8a3"
        ));
        assert!(malformed(
            "$6$$4zEK.INdhPcf9raavyyrVWeRuh2xedu.pO4TwGllspDn9o06zL21F4DtfoyeMSd2GlaORiFJ4K9SNX6JxJi4s."
        ));
        // A salt longer than sha512crypt reads, and one outside the alphabet.
        assert!(malformed(
            "$6$WYejYKy2EumNZL76x$4zEK.INdhPcf9raavyyrVWeRuh2xedu.pO4TwGllspDn9o06zL21F4DtfoyeMSd2GlaORiFJ4K9SNX6JxJi4s."
        ));
        assert!(malformed(
            "$6$WYejYK-2EumNZL76$4zEK.INdhPcf9raavyyrVWeRuh2xedu.pO4TwGllspDn9o06zL21F4DtfoyeMSd2GlaORiFJ4K9SNX6JxJi4s."
        ));
        // Round counts glibc would clamp, ones it refuses for a leading zero, and ones
        // that are not numbers.
        let digest = &SHA512_ROUNDS["$6$rounds=10000$".len()..];
        for rounds in [
            "999",
            "1000000000",
            "010000",
            "0",
            "",
            "1e4",
            "+5000",
            "rounds",
        ] {
            assert!(
                malformed(&format!("$6$rounds={rounds}${digest}")),
                "rounds={rounds}"
            );
        }
        assert!(CryptHash::parse(&format!("$6$rounds=1000${digest}")).is_ok());
        assert!(CryptHash::parse(&format!("$6$rounds=999999999${digest}")).is_ok());
        assert!(malformed(&format!("$6$round=5000${digest}")));
    }

    #[test]
    fn neither_debug_nor_serde_nor_an_error_shows_the_hash() {
        let hash = CryptHash::parse(SHA512).unwrap();
        let salt = "WYejYKy2EumNZL76";
        let debug = format!("{hash:?}");
        assert!(!debug.contains(salt), "{debug}");
        assert!(debug.contains("Sha512crypt"), "{debug}");
        assert!(debug.contains(&hash.fingerprint()), "{debug}");
        let json = serde_json::to_string(&hash).unwrap();
        assert!(!json.contains(salt), "{json}");
        assert_eq!(
            json,
            format!(
                r#"{{"scheme":"sha512crypt","fingerprint":"{}"}}"#,
                hash.fingerprint()
            )
        );
        // Every refusal of a value that contains a real hash leaves the hash out.
        for bad in [
            format!("!{SHA512}"),
            format!("{SHA512}:x"),
            format!("{SHA512}\n"),
            SHA512[..SHA512.len() - 1].to_string(),
        ] {
            let err = CryptHash::parse(&bad).unwrap_err().to_string();
            assert!(!err.contains(salt), "{err}");
        }
    }

    #[test]
    fn the_fingerprint_is_stable_and_tells_hashes_apart() {
        let a = CryptHash::parse(SHA512).unwrap().fingerprint();
        assert_eq!(a, CryptHash::parse(SHA512).unwrap().fingerprint());
        assert_ne!(a, CryptHash::parse(OPENSSL).unwrap().fingerprint());
        assert!(a.starts_with("sha256:"));
        assert_eq!(a.len(), "sha256:".len() + 16);
        assert!(a["sha256:".len()..].chars().all(|c| c.is_ascii_hexdigit()));
        // The sha256 of the hash string, truncated.
        let full: String = Sha256::digest(SHA512.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(a, format!("sha256:{}", &full[..16]));
    }
}
