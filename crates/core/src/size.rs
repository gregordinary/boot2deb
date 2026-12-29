//! Human-authored sizes and offsets (`32KiB`, `8MiB`, `2G`), read to exact byte counts.
//!
//! A [`Size`] is a raw-gap offset or a partition size, and an [`ImageSize`] is what a
//! build asks of its whole disk. Each is parsed where the config is read, so a malformed
//! one is an error in the file that contains it. Each keeps the string its author wrote,
//! which is the form a resolved build, a lock and a message show.
//!
//! Units are binary (powers of 1024), matching the authored values and the builder's
//! `m = 1024²` / `g = 1024³` convention. `K`/`KB`/`KiB` are all 1024, and so on up
//! through `T`. Parsing is case-insensitive and tolerates whitespace around the
//! number and unit. It is pure and deterministic.

use crate::error::ConfigError;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// One mebibyte, the unit partitions are aligned to.
const MIB: u64 = 1 << 20;

/// A size or a disk offset: the bytes, and the string they were written as.
///
/// Reads from and writes to that string. It accepts a bare integer (bytes), or an integer
/// with a binary unit suffix:
///
/// - `K`/`KB`/`KiB` (×1024).
/// - `M`/`MB`/`MiB` (×1024²).
/// - `G`/`GB`/`GiB` (×1024³).
/// - `T`/`TB`/`TiB` (×1024⁴).
///
/// The suffix is case-insensitive, with optional whitespace around it. A malformed
/// string, a missing or unknown unit, or a value that overflows [`u64`] is a
/// [`ConfigError::InvalidSize`].
///
/// Two sizes are equal when their strings are. `2G` and `2GiB` are the same number of
/// bytes, and a build records which of them its config says.
///
/// ```
/// use boot2deb_core::size::Size;
/// let offset: Size = "32KiB".parse().unwrap();
/// assert_eq!(offset.bytes(), 32 * 1024);
/// assert_eq!(offset.to_string(), "32KiB");
/// assert_eq!("512".parse::<Size>().unwrap().bytes(), 512);
/// assert!("8 parsecs".parse::<Size>().is_err());
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Size {
    text: String,
    bytes: u64,
}

impl Size {
    /// The size of `bytes`, written in the largest binary unit that divides it
    /// **exactly**.
    ///
    /// For a value resolution *derives*, such as the depthcharge rootfs offset. It then
    /// reads like the authored offsets beside it. A value no unit divides is written in
    /// bytes and never rounded, since a rounded offset is the wrong offset.
    ///
    /// ```
    /// use boot2deb_core::size::Size;
    /// assert_eq!(Size::from_bytes(76 * 1024 * 1024).as_str(), "76MiB");
    /// assert_eq!(Size::from_bytes(1536).as_str(), "1536"); // 1.5KiB is not exact
    /// ```
    pub fn from_bytes(bytes: u64) -> Size {
        Size {
            text: format_size(bytes),
            bytes,
        }
    }

    /// The number of bytes.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// The string the size was written as.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Whether this is a non-zero whole number of MiB, which a partition's size has to
    /// be for the partition behind it to stay aligned.
    pub fn is_whole_mib(&self) -> bool {
        self.bytes != 0 && self.bytes.is_multiple_of(MIB)
    }
}

/// Implements the string half of a size type, whose `FromStr` is its parser.
macro_rules! written_as_text {
    ($($ty:ty),+) => {$(
        impl TryFrom<String> for $ty {
            type Error = ConfigError;
            fn try_from(text: String) -> Result<Self, ConfigError> {
                text.parse()
            }
        }
        impl From<$ty> for String {
            fn from(size: $ty) -> String {
                size.text
            }
        }
        impl PartialEq<&str> for $ty {
            fn eq(&self, text: &&str) -> bool {
                self.text == *text
            }
        }
        impl fmt::Display for $ty {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.pad(&self.text)
            }
        }
    )+};
}
written_as_text!(Size, ImageSize);

impl FromStr for Size {
    type Err = ConfigError;

    fn from_str(text: &str) -> Result<Size, ConfigError> {
        Ok(Size {
            text: text.to_string(),
            bytes: parse_size(text)?,
        })
    }
}

