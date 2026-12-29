//! How an upstream tag is written, and the version read out of it.
//!
//! Pure string handling over `semver`, with no I/O anywhere in it.
//!
//! One place decides what `sources/v7.1.6-gnu`, `v2026.04`, `n8.1.3`, and `v7.2-rc1`
//! mean. Two places deciding it differently is a silent wrong answer. One example is a
//! range gate that accepts a tag an upgrade survey calls incomparable, or the reverse.
//!
//! Four questions live here:
//!
//! - **What version is this tag?** [`parse_tag`], used by the patch-series range
//!   gate ([`crate::series`]) to decide whether a series claims a kernel, and by the
//!   upgrade survey ([`crate::outdated`]) to order releases.
//! - **Is this tag written like that one?** [`TagShape`], used only by the survey. A
//!   repo advertises tags from several naming schemes at once, and only the ones
//!   written like the pin are candidates to upgrade it to.
//! - **How is this version written for Debian?** [`sanitize_deb_version`], used by
//!   every package boot2deb versions itself.
//! - **What version is a package built from this ref?** [`source_deb_version`], for the
//!   packages built from a git pin at a lock revision.

use crate::error::ConfigError;
use semver::Version;

/// The suffix GNU Linux-libre appends to the kernel version it deblobs — its
/// `EXTRAVERSION`, and the tail of every tag it publishes (`sources/v7.1.6-gnu`).
const LIBRE_SUFFIX: &str = "-gnu";

/// The letters a release tag may have in front of its version: `v` on the kernel,
/// u-boot and most projects (`v7.1.6`, `v2026.04`), `n` on FFmpeg (`n8.1.3`).
const RELEASE_PREFIXES: [char; 2] = ['v', 'n'];

/// Split a release prefix off a tag leaf, when one of [`RELEASE_PREFIXES`] is
/// directly followed by a digit. Requiring the digit keeps branch names whole:
/// `next` and `master` have no prefix.
fn split_prefix(leaf: &str) -> (Option<char>, &str) {
    let mut chars = leaf.chars();
    match (chars.next(), chars.next()) {
        (Some(p), Some(d)) if RELEASE_PREFIXES.contains(&p) && d.is_ascii_digit() => {
            (Some(p), &leaf[p.len_utf8()..])
        }
        _ => (None, leaf),
    }
}

/// Parse a version tag into a [`Version`]. The tag can contain any of:
///
/// - A namespace (`sources/v7.1.6-gnu` → `7.1.6`).
/// - A leading `v`, or FFmpeg's leading `n` (`n8.1.3` → `8.1.3`).
/// - A missing patch component (`v7.1` → `7.1.0`).
/// - Zero-padded components (`v2026.04` → `2026.4.0`).
/// - The GNU Linux-libre `-gnu` suffix.
///
/// Prerelease suffixes (`-rc2`) are preserved as semver prereleases, so a
/// release-only range excludes them and an upgrade survey can decline to offer one.
///
/// Serves every axis: kernel tags (`v7.1.3`), u-boot's `vYYYY.MM` release tags,
/// FFmpeg's `nX.Y.Z` release tags, and the `patches` repo's release tags.
///
/// # Errors
///
/// [`ConfigError::InvalidVersion`] when what remains after normalization is not a
/// semver version — a branch name, say, or a tag naming no version at all.
///
/// ```
/// use boot2deb_core::version::parse_tag;
/// assert_eq!(parse_tag("v7.1.6").unwrap().to_string(), "7.1.6");
/// assert_eq!(parse_tag("v7.1").unwrap().to_string(), "7.1.0");
/// assert_eq!(parse_tag("v2026.04").unwrap().to_string(), "2026.4.0");
/// assert_eq!(parse_tag("sources/v7.1.6-gnu").unwrap().to_string(), "7.1.6");
/// assert_eq!(parse_tag("n8.1.3").unwrap().to_string(), "8.1.3");
/// assert!(parse_tag("master").is_err());
/// ```
pub fn parse_tag(s: &str) -> Result<Version, ConfigError> {
    // A tag may live under a namespace — GNU Linux-libre publishes its trees as
    // `refs/tags/sources/v7.1.6-gnu` — and the version is its last segment. The
    // whole ref stays the lock's `reference` (it is what git resolves); only the
    // version read out of it is narrowed.
    let stripped = s.rsplit('/').next().unwrap_or(s);
    let (_, stripped) = split_prefix(stripped);
    // `-gnu` is a *variant* marker, not a prerelease: linux-libre 7.1.6-gnu **is**
    // 7.1.6 with the nonfree-firmware loaders removed, released after it rather
    // than ahead of it. Left in place, semver would read it as a prerelease of
    // 7.1.6 and exclude it from every range whose bounds name none — so a series
    // declaring `>=7.0, <7.2` would silently decline the deblobbed 7.1.6 it
    // applies to perfectly well.
    let stripped = stripped.strip_suffix(LIBRE_SUFFIX).unwrap_or(stripped);
    let (core, rest) = split_core(stripped);
    let core = normalize_core(core);
    // Pad a two-component core to three, so `v7.1` parses; a core that is already
    // three parts (or one) is left as it is.
    let padded = if core.split('.').count() == 2 {
        format!("{core}.0")
    } else {
        core
    };
    Version::parse(&format!("{padded}{rest}")).map_err(|source| ConfigError::InvalidVersion {
        value: s.to_string(),
        source,
    })
}

