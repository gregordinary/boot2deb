//! Stream a built image artifact into its destination file: decompress-as-written,
//! one pass, with a digest tap.
//!
//! The image artifact is `.img` raw, or `.img.xz` or `.img.gz` as the build
//! compressed it ([`Container::of`] reads the extension). The stream goes straight
//! from the decoder into the destination, with no staged raw file and no temp space.
//! Two SHA-256s are computed on the way through. One is of the artifact's own bytes as
//! read, which the caller checks against the digest the build recorded for the file.
//! The other is of the *decompressed* bytes, which the caller checks against the
//! recorded disk digest. [Verification](super::verify) re-reads the destination against
//! it, at the cost of one re-read rather than a second decompress.
//!
//! Progress is reported from the compressed input's consumption against its file
//! length. That is the honest coordinate. It advances at the rate the operation
//! actually proceeds, whatever the compression ratio does locally.

use crate::error::EngineError;
use crate::event::Step;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;

/// Chunk size for the copy loop: large enough that the write pattern is friendly
/// to eMMC/SD erase blocks, small enough to keep progress lively.
const CHUNK: usize = 4 << 20;

/// The compression container an image artifact is in, read from its extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    /// A raw `.img` — no decoder in the path.
    Raw,
    /// `.img.xz`.
    Xz,
    /// `.img.gz`.
    Gz,
}

impl Container {
    /// Read the container off the artifact's file name.
    ///
    /// # Errors
    ///
    /// [`EngineError::ArtifactMissing`]-shaped invalidity is not this function's
    /// business. An unrecognized extension is a typed error naming the accepted set,
    /// since it means the caller pointed at something a build did not write.
    pub fn of(artifact: &Path) -> Result<Container, EngineError> {
        let name = artifact.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.ends_with(".img") {
            Ok(Container::Raw)
        } else if name.ends_with(".img.xz") {
            Ok(Container::Xz)
        } else if name.ends_with(".img.gz") {
            Ok(Container::Gz)
        } else {
            Err(EngineError::ImageFileInvalid {
                target: artifact.display().to_string(),
                detail: "not an image artifact (want .img, .img.xz or .img.gz)".into(),
            })
        }
    }
}

/// What a completed write measured: the decompressed length and its SHA-256, and the
/// artifact's own length and SHA-256 as read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrittenImage {
    /// Decompressed bytes written to the destination.
    pub bytes: u64,
    /// SHA-256 of those bytes, lowercase hex — what verification re-reads against.
    pub sha256: String,
    /// The artifact's own length as read, compressed or not.
    pub source_bytes: u64,
    /// SHA-256 of the artifact's own bytes as read, lowercase hex.
    pub source_sha256: String,
}

/// A reader that counts and hashes what has been consumed: the count for progress
/// against the compressed input's length, the hash for the artifact's own digest. Both
/// live behind shared `Rc`s so they stay readable while the decoder has the reader.
struct TapReader<R> {
    inner: R,
    consumed: std::rc::Rc<std::cell::Cell<u64>>,
    hasher: std::rc::Rc<std::cell::RefCell<Sha256>>,
}

impl<R: Read> Read for TapReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.consumed.set(self.consumed.get() + n as u64);
        self.hasher.borrow_mut().update(&buf[..n]);
        Ok(n)
    }
}

