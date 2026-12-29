//! Hashing files and streams, and the firmware blobs a lock pins by hash.
//!
//! Every digest the engine takes goes through this module. The bytes can be in hand
//! ([`sha256_hex`]), in a file ([`sha256_file`]), in a stream ([`hash_reader`]), or on
//! their way somewhere else ([`HashWriter`]). A writer that hashes what it writes returns
//! the digest with the file, so nothing reads the file again to learn it.
//!
//! Blobs are read through a `(filename, sha256)` key: rkbin's ATF/BL31 ELF, DDR TPL and
//! OP-TEE BL32, and a Raspberry Pi's GPU firmware. `boot2deb update` records each as a
//! lock pin `"<filename>@sha256:<hex>"` ([`pin`]) from the bytes
//! [`blobrepo`](crate::blobrepo) fetched. The u-boot build checks the file it reads,
//! fetched or from `--blobs-dir`, against that pin and builds from the bytes it checked
//! ([`verify_to`]). The rootfs stage does the same for the GPU firmware. A swapped or
//! corrupted blob is therefore a typed error rather than a silently different bootloader.
//!
//! Hashing is pure-Rust (`sha2`). The pure helper ([`sha256_hex`]) is
//! unit-tested without I/O.

use crate::error::EngineError;
use boot2deb_core::hex;
use boot2deb_core::lock::split_blob_pin;
use sha2::{Digest, Sha256};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// How many bytes one step of a copy or a hash moves.
const CHUNK: usize = 1 << 20;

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
    std::fs::File::open(path)
        .and_then(hash_reader::<Sha256>)
        .map_err(|s| EngineError::io(path, s))
}

/// The byte length of everything `reader` yields, and its digest in lowercase hex.
///
/// # Errors
///
/// The reader's own error.
pub fn hash_reader<D: Digest>(reader: impl Read) -> io::Result<(u64, String)> {
    let mut hasher = HashWriter::<D>::new(io::sink());
    for_each_chunk(reader, |chunk| hasher.write_all(chunk)).map_err(CopyError::into_source)?;
    Ok(hasher.finish().1)
}

/// Copy everything `reader` yields into `writer`, returning its byte length and its digest
/// in lowercase hex.
///
/// # Errors
///
/// [`CopyError`], which says whether the read or the write failed.
pub(crate) fn copy_hashed<D: Digest>(
    reader: impl Read,
    writer: impl Write,
) -> Result<(u64, String), CopyError> {
    let mut hasher = HashWriter::<D, _>::new(writer);
    for_each_chunk(reader, |chunk| hasher.write_all(chunk))?;
    Ok(hasher.finish().1)
}

/// A copy that stopped, and which side stopped it. The two are kept apart so that a full
/// disk is reported against the file being written and never against the one being read.
#[derive(Debug)]
pub(crate) enum CopyError {
    /// The source could not be read.
    Read(io::Error),
    /// The destination could not be written.
    Write(io::Error),
}

impl std::fmt::Display for CopyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CopyError::Read(e) => write!(f, "the read failed: {e}"),
            CopyError::Write(e) => write!(f, "the write failed: {e}"),
        }
    }
}

impl CopyError {
    /// The error as the engine reports it, against `src` or `dst`.
    pub(crate) fn at(self, src: &Path, dst: &Path) -> EngineError {
        match self {
            CopyError::Read(e) => EngineError::io(src, e),
            CopyError::Write(e) => EngineError::io(dst, e),
        }
    }

    /// The I/O error alone, for a copy with one side that can fail.
    fn into_source(self) -> io::Error {
        match self {
            CopyError::Read(e) | CopyError::Write(e) => e,
        }
    }
}

/// Hand everything `reader` yields to `each`, one chunk at a time, and return its length.
///
/// Every chunk but the last is full, however short the reads are. A caller that looks for
/// runs of zeros therefore finds the same ones in a decoder's output as in a file. This is
/// the engine's one copy loop: a copy, a hash and a sparse write differ only in `each`.
///
/// # Errors
///
/// [`CopyError::Read`] from the reader, [`CopyError::Write`] from `each`.
pub(crate) fn for_each_chunk(
    mut reader: impl Read,
    mut each: impl FnMut(&[u8]) -> io::Result<()>,
) -> Result<u64, CopyError> {
    let mut buf = vec![0u8; CHUNK];
    let mut total = 0u64;
    loop {
        let mut filled = 0;
        while filled < buf.len() {
            match reader.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(CopyError::Read(e)),
            }
        }
        if filled == 0 {
            return Ok(total);
        }
        each(&buf[..filled]).map_err(CopyError::Write)?;
        total += filled as u64;
    }
}

/// A writer that hashes and counts the bytes it passes on to `inner`. It is for a producer
/// that writes to a destination, where [`hash_reader`] is for one that is read.
///
/// The hash type itself takes no [`io::Write`]. The default destination keeps nothing, for
/// a producer whose bytes are wanted only as a digest.
pub struct HashWriter<D, W = io::Sink> {
    /// Where the bytes go.
    inner: W,
    /// The digest of the bytes `inner` accepted.
    hasher: D,
    /// How many it accepted.
    bytes: u64,
}

