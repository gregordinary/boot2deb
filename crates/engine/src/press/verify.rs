//! Verify a written image file, and read and compare partition tables.
//!
//! [`verify_digest`] re-reads what was written and checks it against the digest computed
//! during the write. It covers every byte, the partition table included, and is cheap
//! next to the write itself. It keeps the property a plain `press` exists for: the file
//! handed to a flasher is exactly what the build made.
//!
//! [`compare_tables`] is for two images that are not the same bytes, such as a build and
//! its rebuild. It says which partition differs.
//!
//! An image written to a medium larger than itself contains its *backup* GPT at the
//! image's end rather than the medium's. Every tool reports that until first boot
//! moves it, and it is not a fault. Both reads therefore judge the primary table
//! only, which is the one the backup is reconstructed from. An MBR has no backup.

use crate::blobs::{for_each_chunk, HashWriter};
use crate::error::EngineError;
use crate::event::Step;
use crate::image::geometry::{GPT_FRONT_SECTORS, SECTOR};
use crate::image::region::Region;
use crate::image::TableEntry;
use crate::press::write::{decompressed_prefix, Progress, WrittenImage};
use sha2::Sha256;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

/// Re-read `written.bytes` from the start of `file` and hold them to `written.sha256`.
/// `target` is what an error calls the file.
///
/// Reports progress on `step` in the 0–100 range of its own. Verification is its own
/// step, so the bar restarting is the truth rather than a glitch.
///
/// # Errors
///
/// [`EngineError::ImageVerifyShortRead`] when the target hands back fewer bytes
/// than were written. [`EngineError::ImageVerifyDigest`] when the bytes differ.
pub fn verify_digest(
    file: &std::fs::File,
    target: &Path,
    written: &WrittenImage,
    step: &Step,
) -> Result<(), EngineError> {
    let mut hasher = HashWriter::<Sha256>::new(std::io::sink());
    let mut progress = Progress::new(step, written.bytes);
    for_each_chunk(Region::new(file, 0, written.bytes), |chunk| {
        hasher.write_all(chunk)?;
        progress.at(hasher.bytes());
        Ok(())
    })
    .map_err(|e| e.at(target, target))?;
    let (_, (read_bytes, actual)) = hasher.finish();
    if read_bytes != written.bytes {
        return Err(EngineError::ImageVerifyShortRead {
            target: target.display().to_string(),
            expected_bytes: written.bytes,
            read_bytes,
        });
    }
    if actual != written.sha256 {
        return Err(EngineError::ImageVerifyDigest {
            target: target.display().to_string(),
            expected: written.sha256.clone(),
            actual,
        });
    }
    Ok(())
}

/// The partition table the image itself plans: its primary GPT or its MBR, parsed from
/// the (decompressed) head of the artifact.
///
/// # Errors
///
/// [`EngineError::ImageVerifyTable`] when the artifact contains no readable primary
/// table, which a `-boot.img` legitimately does not. The caller skips the table
/// comparison for an artifact this refuses.
pub fn planned_table(artifact: &Path) -> Result<Vec<TableEntry>, EngineError> {
    // As much as a primary GPT takes. An MBR is the first sector of it.
    let prefix = decompressed_prefix(artifact, (GPT_FRONT_SECTORS * SECTOR) as usize)?;
    read_table_from(
        std::io::Cursor::new(prefix),
        &artifact.display().to_string(),
    )
}

/// The partition table `target` actually contains, read back from the medium.
///
/// # Errors
///
/// [`EngineError::ImageVerifyTable`] when no valid primary table comes back — after
/// a write that placed one, that is a verification failure, not a formatting
/// choice.
pub fn read_back_table(target: &Path) -> Result<Vec<TableEntry>, EngineError> {
    let file = std::fs::File::open(target).map_err(|e| EngineError::io(target, e))?;
    read_table_of(&file, target)
}

/// [`read_back_table`] of an open image, which an error calls `target`.
pub(crate) fn read_table_of(
    file: &std::fs::File,
    target: &Path,
) -> Result<Vec<TableEntry>, EngineError> {
    read_table_from(file, &target.display().to_string())
}

/// Hold the read-back table to the planned one, entry for entry.
///
/// # Errors
///
/// [`EngineError::ImageVerifyTable`] naming the first entry that differs.
pub fn compare_tables(
    target: &str,
    planned: &[TableEntry],
    read_back: &[TableEntry],
) -> Result<(), EngineError> {
    if planned == read_back {
        return Ok(());
    }
    // Name the first difference precisely: "the table differs" alone sends the
    // operator diffing hexdumps.
    let detail = planned
        .iter()
        .zip(read_back.iter())
        .find(|(p, r)| p != r)
        .map(|(p, r)| {
            format!(
                "entry {} differs: image plans {:?} at LBA {}..{}, target holds {:?} at LBA {}..{}",
                p.index, p.name, p.first_lba, p.last_lba, r.name, r.first_lba, r.last_lba
            )
        })
        .unwrap_or_else(|| {
            format!(
                "the image plans {} partitions, the target holds {}",
                planned.len(),
                read_back.len()
            )
        });
    Err(EngineError::ImageVerifyTable {
        target: target.to_string(),
        detail,
    })
}