/// How a tag is written, apart from its numbers: the namespace it sits under, the
/// release prefix (`v`, or FFmpeg's `n`), and the Linux-libre `-gnu` marker.
///
/// A repo advertises tags from more than one scheme at once. `linux-stable` contains
/// `v7.1.6` beside `v2.6.11`, and the Linux-libre mirror contains `sources/v7.1.6-gnu`
/// beside upstream's own. An upgrade survey that compared every parseable tag would
/// offer a deblobbed tree to a build that pinned an ordinary one, or the reverse.
///
/// Comparing only tags written like the pin keeps the candidate set to the release line
/// the pin actually came from. No per-axis table of patterns is needed, because the pin
/// states its own scheme.
///
/// The component *count* is deliberately not part of the shape. Upstream drops the
/// patch component on a `.0` release (`v7.2`, then `v7.2.1`), and u-boot publishes
/// the occasional `vYYYY.MM.NN` point release. Requiring the same count would hide
/// exactly the upgrade being looked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagShape {
    /// Everything before the last `/`, if the tag is namespaced (`sources` in
    /// `sources/v7.1.6-gnu`).
    namespace: Option<String>,
    /// The release prefix in front of the version, if any. FFmpeg's `n8.1.3` and a
    /// bare `8.1.3` are different schemes from `v8.1.3`.
    prefix: Option<char>,
    /// Whether the tag contains the Linux-libre `-gnu` marker.
    libre: bool,
}

impl TagShape {
    /// The shape of `tag`. Total — every string has one, including a branch name,
    /// which simply has no namespace, no release prefix, and no `-gnu`.
    ///
    /// ```
    /// use boot2deb_core::version::TagShape;
    /// let stable = TagShape::of("v7.1.6");
    /// assert!(stable.matches("v7.2"));
    /// assert!(!stable.matches("sources/v7.2-gnu"));
    /// ```
    pub fn of(tag: &str) -> TagShape {
        let (namespace, leaf) = match tag.rsplit_once('/') {
            Some((ns, leaf)) => (Some(ns.to_string()), leaf),
            None => (None, tag),
        };
        TagShape {
            namespace,
            prefix: split_prefix(leaf).0,
            libre: leaf.ends_with(LIBRE_SUFFIX),
        }
    }

    /// Whether `tag` is written this way — same namespace, same release prefix, same
    /// `-gnu` marker.
    pub fn matches(&self, tag: &str) -> bool {
        &TagShape::of(tag) == self
    }
}

