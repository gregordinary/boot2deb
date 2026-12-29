//! The host's wall clock, as the commands stamp it into a record or a file.
//!
//! One policy for every reader: a clock that reads before 1970 is an error that says
//! so. A made-up time in a build record or a credential would be read as a real one.

/// Seconds since the Unix epoch.
///
/// # Errors
///
/// A host clock that is set before the epoch.
pub(crate) fn now_secs() -> Result<u64, String> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs())
        .map_err(|_| "the host clock is set before 1970 — set it, and run this again".into())
}

/// The time now as RFC 3339 UTC, to the second.
///
/// # Errors
///
/// As [`now_secs`].
pub(crate) fn now_rfc3339() -> Result<String, String> {
    now_secs().map(boot2deb_core::datetime::format_rfc3339)
}