/// Parse the primary table out of any readable source, with the strict readers the image
/// gates use. A GPT's backup header is expected to be absent or misplaced (see the
/// module doc) and is not judged.
fn read_table_from<D: Read + Seek>(
    mut device: D,
    name: &str,
) -> Result<Vec<TableEntry>, EngineError> {
    let len = device
        .seek(SeekFrom::End(0))
        .map_err(|e| EngineError::io(Path::new(name), e))?;
    crate::image::table::read_primary(&mut device, len)
        .map(crate::image::table::Table::into_entries)
        .map_err(|detail| EngineError::ImageVerifyTable {
            target: name.to_string(),
            detail,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::Event;
    use crate::press::write::stream_image;
    use crate::test_support::gpt_disk;

    fn sink() -> impl Fn(Event) {
        |_| {}
    }

    /// A 4 MiB "image" with a real table, its one partition starting at `first_lba`.
    fn gpt_image(dir: &Path, name: &str, first_lba: u64) -> std::path::PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, gpt_disk(4 << 20, &[("rootfs", first_lba, 2048)])).unwrap();
        p
    }

    /// [`verify_digest`] of the file at `path`.
    fn verify_at(path: &Path, written: &WrittenImage, step: &Step) -> Result<(), EngineError> {
        verify_digest(&std::fs::File::open(path).unwrap(), path, written, step)
    }

    /// Write → verify: the round trip passes, and a flipped byte fails with the
    /// two digests in the error.
    #[test]
    fn digest_verify_passes_and_catches_corruption() {
        let tmp = tempfile::tempdir().unwrap();
        let img = gpt_image(tmp.path(), "a.img", 2048);
        let dest_path = tmp.path().join("dest.img");

        let sink_fn = sink();
        let step = Step::start(&sink_fn, "press");
        let dest = std::fs::File::create(&dest_path).unwrap();
        let written = stream_image(&img, &dest, &dest_path, &step).unwrap();
        dest.sync_all().unwrap();
        drop(dest);
        verify_at(&dest_path, &written, &step).unwrap();

        // Corrupt one byte mid-image: the digest must catch it.
        let mut bytes = std::fs::read(&dest_path).unwrap();
        bytes[1 << 20] ^= 0xff;
        std::fs::write(&dest_path, &bytes).unwrap();
        let err = verify_at(&dest_path, &written, &step).unwrap_err();
        assert!(
            matches!(err, EngineError::ImageVerifyDigest { .. }),
            "got {err}"
        );
        step.finish();
    }

    /// A target that hands back fewer bytes than were written is a short read,
    /// reported as such — the truncated-copy case.
    #[test]
    fn a_short_target_is_a_short_read() {
        let tmp = tempfile::tempdir().unwrap();
        let img = gpt_image(tmp.path(), "a.img", 2048);
        let dest_path = tmp.path().join("dest.img");
        let sink_fn = sink();
        let step = Step::start(&sink_fn, "press");
        let dest = std::fs::File::create(&dest_path).unwrap();
        let written = stream_image(&img, &dest, &dest_path, &step).unwrap();
        drop(dest);

        // Truncate: the medium "lost" the tail.
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(&dest_path)
            .unwrap();
        f.set_len(1 << 20).unwrap();
        drop(f);
        let err = verify_at(&dest_path, &written, &step).unwrap_err();
        let EngineError::ImageVerifyShortRead {
            expected_bytes,
            read_bytes,
            ..
        } = err
        else {
            panic!("expected ImageVerifyShortRead, got {err}");
        };
        assert_eq!(expected_bytes, 4 << 20);
        assert_eq!(read_bytes, 1 << 20);
        step.finish();
    }

    /// The planned table (from the artifact's decompressed prefix) matches the
    /// read-back table (from the written destination) — and a destination larger
    /// than the image, where the backup GPT is "misplaced", still reads.
    #[test]
    fn planned_and_read_back_tables_agree_even_on_a_larger_medium() {
        let tmp = tempfile::tempdir().unwrap();
        let img = gpt_image(tmp.path(), "a.img", 2048);
        let dest_path = tmp.path().join("dest.img");

        let sink_fn = sink();
        let step = Step::start(&sink_fn, "press");
        // A destination twice the image: the tail stays zero, like a real card.
        {
            let dest = std::fs::File::create(&dest_path).unwrap();
            dest.set_len(8 << 20).unwrap();
            stream_image(&img, &dest, &dest_path, &step).unwrap();
        }
        step.finish();

        let planned = planned_table(&img).unwrap();
        assert_eq!(planned.len(), 1);
        assert_eq!(planned[0].name, "rootfs");
        let read_back = read_back_table(&dest_path).unwrap();
        compare_tables(&dest_path.display().to_string(), &planned, &read_back).unwrap();
    }

    /// A device whose table does not match the image's — the stale-cache /
    /// reordered-write symptom — fails naming the entry.
    #[test]
    fn a_differing_table_fails_naming_the_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let img = gpt_image(tmp.path(), "a.img", 2048);
        let other = gpt_image(tmp.path(), "b.img", 4096);
        let planned = planned_table(&img).unwrap();
        let read_back = read_back_table(&other).unwrap();
        let err = compare_tables("t", &planned, &read_back).unwrap_err();
        let EngineError::ImageVerifyTable { detail, .. } = err else {
            panic!("expected ImageVerifyTable, got {err}");
        };
        assert!(detail.contains("entry 1"), "{detail}");
    }

    /// An artifact with no GPT (a `-boot.img`) refuses the table check by name,
    /// which is the caller's signal to skip it.
    #[test]
    fn a_tableless_artifact_refuses_the_table_check() {
        let tmp = tempfile::tempdir().unwrap();
        let img = tmp.path().join("x-boot.img");
        std::fs::write(&img, vec![0u8; 64 * 1024]).unwrap();
        let err = planned_table(&img).unwrap_err();
        assert!(
            matches!(err, EngineError::ImageVerifyTable { .. }),
            "got {err}"
        );
    }
}