/// Split a version string at its first prerelease/build delimiter, into the numeric
/// core and the untouched remainder (`""` when there is none).
fn split_core(s: &str) -> (&str, &str) {
    match s.find(['-', '+']) {
        Some(i) => s.split_at(i),
        None => (s, ""),
    }
}

/// Strip leading zeros from each numeric component of a version core.
///
/// u-boot releases as `vYYYY.MM` with a zero-padded month (`v2026.04`), which semver
/// rejects outright — "invalid leading zero in minor version number" — so without
/// this the u-boot axis could be range-matched only by writing its versions in a
/// spelling that appears on no tag. Non-numeric components (a `*` or `x` wildcard in
/// a requirement) are left alone, and an all-zero component collapses to a single
/// `0` rather than to nothing.
fn normalize_core(core: &str) -> String {
    core.split('.')
        .map(|c| {
            if c.is_empty() || !c.bytes().all(|b| b.is_ascii_digit()) {
                return c;
            }
            let trimmed = c.trim_start_matches('0');
            if trimmed.is_empty() {
                "0"
            } else {
                trimmed
            }
        })
        .collect::<Vec<_>>()
        .join(".")
}

/// Write a raw upstream version as a Debian upstream version. Alphanumerics and
/// `. + ~ -` are kept, and anything else becomes `+`, since an underscore is **not**
/// legal in a Debian version. A result that would not start with a digit, which Debian
/// requires, gets a leading `0`. That covers the empty input too.
///
/// Callers strip their own release prefix first (FFmpeg's `n`, u-boot's `v`). Every
/// package boot2deb versions itself reads its upstream version through here, so the
/// rule for a legal version is stated once.
///
/// ```
/// use boot2deb_core::version::sanitize_deb_version;
/// assert_eq!(sanitize_deb_version("2026.10+rkbin1.56"), "2026.10+rkbin1.56");
/// assert_eq!(sanitize_deb_version("v4l2_request"), "0v4l2+request");
/// assert_eq!(sanitize_deb_version(""), "0");
/// ```
pub fn sanitize_deb_version(raw: &str) -> String {
    let mut out: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '~' | '-') {
                c
            } else {
                '+'
            }
        })
        .collect();
    if !out.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        out.insert(0, '0');
    }
    out
}

/// The version a release ref states, written so that a Debian version orders it.
/// `None` for a ref that states none, which is a branch name or a full commit.
///
/// It is the last path component without its release prefix, with each `-` written `~`,
/// so a prerelease sorts before its release.
///
/// ```
/// use boot2deb_core::version::release_version;
/// assert_eq!(release_version("n9.1").as_deref(), Some("9.1"));
/// assert_eq!(release_version("v12.4-rc1").as_deref(), Some("12.4~rc1"));
/// assert_eq!(release_version("main"), None);
/// ```
pub fn release_version(reference: &str) -> Option<String> {
    if crate::sources::is_full_sha(reference) {
        return None;
    }
    let leaf = reference.rsplit('/').next().unwrap_or(reference);
    let version = ref_version(leaf);
    version
        .starts_with(|c: char| c.is_ascii_digit())
        .then(|| sanitize_deb_version(&version))
}

/// A ref as the version part of a Debian version: without a release prefix, and with
/// each `-` written `~`, so a prerelease (`v2026.10-rc1`, `v2.16-rc0`) sorts before its
/// release. A branch name is kept whole.
pub(crate) fn ref_version(reference: &str) -> String {
    split_prefix(reference).1.replace('-', "~")
}

/// A file name split around the version it states: `rk3588_bl31_v1.51.elf` is
/// `rk3588_bl31_v`, `1.51` and `.elf`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileVersion<'a> {
    /// The text before the version, its `v` included.
    pub prefix: &'a str,
    /// The version as written.
    pub text: &'a str,
    /// The version's numbers, for ordering.
    pub parts: Vec<u64>,
    /// The text after the version.
    pub suffix: &'a str,
}