/// Parse a size / offset string to a byte count, in the grammar [`Size`] documents.
fn parse_size(input: &str) -> Result<u64, ConfigError> {
    let s = input.trim();
    // Split the leading run of ASCII digits from the (optional) unit suffix.
    let digits_end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (num, unit) = s.split_at(digits_end);
    // An empty digit run fails to parse — the same InvalidSize as a bad number.
    let value: u64 = num.parse().map_err(|_| invalid(input))?;
    let multiplier = unit_multiplier(unit.trim()).ok_or_else(|| invalid(input))?;
    value.checked_mul(multiplier).ok_or_else(|| invalid(input))
}

/// Render a byte count in the largest binary unit that divides it exactly.
fn format_size(bytes: u64) -> String {
    const K: u64 = 1024;
    for (unit, mult) in [
        ("TiB", K * K * K * K),
        ("GiB", K * K * K),
        ("MiB", K * K),
        ("KiB", K),
    ] {
        if bytes >= mult && bytes.is_multiple_of(mult) {
            return format!("{}{unit}", bytes / mult);
        }
    }
    bytes.to_string()
}

/// An authored `image_size`: what the disk is asked to be, and the string that says it.
///
/// The grammar is a plain size, as a [`Size`] is written, or `fit+<slack>`. The slack is a
/// share (`fit+20%`, `fit+1.5%`) or a byte count (`fit+512M`).
///
/// A bare `fit` is refused. The smallest filesystem holding a rootfs is one with
/// nothing left in it, which boots into a full disk. The room to leave is therefore
/// stated rather than defaulted. `fit+0%` is accepted — an explicit zero is a
/// decision, an unstated one is an omission. A stated size of zero is refused, since no
/// disk has it.
///
/// This validates the *form* only. Whether a share or a byte slack is within the
/// limits the search will accept is checked where the search lives. That check happens
/// together with the rest of the image geometry.
///
/// ```
/// use boot2deb_core::size::{DiskSize, ImageSize, Slack};
/// let disk = |text: &str| text.parse::<ImageSize>().map(|size| size.disk());
/// assert_eq!(disk("4G").unwrap(), DiskSize::Fixed(4 << 30));
/// assert_eq!(disk("fit+20%").unwrap(), DiskSize::Fit(Slack::Share(2000)));
/// assert_eq!(disk("fit+512M").unwrap(), DiskSize::Fit(Slack::Bytes(512 << 20)));
/// assert!(disk("fit").is_err());
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ImageSize {
    text: String,
    disk: DiskSize,
}

impl ImageSize {
    /// What the size asks for.
    pub fn disk(&self) -> DiskSize {
        self.disk
    }

    /// The string the size was written as.
    pub fn as_str(&self) -> &str {
        &self.text
    }
}

impl FromStr for ImageSize {
    type Err = ConfigError;

    fn from_str(text: &str) -> Result<ImageSize, ConfigError> {
        match parse_disk_size(text)? {
            DiskSize::Fixed(0) => Err(invalid(text)),
            disk => Ok(ImageSize {
                text: text.to_string(),
                disk,
            }),
        }
    }
}

/// What an [`ImageSize`] asks for: a stated whole-disk size, or one to be measured from
/// the rootfs itself.
///
/// The two run the image node in opposite orders. A stated size lays out the disk first
/// and formats the rootfs into the partition that leaves. A fitted one formats first,
/// searching for the smallest filesystem that fits the rootfs with the stated room to
/// spare. It then lays out the disk around the answer.
///
/// Only the grammar is decided here. What a fit costs and what limits it are the
/// formatter's, and the image node applies them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskSize {
    /// An authored whole-disk size in bytes (`4G`).
    Fixed(u64),
    /// Size the image to its contents, leaving this much of the rootfs free (`fit+20%`).
    Fit(Slack),
}

/// How much of a fitted rootfs must remain free once the source is in it.
///
/// A restatement of the formatter's own slack in terms this crate can hold, which the
/// image node translates. The *grammar* is config's business, and this crate is where
/// an authored string is validated. The search that consumes it is not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slack {
    /// At least this many bytes free.
    Bytes(u64),
    /// At least this share of the filesystem free, in hundredths of one percent:
    /// `2000` for a fifth, `150` for 1.5%.
    Share(u16),
}

