//! Content-addressed store of downloaded files: a small on-disk cache in which each file is
//! named for its own digest. One contains the pre-built `extra_debs` a layer or feature
//! pulls from outside the Debian mirror, by sha256. Another contains the .NET SDK and NuGet
//! packages, by sha512.
//!
//! `update` fills a store (fetch, verify, put) so a later `build` is offline. A build reads
//! from it, fetching again only to fill a miss.
//!
//! Content addressing makes the store self-verifying. A file gets its name only after its
//! bytes hash to it, and every use hashes it again. A build runs beside the store as the
//! same user, and a disk can fail, so a file's name does not prove its contents. An entry
//! that changed is reported as [damaged](Entry::Damaged) and never used. Two pins naming
//! identical bytes share one entry.
//!
//! The store is durable. It is a build-host cache outside the per-recipe work dir.
//! Cleaning one leaves it, so a build does not depend on the source being there still.
//! `clean --all-caches` is what removes it.

use crate::blobs::{copy_hashed, hash_reader, HashWriter};
use crate::error::EngineError;
use crate::publish;
use sha2::Digest;
use std::fs::File;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};

/// What a store has a file under: the digest its pin gives, and the extension that says
/// what the file is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentKey<'a> {
    /// The file's digest in lowercase hex.
    pub digest: &'a str,
    /// The extension of its name in the store, without a leading dot.
    pub extension: &'a str,
}

/// A content-addressed store of files under one directory, each named
/// `<digest>.<extension>`, where `D` is the hash the digests are of.
pub struct ContentStore<D> {
    dir: PathBuf,
    hash: PhantomData<fn() -> D>,
}

/// What the store has under one key.
#[derive(Debug, PartialEq, Eq)]
pub enum Entry {
    /// A file whose bytes hash to the digest.
    Verified(PathBuf),
    /// A file under the key's name that cannot be read or hashes to another value.
    /// [`ContentStore::put`] replaces it.
    Damaged,
    /// No file.
    Absent,
}

/// The new file a [`ContentStore::put`] is filling, hashed as it is written.
pub type Filling<'a, D> = HashWriter<D, &'a File>;

impl<D: Digest> ContentStore<D> {
    /// Open the store rooted at `dir`, creating it if needed. Opportunistically sweeps
    /// the stale temporaries a hard-killed put leaves behind.
    ///
    /// # Errors
    ///
    /// [`EngineError::Io`] when the directory cannot be created.
    pub fn open(dir: &Path) -> Result<Self, EngineError> {
        std::fs::create_dir_all(dir).map_err(|s| EngineError::io(dir, s))?;
        crate::gc::sweep_stale_temps(dir);
        Ok(ContentStore {
            dir: dir.to_path_buf(),
            hash: PhantomData,
        })
    }

    /// The path the file for `key` occupies, whether or not it is present.
    #[must_use]
    pub fn path_for(&self, key: ContentKey<'_>) -> PathBuf {
        self.dir.join(format!("{}.{}", key.digest, key.extension))
    }

    /// What the store has for `key`, established by reading the whole file.
    #[must_use]
    pub fn lookup(&self, key: ContentKey<'_>) -> Entry {
        let path = self.path_for(key);
        if !path.exists() {
            return Entry::Absent;
        }
        match File::open(&path).and_then(hash_reader::<D>) {
            Ok((_, actual)) if actual == key.digest => Entry::Verified(path),
            _ => Entry::Damaged,
        }
    }

    /// Copy the file for `key` to `dest`, and say whether it was there and whole. The copy
    /// is hashed on its way, so this is [`lookup`](Self::lookup) and a copy in one read.
    /// On `false`, `dest` does not exist.
    ///
    /// # Errors
    ///
    /// [`EngineError::Io`] when `dest` cannot be written.
    pub fn copy_to(&self, key: ContentKey<'_>, dest: &Path) -> Result<bool, EngineError> {
        let Ok(from) = File::open(self.path_for(key)) else {
            return Ok(false);
        };
        let to = File::create(dest).map_err(|s| EngineError::io(dest, s))?;
        match copy_hashed::<D>(from, to) {
            Ok((_, actual)) if actual == key.digest => return Ok(true),
            Ok(_) | Err(crate::blobs::CopyError::Read(_)) => {}
            Err(e) => return Err(e.at(&self.path_for(key), dest)),
        }
        std::fs::remove_file(dest).map_err(|s| EngineError::io(dest, s))?;
        Ok(false)
    }