/// The version `name` states, or `None` where it states none.
///
/// It is the last run of dot-separated numbers that follows a `v`, which is how the
/// Rockchip firmware files spell theirs. A dot continues the version only when a digit
/// follows it, so the `.elf` after `1.51` stays in the suffix.
pub(crate) fn file_version(name: &str) -> Option<FileVersion<'_>> {
    name.rmatch_indices('v').find_map(|(i, _)| {
        let (prefix, rest) = name.split_at(i + 1);
        let digits_end = |from: usize| {
            let run = rest[from..].bytes().take_while(u8::is_ascii_digit).count();
            (run > 0).then_some(from + run)
        };
        let mut end = digits_end(0)?;
        while rest[end..].starts_with('.') {
            match digits_end(end + 1) {
                Some(next) => end = next,
                None => break,
            }
        }
        let (text, suffix) = rest.split_at(end);
        let parts = text.split('.').map(|part| part.parse().ok());
        Some(FileVersion {
            prefix,
            text,
            parts: parts.collect::<Option<_>>()?,
            suffix,
        })
    })
}

/// The Debian version of a package built from a git pin at the lock's `revision`.
///
/// A ref that states a release gives `<release>-<revision>`. Any other ref gives
/// `0-<revision>+g<commit12>`, whose commit says which tree the package is from. dpkg
/// compares the revision's number before the commit, so within one release, and across
/// every ref that states none, the packages sort by revision alone.
///
/// ```
/// use boot2deb_core::version::source_deb_version;
/// let commit = "0123456789abcdef0123456789abcdef01234567";
/// assert_eq!(source_deb_version("n9.1", commit, 2), "9.1-2");
/// assert_eq!(source_deb_version("main", commit, 2), "0-2+g0123456789ab");
/// ```
pub fn source_deb_version(reference: &str, commit: &str, revision: u32) -> String {
    match release_version(reference) {
        Some(release) => format!("{release}-{revision}"),
        None => format!("0-{revision}+g{}", crate::hex::short(commit)),
    }
}

