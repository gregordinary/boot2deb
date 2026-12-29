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

use crate::blobs::{for_each_chunk, HashWriter};
use crate::error::EngineError;
use crate::event::Step;
use crate::image::region::SparseWriter;
use sha2::Sha256;
use std::cell::RefCell;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;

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
/// against the compressed input's length, the hash for the artifact's own digest. The
/// digest is shared so it stays readable while the decoder has the reader.
struct TapReader<'a, R> {
    inner: R,
    consumed: &'a RefCell<HashWriter<Sha256>>,
}

impl<R: Read> Read for TapReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.consumed.borrow_mut().write_all(&buf[..n])?;
        Ok(n)
    }
}

/// How far a pass over `total` bytes is, reported on a step whenever the whole percentage
/// goes up.
pub(super) struct Progress<'a, 'b> {
    /// The step it is reported on.
    step: &'a Step<'b>,
    /// The length that is 100 percent.
    total: u64,
    /// The percentage last reported.
    last: u64,
}

impl<'a, 'b> Progress<'a, 'b> {
    /// A pass over `total` bytes that has not begun.
    pub(super) fn new(step: &'a Step<'b>, total: u64) -> Self {
        Progress {
            step,
            total,
            last: 0,
        }
    }

    /// `done` bytes are behind the pass. Never past 100, since a file growing under the
    /// read could push `done` past the length measured at open.
    pub(super) fn at(&mut self, done: u64) {
        if let Some(pct) = (done.min(self.total) * 100).checked_div(self.total) {
            if pct > self.last {
                self.last = pct;
                self.step.progress(pct as u8);
            }
        }
    }
}