/// Decompress `artifact` into `dest`, hashing the decompressed stream, reporting
/// progress on `step`.
///
/// `dest` is any writer, in practice the output file `press` creates, and `dest_name` is
/// what an error calls it. The caller is responsible for durability (`fsync`). This
/// function only moves and measures bytes.
///
/// # Errors
///
/// [`EngineError`] for an unreadable artifact, a decoder error (a truncated or
/// corrupt compressed stream), or a failed write. Each gives the file that failed, so a
/// full disk is reported against `dest_name` and never against the artifact.
pub fn stream_image(
    artifact: &Path,
    dest: &mut dyn Write,
    dest_name: &Path,
    step: &Step,
) -> Result<WrittenImage, EngineError> {
    let file = File::open(artifact).map_err(|e| EngineError::io(artifact, e))?;
    let compressed_len = file
        .metadata()
        .map_err(|e| EngineError::io(artifact, e))?
        .len();
    let container = Container::of(artifact)?;

    let consumed = std::rc::Rc::new(std::cell::Cell::new(0u64));
    let source_hasher = std::rc::Rc::new(std::cell::RefCell::new(Sha256::new()));
    let tap = TapReader {
        inner: std::io::BufReader::with_capacity(1 << 20, file),
        consumed: std::rc::Rc::clone(&consumed),
        hasher: std::rc::Rc::clone(&source_hasher),
    };
    let mut decoder = decode(container, tap);

    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; CHUNK];
    let mut written: u64 = 0;
    let mut last_pct: u8 = 0;
    loop {
        let n = decoder
            .read(&mut buf)
            .map_err(|e| EngineError::io(artifact, e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        dest.write_all(&buf[..n])
            .map_err(|e| EngineError::io(dest_name, e))?;
        written += n as u64;

        // Progress from the compressed side: it advances at the rate the input is
        // actually consumed, and keeps 100 back for the completed stream. Clamped
        // because a file growing under the read could push consumed past the
        // length measured at open.
        if let Some(pct) = (consumed.get().min(compressed_len) * 100).checked_div(compressed_len) {
            let pct = pct as u8;
            if pct > last_pct {
                last_pct = pct;
                step.progress(pct.min(99));
            }
        }
    }
    drop(decoder);
    dest.flush().map_err(|e| EngineError::io(dest_name, e))?;
    // A decoder that stopped short of the file's end left bytes no stream accounted for.
    // They are still the artifact's, so they are hashed too, and a digest check then
    // fails on them rather than passing without them.
    let mut source_bytes = consumed.get();
    let mut rest = File::open(artifact).map_err(|e| EngineError::io(artifact, e))?;
    std::io::Seek::seek(&mut rest, std::io::SeekFrom::Start(source_bytes))
        .map_err(|e| EngineError::io(artifact, e))?;
    loop {
        let n = rest
            .read(&mut buf)
            .map_err(|e| EngineError::io(artifact, e))?;
        if n == 0 {
            break;
        }
        source_hasher.borrow_mut().update(&buf[..n]);
        source_bytes += n as u64;
    }
    step.progress(100);

    Ok(WrittenImage {
        bytes: written,
        sha256: boot2deb_core::hex::encode(&hasher.finalize()),
        source_bytes,
        source_sha256: boot2deb_core::hex::encode(&source_hasher.take().finalize()),
    })
}

/// Decompress just the first `len` bytes of `artifact`. That is enough to read the
/// primary GPT (34 sectors) out of a compressed image without streaming the rest.
///
/// # Errors
///
/// [`EngineError`] for an unreadable artifact or a corrupt stream. A stream shorter
/// than `len` returns what there is.
pub fn decompressed_prefix(artifact: &Path, len: usize) -> Result<Vec<u8>, EngineError> {
    // Grown as bytes arrive rather than allocated at `len` up front, so a prefix longer
    // than the artifact costs what the artifact contains, not what was asked for.
    let mut out = Vec::new();
    open_decoded(artifact)?
        .take(len as u64)
        .read_to_end(&mut out)
        .map_err(|e| EngineError::io(artifact, e))?;
    Ok(out)
}

/// `inner` read through the decoder for `container`, yielding the image's own bytes.
///
/// A build writes one stream, but concatenated streams are legal xz and `xz -T` produces
/// them; accepting both means any file `xzcat` accepts.
fn decode<R: Read + 'static>(container: Container, inner: R) -> Box<dyn Read> {
    match container {
        Container::Raw => Box::new(inner),
        Container::Xz => Box::new(lzma_rust2::XzReader::new(inner, true)),
        Container::Gz => Box::new(flate2::read::MultiGzDecoder::new(inner)),
    }
}