impl<D: Digest, W: Write> HashWriter<D, W> {
    /// A hash of nothing yet, in front of `inner`.
    pub(crate) fn new(inner: W) -> Self {
        HashWriter {
            inner,
            hasher: D::new(),
            bytes: 0,
        }
    }

    /// How many bytes the destination has taken so far.
    pub(crate) fn bytes(&self) -> u64 {
        self.bytes
    }

    /// The destination, with the byte length and the lowercase-hex digest of everything it
    /// was given.
    pub(crate) fn finish(self) -> (W, (u64, String)) {
        (
            self.inner,
            (self.bytes, hex::encode(&self.hasher.finalize())),
        )
    }
}

impl<D: Digest, W: Write> Write for HashWriter<D, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // Only what the destination took, so a short write is not hashed twice.
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.bytes += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Format a lock pin for a blob: `"<filename>@sha256:<hex>"`.
pub fn pin(filename: &str, bytes: &[u8]) -> String {
    format!("{filename}@sha256:{}", sha256_hex(bytes))
}

/// Verify the blob that `expected_pin` identifies inside `dir`, and copy the **verified
/// bytes** into `stage_dir`, returning the staged path.
///
/// The filename comes from the pin itself, so this checks exactly the file the lock
/// pins. The consumer reads the staged copy, so the bytes it uses are exactly the ones
/// that were hashed. That closes the verify-then-read TOCTOU where the source file could
/// be swapped between the hash check and `make` re-reading it.
///
/// # Errors
///
/// A malformed pin is [`EngineError::BlobPinMalformed`]. A hash mismatch is
/// [`EngineError::HashMismatch`], and stages nothing.
pub fn verify_to(dir: &Path, expected_pin: &str, stage_dir: &Path) -> Result<PathBuf, EngineError> {
    let (filename, expected_hex) =
        split_blob_pin(expected_pin).ok_or_else(|| EngineError::BlobPinMalformed {
            pin: expected_pin.to_string(),
        })?;
    let path = dir.join(filename);
    let bytes = std::fs::read(&path).map_err(|source| EngineError::io(&path, source))?;
    let actual = sha256_hex(&bytes);
    if actual != expected_hex {
        return Err(EngineError::HashMismatch {
            what: format!("blob {filename}"),
            expected: expected_hex.to_string(),
            actual,
        });
    }
    std::fs::create_dir_all(stage_dir).map_err(|source| EngineError::io(stage_dir, source))?;
    let dest = stage_dir.join(filename);
    std::fs::write(&dest, &bytes).map_err(|source| EngineError::io(&dest, source))?;
    Ok(dest)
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

    /// A reader that yields a few bytes at a time, as a decoder does.
    struct Dribble<'a>(&'a [u8]);

    impl Read for Dribble<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.0.len().min(buf.len()).min(4099);
            buf[..n].copy_from_slice(&self.0[..n]);
            self.0 = &self.0[n..];
            Ok(n)
        }
    }

    /// A file, a stream, a copy and a writer agree on one digest, whatever size the reads
    /// come in, and a chunk is full until the last one.
    #[test]
    fn every_way_to_hash_the_same_bytes_agrees() {
        let tmp = tempfile::tempdir().unwrap();
        let data: Vec<u8> = (0..CHUNK * 2 + 17).map(|i| (i % 251) as u8).collect();
        let path = tmp.path().join("data");
        std::fs::write(&path, &data).unwrap();
        let want = (data.len() as u64, sha256_hex(&data));

        assert_eq!(sha256_file(&path).unwrap(), want);
        assert_eq!(hash_reader::<Sha256>(Dribble(&data)).unwrap(), want);
        let mut copy = Vec::new();
        assert_eq!(
            copy_hashed::<Sha256>(Dribble(&data), &mut copy).unwrap(),
            want
        );
        assert_eq!(copy, data);
        let mut writer = HashWriter::<Sha256, _>::new(Vec::new());
        writer.write_all(&data).unwrap();
        assert_eq!(writer.finish(), (data.clone(), want));

        let mut lens = Vec::new();
        for_each_chunk(Dribble(&data), |chunk| {
            lens.push(chunk.len());
            Ok(())
        })
        .unwrap();
        assert_eq!(lens, [CHUNK, CHUNK, 17]);
    }

    /// A copy that fails says which side failed.
    #[test]
    fn a_failed_copy_names_the_side_that_failed() {
        let (src, dst) = (Path::new("the-source"), Path::new("the-dest"));
        let full = std::fs::File::options()
            .write(true)
            .open("/dev/full")
            .unwrap();
        let err = copy_hashed::<Sha256>(&b"bytes"[..], &full).unwrap_err();
        assert!(err.at(src, dst).to_string().contains("the-dest"));
        // A directory opens and then refuses to be read.
        let dir = std::fs::File::open("/").unwrap();
        let err = copy_hashed::<Sha256>(&dir, io::sink()).unwrap_err();
        assert!(err.at(src, dst).to_string().contains("the-source"));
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
            Err(EngineError::HashMismatch { .. })
        ));
    }

    #[test]
    fn a_malformed_pin_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(matches!(
            verify_to(tmp.path(), "garbage", tmp.path()),
            Err(EngineError::BlobPinMalformed { .. })
        ));
    }
}
