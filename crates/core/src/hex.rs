//! Lowercase hex of digest bytes, and the short form of a commit or digest.
//!
//! Pure string functions. Every abbreviated commit or digest in a message, a file name or
//! a table comes from [`short`]. Every digest the tree renders comes from [`encode`].

/// How many characters [`short`] keeps: enough to name one object in any repository or
/// store this tool reads.
pub const SHORT: usize = 12;

/// Lowercase hex of `bytes`.
pub fn encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// The first [`SHORT`] characters of a commit or digest, or all of a shorter one.
///
/// The value can come from a hand-edited lock, so it is cut on a character boundary. A
/// message that reports a malformed value then prints it and does not panic.
pub fn short(hex: &str) -> &str {
    match hex.char_indices().nth(SHORT) {
        Some((end, _)) => &hex[..end],
        None => hex,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_two_lowercase_digits_per_byte() {
        assert_eq!(encode(&[0x00, 0x0f, 0xab]), "000fab");
        assert_eq!(encode(&[]), "");
    }

    #[test]
    fn short_truncates_on_character_boundaries() {
        assert_eq!(short("0123456789abcdef"), "0123456789ab");
        assert_eq!(short("abc"), "abc");
        assert_eq!(short(""), "");
        // Byte 12 falls inside the second character of the pair.
        assert_eq!(short("0123456789aéé"), "0123456789aé");
    }
}
