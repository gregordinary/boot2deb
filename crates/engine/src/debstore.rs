//! Content-addressed `.deb` store — a small on-disk cache keyed by
//! sha256, holding the pre-built `extra_debs` a layer or feature pulls from outside
//! the Debian mirror.
//!
//! `update` fills the store (fetch, verify, put) so a later `build` is offline. A
//! build materializes from it, re-fetching only to fill a miss ([`crate::extradebs`]).
//!
//! Content addressing makes the store self-verifying. A file at `<sha256>.deb` is
//! written only after its bytes hash to that name, and [`DebStore::lookup`] hashes it
//! again on every hit. An entry that changed on disk is therefore reported as
//! [damaged](Entry::Damaged) and never used. Two layers pulling identical bytes share one
//! entry.
//!
//! The store is durable. It is a build-host cache outside the per-recipe work dir.
//! Cleaning one leaves it, and the build "no longer depends on [the source] staying
//! put". `clean --all-caches` is what removes it.

use crate::blobs::{sha256_file, sha256_hex};
use crate::error::EngineError;
use std::path::{Path, PathBuf};

/// A content-addressed store of `.deb` files under one directory, each named
/// `<sha256>.deb`.
pub struct DebStore {
    dir: PathBuf,
}

/// What the store has under one digest.
#[derive(Debug, PartialEq, Eq)]
pub enum Entry {
    /// A file whose bytes hash to the digest.
    Verified(PathBuf),
    /// A file under the digest's name that cannot be read or hashes to another value.
    /// [`DebStore::put_bytes`] replaces it.
    Damaged,
    /// No file.
    Absent,
}

impl DebStore {
    /// Open the store rooted at `dir`, creating it if needed. Opportunistically sweeps
    /// the stale `.partial` temps a hard-killed `put_bytes` leaves behind.
    pub fn open(dir: &Path) -> Result<DebStore, EngineError> {
        std::fs::create_dir_all(dir).map_err(|s| EngineError::io(dir, s))?;
        crate::gc::sweep_stale_temps(dir);
        Ok(DebStore {
            dir: dir.to_path_buf(),
        })
    }

    /// The path a deb with hash `sha256` occupies, whether or not it is present.
    pub fn path_for(&self, sha256: &str) -> PathBuf {
        self.dir.join(format!("{sha256}.deb"))
    }

    /// What the store has for hash `sha256`, established by reading the whole file.
    ///
    /// The name alone proves nothing after the write: a failing disk or another program
    /// can change the bytes under it. The caller therefore obtains anything but a
    /// [`Verified`](Entry::Verified) entry again.
    pub fn lookup(&self, sha256: &str) -> Entry {
        let path = self.path_for(sha256);
        if !path.exists() {
            return Entry::Absent;
        }
        match sha256_file(&path) {
            Ok((_, actual)) if actual == sha256 => Entry::Verified(path),
            _ => Entry::Damaged,
        }
    }

    /// Store `bytes` after verifying they hash to `expected_sha256`, returning the
    /// stored path. A hash mismatch is [`EngineError::ExtraDebHashMismatch`] and
    /// stores nothing (`locator` labels the source in the error). The write is
    /// atomic, a uniquely-named temp renamed into place. An interrupted put therefore
    /// never leaves a truncated `<sha256>.deb` that a later build would trust.
    pub fn put_bytes(
        &self,
        bytes: &[u8],
        expected_sha256: &str,
        locator: &str,
    ) -> Result<PathBuf, EngineError> {
        let actual = sha256_hex(bytes);
        if actual != expected_sha256 {
            return Err(EngineError::ExtraDebHashMismatch {
                locator: locator.to_string(),
                expected: expected_sha256.to_string(),
                actual,
            });
        }
        let dest = self.path_for(expected_sha256);
        crate::publish::write(&dest, bytes)?;
        Ok(dest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_verifies_and_stores_by_hash() {
        let tmp = tempfile::tempdir().unwrap();
        let store = DebStore::open(tmp.path()).unwrap();
        let bytes = b"deb-bytes";
        let sha = sha256_hex(bytes);

        assert_eq!(store.lookup(&sha), Entry::Absent);
        let path = store.put_bytes(bytes, &sha, "vendor/x.deb").unwrap();
        assert_eq!(path, store.path_for(&sha));
        assert_eq!(store.lookup(&sha), Entry::Verified(path.clone()));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);

        // A second put of the same content is idempotent (same path, same bytes).
        let again = store.put_bytes(bytes, &sha, "vendor/x.deb").unwrap();
        assert_eq!(again, path);
    }

    #[test]
    fn an_entry_whose_bytes_changed_is_damaged_until_it_is_stored_again() {
        let tmp = tempfile::tempdir().unwrap();
        let store = DebStore::open(tmp.path()).unwrap();
        let sha = sha256_hex(b"deb-bytes");
        let path = store.put_bytes(b"deb-bytes", &sha, "vendor/x.deb").unwrap();
        std::fs::write(&path, b"TAMPERED").unwrap();
        assert_eq!(store.lookup(&sha), Entry::Damaged);
        store.put_bytes(b"deb-bytes", &sha, "vendor/x.deb").unwrap();
        assert_eq!(store.lookup(&sha), Entry::Verified(path));
    }

    #[test]
    fn put_rejects_hash_mismatch_and_leaves_no_files() {
        let tmp = tempfile::tempdir().unwrap();
        let store = DebStore::open(tmp.path()).unwrap();
        // Pin one hash but hand it different bytes.
        let pinned = sha256_hex(b"the-pinned-deb");
        let err = store
            .put_bytes(b"tampered-bytes", &pinned, "https://vendor/x.deb")
            .unwrap_err();
        assert!(matches!(err, EngineError::ExtraDebHashMismatch { .. }));
        assert_eq!(store.lookup(&pinned), Entry::Absent);
        // No stored file and no leftover temp.
        let entries: Vec<_> = std::fs::read_dir(tmp.path()).unwrap().flatten().collect();
        assert!(
            entries.is_empty(),
            "mismatch left files behind: {entries:?}"
        );
    }
}