/// Parse an authored `image_size`, in the grammar [`ImageSize`] documents.
fn parse_disk_size(input: &str) -> Result<DiskSize, ConfigError> {
    let spec = input.trim();
    let Some(slack) = spec.strip_prefix("fit") else {
        // Not a measured size, so it is a stated one — and a malformed stated size is
        // reported as itself, since naming the `fit` forms would only misdirect an author
        // who typed `2GB!`.
        return parse_size(spec).map(DiskSize::Fixed);
    };
    let slack = slack
        .strip_prefix('+')
        .ok_or_else(|| invalid_image(input))?;
    match slack.strip_suffix('%') {
        Some(share) => Ok(DiskSize::Fit(Slack::Share(parse_hundredths(share, input)?))),
        None => Ok(DiskSize::Fit(Slack::Bytes(
            parse_size(slack).map_err(|_| invalid_image(input))?,
        ))),
    }
}

/// Parse a percentage into hundredths of one percent — the unit the formatter's share
/// slack takes: `20` → `2000`, `1.5` → `150`, `0.01` → `1`.
///
/// Two fraction digits, because that is the unit's whole resolution. A third is refused
/// rather than rounded away: a size grammar that quietly discards part of what it was
/// given is worse than one that says it cannot represent it.
fn parse_hundredths(share: &str, input: &str) -> Result<u16, ConfigError> {
    let (whole, frac) = match share.split_once('.') {
        Some((whole, frac)) if frac.len() <= 2 => (whole, frac),
        Some(_) => return Err(invalid_image(input)),
        None => (share, ""),
    };
    if whole.is_empty() && frac.is_empty() {
        return Err(invalid_image(input));
    }
    let digits = |s: &str| s.chars().all(|c| c.is_ascii_digit());
    if !digits(whole) || !digits(frac) {
        return Err(invalid_image(input));
    }
    let whole: u32 = if whole.is_empty() {
        0
    } else {
        whole.parse().map_err(|_| invalid_image(input))?
    };
    // Right-pad so `.5` is five tenths rather than five hundredths.
    let frac: u32 = format!("{frac:0<2}")
        .parse()
        .map_err(|_| invalid_image(input))?;
    whole
        .checked_mul(100)
        .and_then(|w| w.checked_add(frac))
        .and_then(|h| u16::try_from(h).ok())
        .ok_or_else(|| invalid_image(input))
}

/// Byte multiplier for a trimmed unit suffix; `None` for an unrecognized unit.
/// An empty suffix (or `b`) means raw bytes (×1).
fn unit_multiplier(unit: &str) -> Option<u64> {
    const K: u64 = 1024;
    Some(match unit.to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => K,
        "m" | "mb" | "mib" => K * K,
        "g" | "gb" | "gib" => K * K * K,
        "t" | "tb" | "tib" => K * K * K * K,
        _ => return None,
    })
}

/// Build the [`ConfigError::InvalidSize`] for `input`, echoing the original
/// string so the message points at what the author wrote.
fn invalid(input: &str) -> ConfigError {
    ConfigError::InvalidSize {
        value: input.to_string(),
    }
}