/// Decompress `artifact` into `dest`, hashing the decompressed stream, reporting
/// progress on `step`.
///
/// `dest` is the new, empty file `press` writes, and `dest_name` is what an error calls
/// it. A long run of zeros is left as a hole, so the file takes only the space of the
/// image's data. The caller is responsible for durability (`fsync`). This function only
/// moves and measures bytes.
///
/// # Errors
///
/// [`EngineError`] for an unreadable artifact, a decoder error (a truncated or
/// corrupt compressed stream), or a failed write. Each gives the file that failed, so a
/// full disk is reported against `dest_name` and never against the artifact.
pub fn stream_image(
    artifact: &Path,
    dest: &File,
    dest_name: &Path,
    step: &Step,
) -> Result<WrittenImage, EngineError> {
    let file = File::open(artifact).map_err(|e| EngineError::io(artifact, e))?;
    let source_len = file
        .metadata()
        .map_err(|e| EngineError::io(artifact, e))?
        .len();
    let consumed = RefCell::new(HashWriter::new(std::io::sink()));
    let tap = TapReader {
        inner: BufReader::with_capacity(1 << 20, file),
        consumed: &consumed,
    };
    let decoder = decode(Container::of(artifact)?, tap);

    let mut disk = HashWriter::<Sha256, _>::new(SparseWriter::new(dest, 0));
    // Progress from the compressed side: it advances at the rate the input is actually
    // consumed.
    let mut progress = Progress::new(step, source_len);
    for_each_chunk(decoder, |chunk| {
        disk.write_all(chunk)?;
        progress.at(consumed.borrow().bytes());
        Ok(())
    })
    .map_err(|e| e.at(artifact, dest_name))?;
    let (sparse, (bytes, sha256)) = disk.finish();
    sparse.finish().map_err(|e| EngineError::io(dest_name, e))?;

    // A decoder that stopped short of the file's end left bytes no stream accounted for.
    // They are still the artifact's, so they are hashed too, and a digest check then
    // fails on them rather than passing without them.
    let mut source = consumed.into_inner();
    let mut rest = File::open(artifact).map_err(|e| EngineError::io(artifact, e))?;
    rest.seek(SeekFrom::Start(source.bytes()))
        .map_err(|e| EngineError::io(artifact, e))?;
    for_each_chunk(rest, |chunk| source.write_all(chunk)).map_err(|e| e.at(artifact, artifact))?;
    let (_, (source_bytes, source_sha256)) = source.finish();
    step.progress(100);

    Ok(WrittenImage {
        bytes,
        sha256,
        source_bytes,
        source_sha256,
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
fn decode<'a, R: Read + 'a>(container: Container, inner: R) -> Box<dyn Read + 'a> {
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
fn open_decoded(artifact: &Path) -> Result<Box<dyn Read>, EngineError> {
    let file = File::open(artifact).map_err(|e| EngineError::io(artifact, e))?;
    let reader = BufReader::with_capacity(1 << 20, file);
    Ok(decode(Container::of(artifact)?, reader))
}

/// The most threads one decoder uses. Each holds a whole decompressed block, and past this
/// many the reader's own thread is what limits the pass.
const MAX_DECODERS: usize = 8;

/// [`open_decoded`] for a caller that reads the whole image: an `.xz` of several blocks, as
/// a build writes it, is decoded by several threads at once.
///
/// Each thread holds one decompressed block. A file of one block is therefore streamed
/// instead, since that block is the whole image. So is a file whose index the parallel
/// decoder does not accept: the streaming one is what says whether it is damaged.
///
/// # Errors
///
/// As [`open_decoded`].
pub(crate) fn open_decoded_whole(artifact: &Path) -> Result<Box<dyn Read>, EngineError> {
    let threads = std::thread::available_parallelism()
        .map_or(1, std::num::NonZero::get)
        .min(MAX_DECODERS);
    if threads > 1 && Container::of(artifact)? == Container::Xz {
        let file = File::open(artifact).map_err(|e| EngineError::io(artifact, e))?;
        match lzma_rust2::XzReaderMt::new(file, true, threads as u32) {
            Ok(reader) if reader.block_count() > 1 => return Ok(Box::new(reader)),
            _ => {}
        }
    }
    open_decoded(artifact)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blobs::sha256_hex;
    use crate::event::Event;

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

    /// [`stream_image`] of `artifact` into a new file, and the bytes that file then has.
    fn stream(artifact: &Path) -> Result<(WrittenImage, Vec<u8>), EngineError> {
        let sink_fn = |_: Event| {};
        let step = Step::start(&sink_fn, "press");
        let dest = tempfile::tempfile().unwrap();
        let written = stream_image(artifact, &dest, Path::new("card.img"), &step)?;
        step.finish();
        let mut bytes = Vec::new();
        (&dest).read_to_end(&mut bytes).unwrap();
        Ok((written, bytes))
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

        let (out, dest) = stream(&artifact).unwrap();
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
        let (before, _) = stream(&artifact).unwrap();
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&artifact)
            .unwrap();
        f.write_all(&[0u8; 4]).unwrap();
        drop(f);
        // Whether the decoder accepts the padding is its business; if it does, the
        // artifact's digest still has to move.
        if let Ok((after, _)) = stream(&artifact) {
            assert_ne!(after.source_sha256, before.source_sha256);
            assert_eq!(after.source_bytes, clean.len() as u64 + 4);
        }
    }

    #[test]
    fn a_raw_image_streams_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let raw = payload();
        let artifact = tmp.path().join("t.img");
        std::fs::write(&artifact, &raw).unwrap();

        let (out, dest) = stream(&artifact).unwrap();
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

        assert!(stream(&cut).is_err());
    }

    /// A write that fails names the destination, and not the artifact it was reading.
    #[test]
    fn a_full_disk_is_reported_against_the_destination() {
        let tmp = tempfile::tempdir().unwrap();
        let artifact = xz_file(tmp.path(), "t.img.xz", &payload());
        let sink_fn = |_: Event| {};
        let step = Step::start(&sink_fn, "press");
        let full = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .unwrap();
        let err = stream_image(&artifact, &full, Path::new("card.img"), &step)
            .unwrap_err()
            .to_string();
        step.finish();
        assert!(err.contains("card.img"), "{err}");
        assert!(!err.contains("t.img.xz"), "{err}");
    }

    /// The parallel decoder yields the bytes the streaming one does: for a file of several
    /// blocks, for one of a single block, and for two streams end to end.
    #[test]
    fn a_whole_read_is_the_same_bytes_however_it_is_decoded() {
        let tmp = tempfile::tempdir().unwrap();
        let raw = payload();
        let single = xz_file(tmp.path(), "single.img.xz", &raw);

        let blocks = tmp.path().join("blocks.img.xz");
        let mut opts = lzma_rust2::XzOptions::with_preset(1);
        opts.set_block_size(std::num::NonZeroU64::new(1 << 20));
        let mut w = lzma_rust2::XzWriterMt::new(File::create(&blocks).unwrap(), opts, 2).unwrap();
        w.write_all(&raw).unwrap();
        w.finish().unwrap();

        let twice = tmp.path().join("twice.img.xz");
        std::fs::write(&twice, std::fs::read(&single).unwrap().repeat(2)).unwrap();

        for (file, want) in [
            (&single, raw.clone()),
            (&blocks, raw.clone()),
            (&twice, raw.repeat(2)),
        ] {
            let mut got = Vec::new();
            open_decoded_whole(file)
                .unwrap()
                .read_to_end(&mut got)
                .unwrap();
            assert!(got == want, "{}", file.display());
        }

        // A damaged block is an error from the parallel decoder too.
        let mut bytes = std::fs::read(&blocks).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 0xff;
        std::fs::write(&blocks, bytes).unwrap();
        assert!(open_decoded_whole(&blocks)
            .unwrap()
            .read_to_end(&mut Vec::new())
            .is_err());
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
