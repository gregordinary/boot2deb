//! The shapes a name, a path or a git source must have before the build uses it.
//!
//! Each rule here is a predicate over a string. A caller pairs it with the error of the
//! key it checks, so the rule is written once and the message still gives the field. A
//! failure is a clause that follows the value: "`x y` has a character outside ...".
//!
//! Two properties hold for everything these accept. A value joined onto a directory stays
//! inside it. A value handed to a program as an argument is not read as an option.
//!
//! Host names and network ports follow the rules of [`hostname`](crate::hostname) and
//! [`staticip`](crate::staticip), since the kernel and the resolver set those.
//!
//! Pure string checks. Whether a named thing exists is the caller's question.

/// The longest account or group name `useradd` and `groupadd` accept.
const MAX_ACCOUNT_NAME: usize = 32;

/// Whether `c` may appear in a [`bare_token`].
fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')
}

/// Whether `s` starts with an ASCII letter or digit, which is the leading-character rule
/// of every name here but an account's.
fn starts_alphanumeric(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_alphanumeric())
}

/// An identifier that is also a file name: `[A-Za-z0-9._-]`, starting with a letter or
/// digit.
///
/// The name of a layer, suite, board profile, blob file or keyring has this shape. The
/// leading character rules out `.`, `..`, a hidden file and an option.
///
/// ```
/// use boot2deb_core::names::bare_token;
/// assert!(bare_token("rk3588_bl31_v1.56.elf").is_ok());
/// assert!(bare_token("../etc").is_err());
/// assert!(bare_token("-x").is_err());
/// ```
pub fn bare_token(name: &str) -> Result<(), &'static str> {
    if name.is_empty() {
        Err("is empty")
    } else if !name.chars().all(is_token_char) {
        Err("has a character outside [A-Za-z0-9._-]")
    } else if !starts_alphanumeric(name) {
        Err("does not start with a letter or digit")
    } else {
        Ok(())
    }
}

/// The name of a file in a directory the caller knows: a [`bare_token`] that can also
/// contain `+`.
///
/// The `+` is what a build variant's own files have in their names, since they start with
/// the variant's [reference](crate::buildpoint::BuildPoint::reference).
///
/// ```
/// use boot2deb_core::names::bare_file_name;
/// assert!(bare_file_name("forky+jellyfin.pkgs.lock").is_ok());
/// assert!(bare_file_name("a/b.lock").is_err());
/// ```
pub fn bare_file_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() {
        Err("is empty")
    } else if !name.chars().all(|c| is_token_char(c) || c == '+') {
        Err("has a character outside [A-Za-z0-9._+-]")
    } else if !starts_alphanumeric(name) {
        Err("does not start with a letter or digit")
    } else {
        Ok(())
    }
}

/// An identifier that a build stage uses for a work directory, a cache node and a lock
/// key. It is lowercase letters, digits, `-` and `_`, starting with a letter or digit.
///
/// Narrower than [`bare_token`], so that two names never differ by case alone.
pub fn stage_name(name: &str) -> Result<(), &'static str> {
    let shape = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_');
    if starts_alphanumeric(name) && name.chars().all(shape) {
        Ok(())
    } else {
        Err(
            "is not a bare identifier (lowercase letters, digits, `-` and `_`, starting with \
             a letter or digit)",
        )
    }
}

/// One field of an apt sources entry: printable ASCII with no whitespace, `[` or `]`.
///
/// Whitespace separates the fields of a one-line entry and the brackets delimit its option
/// block, so any of them would be read as structure.
pub fn apt_token(value: &str) -> Result<(), &'static str> {
    if value.is_empty() {
        Err("is empty")
    } else if !value
        .chars()
        .all(|c| c.is_ascii_graphic() && c != '[' && c != ']')
    {
        Err("has whitespace, a bracket or a character outside printable ASCII")
    } else {
        Ok(())
    }
}

/// A Debian package name, as Policy 5.6.1 defines it. It is at least two lowercase
/// letters, digits, `+`, `-` and `.`, starting with a letter or digit.
///
/// ```
/// use boot2deb_core::names::package_name;
/// assert!(package_name("libstdc++6").is_ok());
/// assert!(package_name("x").is_err());
/// ```
pub fn package_name(name: &str) -> Result<(), &'static str> {
    let shape =
        |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '+' | '-' | '.');
    if name.len() >= 2 && starts_alphanumeric(name) && name.chars().all(shape) {
        Ok(())
    } else {
        Err(
            "is not a Debian package name (two or more of lowercase letters, digits, `+`, \
             `-` and `.`, starting with a letter or digit)",
        )
    }
}

/// The name of a user or a group, as `useradd` and `groupadd` accept one without
/// `--badname`. It is a lowercase letter or `_`, then lowercase letters, digits, `_` and
/// `-`, 32 characters at most.
///
/// `usermod -aG` splits its argument on commas, so a comma in a group name would be two
/// groups.
pub fn account_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() {
        Err("is empty")
    } else if name.len() > MAX_ACCOUNT_NAME {
        Err("is longer than 32 characters")
    } else if !name.starts_with(|c: char| c.is_ascii_lowercase() || c == '_') {
        Err("does not start with a lowercase letter or an underscore")
    } else if !name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-'))
    {
        Err("has a character outside [a-z0-9_-]")
    } else {
        Ok(())
    }
}

