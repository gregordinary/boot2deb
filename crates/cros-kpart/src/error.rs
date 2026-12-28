//! What can be wrong with a slot's attributes, a signed kernel, or a signing key.

use std::fmt;

/// A slot attribute that does not fit its field.
///
/// `priority` and `tries` are 4 bits each. A larger value is refused, because cutting it
/// down could turn it into 0, and a priority of 0 means "never boot".
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AttributeError {
    /// The priority is above 15.
    #[error("priority {0} does not fit its 4-bit field (0-15)")]
    Priority(u8),
    /// The number of tries is above 15.
    #[error("tries {0} does not fit its 4-bit field (0-15)")]
    Tries(u8),
}

/// The part of a signed kernel that a signature covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Region {
    /// The kernel, its command line and its bootloader stub.
    Body,
    /// The header that says where the body loads, with the body's signature inside.
    Preamble,
}

impl fmt::Display for Region {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Region::Body => "body",
            Region::Preamble => "preamble",
        })
    }
}

/// Why a kernel partition or a signing key cannot be read, or a kernel cannot be signed.
///
/// The messages describe the partition as "it", so that a caller can put them after a
/// description of its own.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The partition does not start with [`KEYBLOCK_MAGIC`](crate::KEYBLOCK_MAGIC). An
    /// empty slot reads this way.
    #[error(
        "it does not start with the vboot keyblock magic, so it is not a signed kernel \
         partition"
    )]
    NotSigned,
    /// A structure has a version other than 2, the only one this crate reads.
    #[error("its {structure} is structure version {version}, and only version 2 is read")]
    Version {
        /// The structure, `keyblock` or `preamble`.
        structure: &'static str,
        /// The major version it states.
        version: u32,
    },
    /// The data key's algorithm does not hash with SHA-256.
    #[error("its data key is vboot algorithm {algorithm}, which does not hash with SHA-256")]
    Algorithm {
        /// The vboot algorithm id.
        algorithm: u64,
    },
    /// A field contradicts another field, or the size of the partition.
    #[error("{detail}")]
    Malformed {
        /// What is wrong.
        detail: String,
    },
    /// The keyblock does not match the SHA-512 checksum it contains. It was damaged or
    /// changed after it was made.
    #[error("its keyblock does not match the checksum it contains")]
    KeyblockChecksum,
    /// A signature does not match the bytes it covers. The partition was damaged or
    /// changed after it was signed.
    #[error("its {0} signature does not verify against its own data key")]
    BadSignature(Region),
    /// A new command line contains a NUL, or is longer than
    /// [`MAX_CMDLINE`](crate::MAX_CMDLINE).
    #[error("{detail}")]
    Cmdline {
        /// What is wrong.
        detail: String,
    },
    /// The signing key cannot be read, or cannot sign.
    #[error("{detail}")]
    Key {
        /// What is wrong.
        detail: String,
    },
    /// The signing key is not the one the kernel was signed with, so the firmware would
    /// refuse what it signs.
    #[error("the signing key is not the key the kernel was signed with")]
    WrongKey,
}

/// A [`Malformed`](Error::Malformed) error.
pub(crate) fn malformed(detail: impl Into<String>) -> Error {
    Error::Malformed {
        detail: detail.into(),
    }
}
