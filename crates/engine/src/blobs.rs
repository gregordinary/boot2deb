//! Firmware blob hashing and verification.
//!
//! Blobs are read through a `(filename, sha256)` key: rkbin's ATF/BL31 ELF, DDR TPL and
//! OP-TEE BL32, and a Raspberry Pi's GPU firmware. `boot2deb update` records each as a
//! lock pin `"<filename>@sha256:<hex>"` ([`pin`]) from the bytes
//! [`blobrepo`](crate::blobrepo) fetched. The u-boot build [`verify`]s the file it
//! reads, fetched or from `--blobs-dir`, against that pin before consuming it. The
//! rootfs stage does the same for the GPU firmware. A swapped or corrupted blob is
//! therefore a typed error rather than a silently different bootloader.
//!
//! Hashing is pure-Rust (`sha2`). The pure helper ([`sha256_hex`]) is
//! unit-tested without I/O.

use crate::error::EngineError;
use boot2deb_core::hex;
use boot2deb_core::lock::split_blob_pin;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// Lowercase-hex sha256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(&Sha256::digest(bytes))
}

/// The byte length and lowercase-hex sha256 of the file at `path`, streamed through the
/// hash so a multi-gigabyte image is never held whole.
///
/// # Errors
///
/// [`EngineError::Io`] when the file cannot be read.
pub fn sha256_file(path: &Path) -> Result<(u64, String), EngineError> {
    let mut file = std::fs::File::open(path).map_err(|s| EngineError::io(path, s))?;
    let mut hasher = Sha256Writer::default();
    let len = std::io::copy(&mut file, &mut hasher).map_err(|s| EngineError::io(path, s))?;
    Ok((len, hasher.hex()))
}

/// A SHA-256 hash a stream is written into, for the reads that hash as they go
/// (`std::io::copy`, a filesystem reader's `read_data_to`) rather than holding the bytes
/// whole. The hash type itself takes no `io::Write`.
#[derive(Default)]
pub(crate) struct Sha256Writer(Sha256);

impl Sha256Writer {
    /// Lowercase hex of the digest of everything written.
    pub(crate) fn hex(self) -> String {
        hex::encode(&self.0.finalize())
    }
}

impl std::io::Write for Sha256Writer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Format a lock pin for a blob: `"<filename>@sha256:<hex>"`.
pub fn pin(filename: &str, bytes: &[u8]) -> String {
    format!("{filename}@sha256:{}", sha256_hex(bytes))
}

/// Verify the blob that `expected_pin` identifies inside `dir` against its recorded
/// hash, returning the blob's path on success.
///
/// The filename comes from the pin itself, so this checks exactly the file the
/// lock pins. A malformed pin is [`EngineError::BlobPinMalformed`]. A hash
/// mismatch is [`EngineError::BlobMismatch`].
pub fn verify(dir: &Path, expected_pin: &str) -> Result<PathBuf, EngineError> {
    let (filename, _) = read_verified(dir, expected_pin)?;
    Ok(dir.join(filename))
}

/// Verify the pinned blob and copy the **verified bytes** into `stage_dir`,
/// returning the staged path. The consumer reads the staged copy, so the bytes it
/// uses are exactly the ones that were hashed. That closes the verify-then-read
/// TOCTOU where the source file could be swapped between the hash check and `make`
/// re-reading it.
pub fn verify_to(dir: &Path, expected_pin: &str, stage_dir: &Path) -> Result<PathBuf, EngineError> {
    let (filename, bytes) = read_verified(dir, expected_pin)?;
    std::fs::create_dir_all(stage_dir).map_err(|source| EngineError::io(stage_dir, source))?;
    let dest = stage_dir.join(filename);
    std::fs::write(&dest, &bytes).map_err(|source| EngineError::io(&dest, source))?;
    Ok(dest)
}

/// Read the pinned blob, verify its sha256, and return `(filename, verified
/// bytes)`. Shared by [`verify`] and [`verify_to`].
fn read_verified<'a>(dir: &Path, expected_pin: &'a str) -> Result<(&'a str, Vec<u8>), EngineError> {
    let (filename, expected_hex) =
        split_blob_pin(expected_pin).ok_or_else(|| EngineError::BlobPinMalformed {
            pin: expected_pin.to_string(),
        })?;
    let path = dir.join(filename);
    let bytes = std::fs::read(&path).map_err(|source| EngineError::io(&path, source))?;
    let actual = sha256_hex(&bytes);
    if actual == expected_hex {
        Ok((filename, bytes))
    } else {
        Err(EngineError::BlobMismatch {
            filename: filename.to_string(),
            expected: expected_hex.to_string(),
            actual,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_known_vector() {
        // sha256("") — a fixed vector, no I/O.
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn pin_formats_filename_and_hash() {
        assert_eq!(
            pin("blob.bin", b""),
            "blob.bin@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn verify_accepts_matching_and_rejects_swapped() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("blob.bin"), b"payload").unwrap();
        let good = pin("blob.bin", b"payload");
        assert_eq!(
            verify(tmp.path(), &good).unwrap(),
            tmp.path().join("blob.bin")
        );

        let bad = pin("blob.bin", b"different");
        assert!(matches!(
            verify(tmp.path(), &bad),
            Err(EngineError::BlobMismatch { .. })
        ));
    }

    #[test]
    fn verify_to_stages_the_verified_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("blob.bin"), b"payload").unwrap();
        let stage = tmp.path().join("stage");
        let good = pin("blob.bin", b"payload");
        let staged = verify_to(tmp.path(), &good, &stage).unwrap();
        // The staged copy exists, has the verified bytes, and lives in stage_dir.
        assert_eq!(staged, stage.join("blob.bin"));
        assert_eq!(std::fs::read(&staged).unwrap(), b"payload");
        // A mismatch stages nothing.
        let bad = pin("blob.bin", b"different");
        assert!(matches!(
            verify_to(tmp.path(), &bad, &stage),
            Err(EngineError::BlobMismatch { .. })
        ));
    }

    #[test]
    fn verify_rejects_malformed_pin() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(matches!(
            verify(tmp.path(), "garbage"),
            Err(EngineError::BlobPinMalformed { .. })
        ));
    }
}