/// A relative path made only of plain components: not empty, not absolute, and with no
/// empty, `.` or `..` component. Joined onto a directory it stays inside it.
///
/// An empty component is refused because a path here is also a key that is compared as
/// text. With and without a doubled slash, one file would have two keys.
///
/// ```
/// use boot2deb_core::names::plain_relative;
/// assert!(plain_relative("rockchip/board.dtb").is_ok());
/// assert!(plain_relative("a/../b").is_err());
/// assert!(plain_relative("a//b").is_err());
/// ```
pub fn plain_relative(path: &str) -> Result<(), &'static str> {
    if path.is_empty() {
        Err("is empty")
    } else if path.starts_with('/') {
        Err("is an absolute path")
    } else if path.split('/').any(|step| matches!(step, "" | "." | "..")) {
        Err("has an empty, `.` or `..` path component")
    } else {
        Ok(())
    }
}

/// A repository URL that `git` can be given: not empty, not option-like, and with no
/// control character or surrounding whitespace.
///
/// Any scheme and a local path pass. Whether the remote exists is for the fetch to find.
pub fn check_git_url(git: &str) -> Result<(), &'static str> {
    if git.trim().is_empty() {
        Err("has an empty git URL")
    } else if git.starts_with('-') {
        Err("has a git URL that starts with `-`, which git reads as an option")
    } else if git != git.trim() || git.chars().any(char::is_control) {
        Err("has a git URL with surrounding whitespace or a control character")
    } else {
        Ok(())
    }
}

/// A `{ git, ref }` pair the build can fetch. The URL passes [`check_git_url`]. The ref is
/// not empty, not option-like, and has no whitespace or control character.
///
/// Every source in a config layer is checked by this at resolution. The engine guards
/// the same two arguments again where it builds a command line, since a lock is
/// hand-editable.
///
/// ```
/// use boot2deb_core::names::check_git_source;
/// assert!(check_git_source("https://example.org/u-boot.git", "v2026.10").is_ok());
/// assert!(check_git_source("--upload-pack=x", "main").is_err());
/// assert!(check_git_source("https://example.org/u-boot.git", " ").is_err());
/// ```
pub fn check_git_source(git: &str, git_ref: &str) -> Result<(), &'static str> {
    check_git_url(git)?;
    if git_ref.trim().is_empty() {
        Err("has an empty ref")
    } else if git_ref.starts_with('-') {
        Err("has a ref that starts with `-`, which git reads as an option")
    } else if git_ref.chars().any(|c| c.is_whitespace() || c.is_control()) {
        Err("has a ref with whitespace or a control character")
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_cannot_leave_its_directory_or_read_as_an_option() {
        for good in [
            "rk3588",
            "a_b.c",
            "rk3588-mainline-7.4",
            "0001-x.patch",
            "A",
        ] {
            assert_eq!(bare_token(good), Ok(()), "{good}");
            assert_eq!(bare_file_name(good), Ok(()), "{good}");
        }
        for bad in [
            "", ".", "..", ".hidden", "-x.gpg", "_x", "a/b", "a\\b", "a b", "a:b", "a\n", "é",
        ] {
            assert!(bare_token(bad).is_err(), "{bad:?}");
            assert!(bare_file_name(bad).is_err(), "{bad:?}");
        }
        assert!(bare_token("forky+jellyfin.lock").is_err());
        assert!(bare_file_name("forky+jellyfin.lock").is_ok());
        assert!(bare_file_name("+x").is_err());
    }

    #[test]
    fn stage_names_are_lowercase_identifiers() {
        for good in ["mpp", "rkmpp-2", "a_b", "7zip"] {
            assert_eq!(stage_name(good), Ok(()), "{good}");
        }
        for bad in ["", "Mpp", "a.b", "a/b", "-a", "_a", "a b"] {
            assert!(stage_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn an_apt_token_is_one_field_of_a_one_line_entry() {
        for good in ["https://deb.debian.org/debian", "non-free-firmware", "./"] {
            assert_eq!(apt_token(good), Ok(()), "{good}");
        }
        for bad in ["", "a b", "[trusted=yes]", "a]", "a\n", "é"] {
            assert!(apt_token(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn package_names_follow_policy() {
        for good in ["bash", "libstdc++6", "linux-image-7.4", "0ad"] {
            assert_eq!(package_name(good), Ok(()), "{good}");
        }
        for bad in ["", "x", "Bash", "-bash", "a_b", "a b", "a:arm64"] {
            assert!(package_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn account_names_follow_useradd() {
        let longest = "a".repeat(32);
        for good in ["debian", "_apt", "systemd-journal", longest.as_str()] {
            assert_eq!(account_name(good), Ok(()), "{good}");
        }
        let long = "a".repeat(33);
        for bad in ["", "0day", "-x", "Video", "a,b", "a b", long.as_str()] {
            assert!(account_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_plain_relative_path_has_one_spelling_and_stays_inside() {
        for good in ["a", "a/b", "rockchip/x.dtb", "a b/c", "...", "..a"] {
            assert_eq!(plain_relative(good), Ok(()), "{good}");
        }
        for bad in [
            "", "/", "/a", ".", "..", "./a", "a/.", "a/../b", "a//b", "a/",
        ] {
            assert!(plain_relative(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_git_source_is_two_arguments_git_reads_as_positionals() {
        for (git, git_ref) in [
            ("https://example.org/a.git", "main"),
            (
                "git://linux-libre.fsfla.org/releases.git",
                "sources/v7.4-gnu",
            ),
            ("/home/me/my trees/linux", "HEAD~1"),
        ] {
            assert_eq!(check_git_source(git, git_ref), Ok(()), "{git} {git_ref}");
        }
        for (git, git_ref) in [
            ("", "main"),
            ("  ", "main"),
            ("-u", "main"),
            (" https://example.org/a.git", "main"),
            ("https://example.org/\na.git", "main"),
            ("https://example.org/a.git", ""),
            ("https://example.org/a.git", "--force"),
            ("https://example.org/a.git", "a b"),
        ] {
            assert!(
                check_git_source(git, git_ref).is_err(),
                "{git:?} {git_ref:?}"
            );
        }
    }
}