    /// Store what `fill` writes under `key`, once it hashes to the key's digest, and return
    /// the stored path. Anything else stores nothing and is the error `mismatch` makes of
    /// the digest the bytes do have.
    ///
    /// The file is written beside its name and published whole, so an interrupted put
    /// never leaves a truncated one that a later build would trust.
    ///
    /// # Errors
    ///
    /// What `fill` returns, what `mismatch` makes, or [`EngineError::Io`].
    pub fn put(
        &self,
        key: ContentKey<'_>,
        fill: impl FnOnce(&mut Filling<'_, D>) -> Result<(), EngineError>,
        mismatch: impl FnOnce(String) -> EngineError,
    ) -> Result<PathBuf, EngineError> {
        let dest = self.path_for(key);
        publish::write_with(&dest, |file| {
            let mut out = HashWriter::new(file);
            fill(&mut out)?;
            let (_, (_, actual)) = out.finish();
            if actual == key.digest {
                Ok(())
            } else {
                Err(mismatch(actual))
            }
        })?;
        Ok(dest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blobs::sha256_hex;
    use sha2::{Sha256, Sha512};
    use std::io::Write;

    /// Put `bytes` under `key`, with a mismatch as the error an extra deb gets.
    fn put<D: Digest>(
        store: &ContentStore<D>,
        key: ContentKey<'_>,
        bytes: &[u8],
    ) -> Result<PathBuf, EngineError> {
        store.put(
            key,
            |out| {
                out.write_all(bytes).unwrap();
                Ok(())
            },
            |actual| EngineError::ExtraDebHashMismatch {
                locator: "x".into(),
                expected: key.digest.into(),
                actual,
            },
        )
    }

    fn deb(digest: &str) -> ContentKey<'_> {
        ContentKey {
            digest,
            extension: "deb",
        }
    }

    #[test]
    fn put_verifies_and_stores_by_hash() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ContentStore::<Sha256>::open(tmp.path()).unwrap();
        let sha = sha256_hex(b"deb-bytes");
        assert_eq!(store.lookup(deb(&sha)), Entry::Absent);
        let path = put(&store, deb(&sha), b"deb-bytes").unwrap();
        assert_eq!(path, tmp.path().join(format!("{sha}.deb")));
        assert_eq!(store.lookup(deb(&sha)), Entry::Verified(path.clone()));
        assert_eq!(std::fs::read(&path).unwrap(), b"deb-bytes");
        // A second put of the same content is the same file.
        assert_eq!(put(&store, deb(&sha), b"deb-bytes").unwrap(), path);

        // The digest is of the store's own hash.
        let store = ContentStore::<Sha512>::open(tmp.path()).unwrap();
        assert_eq!(store.lookup(deb(&sha)), Entry::Damaged);
        assert!(put(&store, deb(&sha), b"deb-bytes").is_err());
    }

    /// An entry whose bytes changed is neither found nor copied, until it is stored again.
    #[test]
    fn a_changed_entry_is_damaged_until_it_is_stored_again() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ContentStore::<Sha256>::open(&tmp.path().join("store")).unwrap();
        let copy = tmp.path().join("copy");
        let sha = sha256_hex(b"deb-bytes");
        assert!(!store.copy_to(deb(&sha), &copy).unwrap());

        let path = put(&store, deb(&sha), b"deb-bytes").unwrap();
        std::fs::write(&path, b"TAMPERED").unwrap();
        assert_eq!(store.lookup(deb(&sha)), Entry::Damaged);
        assert!(!store.copy_to(deb(&sha), &copy).unwrap());
        assert!(!copy.exists());

        put(&store, deb(&sha), b"deb-bytes").unwrap();
        assert_eq!(store.lookup(deb(&sha)), Entry::Verified(path));
        assert!(store.copy_to(deb(&sha), &copy).unwrap());
        assert_eq!(std::fs::read(&copy).unwrap(), b"deb-bytes");
    }

    #[test]
    fn a_mismatch_or_a_failed_fill_leaves_no_files() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ContentStore::<Sha256>::open(tmp.path()).unwrap();
        let pinned = sha256_hex(b"the-pinned-deb");
        let err = put(&store, deb(&pinned), b"tampered-bytes").unwrap_err();
        let EngineError::ExtraDebHashMismatch { actual, .. } = err else {
            panic!("{err}");
        };
        assert_eq!(actual, sha256_hex(b"tampered-bytes"));
        let failed = store.put(
            deb(&pinned),
            |out| {
                out.write_all(b"the-pinned").unwrap();
                Err(EngineError::ArtifactMissing {
                    what: "the rest".into(),
                    location: "the wire".into(),
                })
            },
            |_| unreachable!("a failed fill is not a mismatch"),
        );
        assert!(matches!(failed, Err(EngineError::ArtifactMissing { .. })));
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
    }
}