/// Build the [`ConfigError::InvalidImageSize`] for `input`, likewise — the variant that
/// shows the measured forms, for the one field that accepts them.
fn invalid_image(input: &str) -> ConfigError {
    ConfigError::InvalidImageSize {
        value: input.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_binary_units_case_insensitively() {
        assert_eq!(parse_size("32KiB").unwrap(), 32 * 1024);
        assert_eq!(parse_size("8MiB").unwrap(), 8 * 1024 * 1024);
        assert_eq!(parse_size("16MiB").unwrap(), 16 * 1024 * 1024);
        // The IEC and short forms agree, and case does not matter.
        assert_eq!(parse_size("2G").unwrap(), 2 * 1024 * 1024 * 1024);
        assert_eq!(parse_size("2g").unwrap(), parse_size("2G").unwrap());
        assert_eq!(parse_size("2GiB").unwrap(), parse_size("2G").unwrap());
        assert_eq!(parse_size("1tb").unwrap(), 1024u64.pow(4));
    }

    #[test]
    fn bare_number_is_bytes_and_whitespace_tolerated() {
        assert_eq!(parse_size("512").unwrap(), 512);
        assert_eq!(parse_size("  4096  ").unwrap(), 4096);
        assert_eq!(parse_size("16 MiB").unwrap(), 16 * 1024 * 1024);
        assert_eq!(parse_size("0").unwrap(), 0);
    }

    #[test]
    fn rejects_malformed_and_overflow() {
        assert!(parse_size("").is_err());
        assert!(parse_size("abc").is_err());
        assert!(parse_size("12qb").is_err()); // unknown unit
        assert!(parse_size("MiB").is_err()); // no number

        // Parses as a number but overflows u64 on the unit multiply.
        assert!(parse_size("17000000000000G").is_err());
    }

    /// The `image_size` grammar in both directions. The share form is the one with
    /// arithmetic in it: the unit is hundredths of one percent, so a decimal point has to
    /// land in the right column or a recipe asking for a fifth gets a five-hundredth.
    #[test]
    fn an_image_size_is_a_stated_size_or_a_fit_with_slack() {
        assert_eq!(parse_disk_size("4G").unwrap(), DiskSize::Fixed(4 << 30));
        assert_eq!(parse_disk_size("512").unwrap(), DiskSize::Fixed(512));
        assert_eq!(
            parse_disk_size("fit+20%").unwrap(),
            DiskSize::Fit(Slack::Share(2000))
        );
        assert_eq!(
            parse_disk_size("fit+1.5%").unwrap(),
            DiskSize::Fit(Slack::Share(150))
        );
        assert_eq!(
            parse_disk_size("fit+0.01%").unwrap(),
            DiskSize::Fit(Slack::Share(1))
        );
        // An explicit zero is a decision and is honored; an unstated one is not.
        assert_eq!(
            parse_disk_size("fit+0%").unwrap(),
            DiskSize::Fit(Slack::Share(0))
        );
        assert_eq!(
            parse_disk_size("fit+512M").unwrap(),
            DiskSize::Fit(Slack::Bytes(512 << 20))
        );

        // A bare `fit` sets no slack, which would build an image with nothing free.
        assert!(parse_disk_size("fit").is_err());
        // A third fraction digit is refused rather than rounded away.
        assert!(parse_disk_size("fit+1.234%").is_err());
        for bad in [
            "fit+", "fit+%", "fit+x%", "fit+.%", "fit-20%", "fit20%", "fitful",
        ] {
            assert!(parse_disk_size(bad).is_err(), "{bad} must be refused");
        }

        // A share past what any search accepts still *parses*: the magnitude limits are
        // the image node's, and refusing them here would put half a rule in each crate.
        assert_eq!(
            parse_disk_size("fit+95%").unwrap(),
            DiskSize::Fit(Slack::Share(9500))
        );
    }

    #[test]
    fn format_size_picks_the_largest_exact_unit_and_round_trips() {
        assert_eq!(format_size(44 * 1024 * 1024), "44MiB");
        assert_eq!(format_size(76 * 1024 * 1024), "76MiB");
        assert_eq!(format_size(32 * 1024), "32KiB");
        assert_eq!(format_size(1024u64.pow(4)), "1TiB");
        // Inexact values stay bytes: these are offsets, and a rounded offset is a
        // different offset.
        assert_eq!(format_size(1536), "1536");
        assert_eq!(format_size(1), "1");
        assert_eq!(format_size(0), "0");
        for v in [0, 1, 512, 1536, 12 * 1024 * 1024, 76 * 1024 * 1024] {
            assert_eq!(parse_size(&format_size(v)).unwrap(), v);
        }
    }

    /// A size reads and writes as the string its author chose, whatever its unit, and a
    /// disk of no bytes is refused with the malformed ones.
    #[test]
    fn a_size_keeps_the_string_it_was_written_as() {
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        struct Doc {
            offset: Size,
            image: ImageSize,
        }
        let text = r#"{"offset":"8 MiB","image":"fit+1.5%"}"#;
        let doc: Doc = serde_json::from_str(text).unwrap();
        assert_eq!(doc.offset.bytes(), 8 * MIB);
        assert_eq!(doc.image.disk(), DiskSize::Fit(Slack::Share(150)));
        assert_eq!(serde_json::to_string(&doc).unwrap(), text);

        let bad = r#"{"offset":"8 parsecs","image":"4G"}"#;
        let error = serde_json::from_str::<Doc>(bad).unwrap_err().to_string();
        assert!(error.contains("invalid size '8 parsecs'"), "{error}");
        for size in ["0", "0G", "2GB!"] {
            assert!(size.parse::<ImageSize>().is_err(), "{size}");
        }
    }

    #[test]
    fn whole_mib_is_non_zero_and_exact() {
        let whole = |text: &str| text.parse::<Size>().unwrap().is_whole_mib();
        assert!(whole("1MiB") && whole("1G"));
        assert!(!whole("0") && !whole("1536K") && !whole("512"));
    }
}