/// Apply [`normalize_core`] to every comparator in a comma-separated semver
/// requirement, leaving each comparator's operator prefix intact — so a range may
/// bound u-boot tags in the spelling they actually use (`">=2026.04, <2027.01"`).
///
/// Used by [`crate::series`] when it parses a declared envelope; the version side of
/// the same normalization is [`parse_tag`].
pub(crate) fn normalize_req(range: &str) -> String {
    range
        .split(',')
        .map(|comparator| {
            let trimmed = comparator.trim();
            let rest = trimmed.trim_start_matches(['=', '>', '<', '^', '~']);
            let (op, version) = trimmed.split_at(trimmed.len() - rest.len());
            let version = version.trim_start();
            let (core, suffix) = split_core(split_prefix(version).1);
            format!("{op}{}{suffix}", normalize_core(core))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ref_loses_a_release_prefix_and_nothing_else() {
        assert_eq!(ref_version("v2026.10-rc1"), "2026.10~rc1");
        assert_eq!(ref_version("n9.1"), "9.1");
        assert_eq!(ref_version("vendor-x"), "vendor~x");
    }

    #[test]
    fn a_file_name_states_its_last_version() {
        let split = |name| file_version(name).map(|v| (v.prefix, v.text, v.parts, v.suffix));
        assert_eq!(
            split("rk3588_ddr_lp4_2112MHz_lp5_2400MHz_v1.24.bin"),
            Some((
                "rk3588_ddr_lp4_2112MHz_lp5_2400MHz_v",
                "1.24",
                vec![1, 24],
                ".bin"
            ))
        );
        assert_eq!(
            split("rk3588_v2_ddr_v1.9_eyescan_v.bin"),
            Some(("rk3588_v2_ddr_v", "1.9", vec![1, 9], "_eyescan_v.bin"))
        );
        assert_eq!(split("bl31.elf"), None);
    }

    #[test]
    fn tags_parse_across_every_axis_spelling() {
        // The kernel axis: a `v` prefix, and a `.0` release that states two
        // components rather than three.
        assert_eq!(parse_tag("v7.1.6").unwrap(), Version::new(7, 1, 6));
        assert_eq!(parse_tag("v7.2").unwrap(), Version::new(7, 2, 0));
        // The u-boot axis: `vYYYY.MM` with a zero-padded month, which semver refuses
        // outright until the padding is stripped.
        assert_eq!(parse_tag("v2026.04").unwrap(), Version::new(2026, 4, 0));
        assert_eq!(parse_tag("v2026.04.1").unwrap(), Version::new(2026, 4, 1));
        // Linux-libre: namespaced, and `-gnu` is a variant marker rather than a
        // prerelease — 7.1.6-gnu *is* 7.1.6 with the loaders removed, released after
        // it, so it must not order below 7.1.6.
        assert_eq!(
            parse_tag("sources/v7.1.6-gnu").unwrap(),
            Version::new(7, 1, 6)
        );
        // A real prerelease keeps its suffix, so it orders below the release and a
        // release-only comparison declines it.
        let rc = parse_tag("v7.2-rc1").unwrap();
        assert!(!rc.pre.is_empty());
        assert!(rc < Version::new(7, 2, 0));
        // FFmpeg writes its releases with an `n`, and its development tags have a
        // `-dev` suffix that stays a prerelease.
        assert_eq!(parse_tag("n8.1.3").unwrap(), Version::new(8, 1, 3));
        assert_eq!(parse_tag("n8.1").unwrap(), Version::new(8, 1, 0));
        assert!(!parse_tag("n9.1-dev").unwrap().pre.is_empty());
        // A name that is not a version at all fails, naming the value. A prefix
        // letter not followed by a digit is part of the name, so these stay names.
        assert!(parse_tag("next").is_err());
        assert!(parse_tag("v4l2-request-n8.1").is_err());
        let err = parse_tag("mainline-cma-fix").unwrap_err().to_string();
        assert!(err.contains("mainline-cma-fix"), "{err}");
    }

    #[test]
    fn a_shape_admits_its_own_scheme_and_no_other() {
        // The failure this prevents is a survey offering a deblobbed tree to a build
        // that pinned an ordinary kernel: both schemes live in the same repo, both
        // parse, and their versions interleave.
        let stable = TagShape::of("v7.1.6");
        assert!(stable.matches("v7.1.9"));
        // The component count is not part of the shape — a `.0` release states two,
        // and requiring three would hide the very upgrade being looked for.
        assert!(stable.matches("v7.2"));
        assert!(!stable.matches("sources/v7.2-gnu"));
        assert!(!stable.matches("7.1.9"), "the `v` prefix is part of it");

        let libre = TagShape::of("sources/v7.1.6-gnu");
        assert!(libre.matches("sources/v7.1.9-gnu"));
        assert!(!libre.matches("v7.1.9"));
        assert!(!libre.matches("sources/v7.1.9"), "the marker is part of it");

        // FFmpeg's `n` is its own scheme: neither a `v` tag nor a bare version is a
        // candidate for an `n` pin.
        let ffmpeg = TagShape::of("n8.1.3");
        assert!(ffmpeg.matches("n8.1.4"));
        assert!(ffmpeg.matches("n9.0"));
        assert!(!ffmpeg.matches("v8.1.4"));
        assert!(!ffmpeg.matches("8.1.4"));

        // Total: a branch name has a shape too, and it matches other bare names.
        let branch = TagShape::of("master");
        assert!(branch.matches("develop"));
        assert!(!branch.matches("v1.0"));
    }

    #[test]
    fn requirement_normalization_leaves_operators_alone() {
        // A range may be authored in the spelling its tags use; only the numeric
        // core is rewritten, so the comparator survives intact.
        assert_eq!(normalize_req(">=2026.04, <2027.01"), ">=2026.4, <2027.1");
        assert_eq!(normalize_req(">=7.0, <7.2"), ">=7.0, <7.2");
        assert_eq!(normalize_req("=v7.1"), "=7.1");
        assert_eq!(normalize_req(">=n8.1"), ">=8.1");
    }
}