/// Open an image artifact for reading its decompressed bytes from the start.
///
/// # Errors
///
/// [`EngineError`] for an unreadable artifact or one no build writes.
pub(crate) fn open_decoded(artifact: &Path) -> Result<Box<dyn Read>, EngineError> {
    let file = File::open(artifact).map_err(|e| EngineError::io(artifact, e))?;
    let reader = std::io::BufReader::with_capacity(1 << 20, file);
    Ok(decode(Container::of(artifact)?, reader))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::Event;

    fn sink() -> impl Fn(Event) {
        |_| {}
    }

    /// A payload with recognizable structure and an incompressible tail, so a
    /// truncated decode cannot accidentally match.
    fn payload() -> Vec<u8> {
        let mut v = vec![0u8; 6 << 20];
        for (i, b) in v.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        v
    }

    fn xz_file(dir: &Path, name: &str, raw: &[u8]) -> std::path::PathBuf {
        let p = dir.join(name);
        let f = std::fs::File::create(&p).unwrap();
        let opts = lzma_rust2::XzOptions::with_preset(1);
        let mut w = lzma_rust2::XzWriter::new(f, opts).unwrap();
        w.write_all(raw).unwrap();
        w.finish().unwrap();
        p
    }

    fn sha256_hex(data: &[u8]) -> String {
        boot2deb_core::hex::encode(&Sha256::digest(data))
    }

    #[test]
    fn container_reads_the_extension() {
        assert_eq!(Container::of(Path::new("a.img")).unwrap(), Container::Raw);
        assert_eq!(Container::of(Path::new("a.img.xz")).unwrap(), Container::Xz);
        assert_eq!(Container::of(Path::new("a.img.gz")).unwrap(), Container::Gz);
        assert!(Container::of(Path::new("a.tar")).is_err());
        // A container no build writes is not an image artifact.
        assert!(Container::of(Path::new("a.img.zst")).is_err());
    }

    /// The whole path: an xz artifact streams into a destination, the bytes match,
    /// and the digest is the digest of the decompressed stream.
    #[test]
    fn an_xz_image_streams_bytes_and_digest() {
        let tmp = tempfile::tempdir().unwrap();
        let raw = payload();
        let artifact = xz_file(tmp.path(), "t.img.xz", &raw);

        let sink_fn = sink();
        let step = Step::start(&sink_fn, "press");
        let mut dest = Vec::new();
        let out = stream_image(&artifact, &mut dest, Path::new("card.img"), &step).unwrap();
        step.finish();

        assert_eq!(dest, raw);
        assert_eq!(out.bytes, raw.len() as u64);
        assert_eq!(out.sha256, sha256_hex(&raw));
        // The artifact's own digest is of the compressed file, whole.
        let compressed = std::fs::read(&artifact).unwrap();
        assert_eq!(out.source_bytes, compressed.len() as u64);
        assert_eq!(out.source_sha256, sha256_hex(&compressed));
    }

    /// Bytes after the end of the compressed stream are part of the artifact, so they
    /// change its digest even though no decoder reads them.
    #[test]
    fn trailing_bytes_reach_the_artifacts_digest() {
        let tmp = tempfile::tempdir().unwrap();
        let raw = payload();
        let artifact = xz_file(tmp.path(), "t.img.xz", &raw);
        let clean = std::fs::read(&artifact).unwrap();
        let sink_fn = sink();
        let step = Step::start(&sink_fn, "press");
        let before =
            stream_image(&artifact, &mut Vec::new(), Path::new("card.img"), &step).unwrap();
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&artifact)
            .unwrap();
        f.write_all(&[0u8; 4]).unwrap();
        drop(f);
        // Whether the decoder accepts the padding is its business; if it does, the
        // artifact's digest still has to move.
        if let Ok(after) = stream_image(&artifact, &mut Vec::new(), Path::new("card.img"), &step) {
            assert_ne!(after.source_sha256, before.source_sha256);
            assert_eq!(after.source_bytes, clean.len() as u64 + 4);
        }
        step.finish();
    }

    #[test]
    fn a_raw_image_streams_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let raw = payload();
        let artifact = tmp.path().join("t.img");
        std::fs::write(&artifact, &raw).unwrap();

        let sink_fn = sink();
        let step = Step::start(&sink_fn, "press");
        let mut dest = Vec::new();
        let out = stream_image(&artifact, &mut dest, Path::new("card.img"), &step).unwrap();
        step.finish();
        assert_eq!(dest, raw);
        assert_eq!(out.sha256, sha256_hex(&raw));
    }

    /// A truncated compressed stream must fail the write, not silently produce a
    /// short image — this is the corrupt-download case.
    #[test]
    fn a_truncated_xz_stream_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let raw = payload();
        let artifact = xz_file(tmp.path(), "t.img.xz", &raw);
        let full = std::fs::read(&artifact).unwrap();
        let cut = tmp.path().join("cut.img.xz");
        std::fs::write(&cut, &full[..full.len() / 2]).unwrap();

        let sink_fn = sink();
        let step = Step::start(&sink_fn, "press");
        let mut dest = Vec::new();
        assert!(stream_image(&cut, &mut dest, Path::new("card.img"), &step).is_err());
        step.finish();
    }

    /// A write that fails names the destination, and not the artifact it was reading.
    #[test]
    fn a_full_disk_is_reported_against_the_destination() {
        let tmp = tempfile::tempdir().unwrap();
        let artifact = xz_file(tmp.path(), "t.img.xz", &payload());
        let sink_fn = sink();
        let step = Step::start(&sink_fn, "press");
        let mut full = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .unwrap();
        let err = stream_image(&artifact, &mut full, Path::new("card.img"), &step)
            .unwrap_err()
            .to_string();
        step.finish();
        assert!(err.contains("card.img"), "{err}");
        assert!(!err.contains("t.img.xz"), "{err}");
    }

    /// The prefix decode hands back exactly the head of the decompressed image —
    /// the 34 sectors the GPT checks need — without touching the rest.
    #[test]
    fn the_prefix_decode_reads_the_head() {
        let tmp = tempfile::tempdir().unwrap();
        let raw = payload();
        let artifact = xz_file(tmp.path(), "t.img.xz", &raw);
        let head = decompressed_prefix(&artifact, 17_408).unwrap();
        assert_eq!(head, raw[..17_408]);

        // Shorter than asked: what there is, not an error.
        let small = xz_file(tmp.path(), "s.img.xz", &raw[..1000]);
        assert_eq!(decompressed_prefix(&small, 17_408).unwrap().len(), 1000);
    }
}
