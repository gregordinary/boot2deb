//! Positioned access to one stretch of an open file: what the image node writes a
//! filesystem through and what the gates read one through.
//!
//! [`Region`] is a partition as a file of its own. Whatever is given one can neither read
//! nor write a byte outside it, and offset 0 is the partition's first byte.
//! [`SparseWriter`] is a stream's destination that leaves a hole wherever the stream has a
//! long enough run of zeros.
//!
//! Both use positioned I/O. The file's own cursor is never read or moved, so several of
//! them can share one open file.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;

/// `len` bytes of an open file starting at `base`, as a stream with a cursor of its own.
#[derive(Debug)]
pub(crate) struct Region<'a> {
    /// The file the bytes are in.
    file: &'a File,
    /// Where the region starts in it.
    base: u64,
    /// The region's length.
    len: u64,
    /// The cursor, from the region's start. It can be set past the end, as a file's can.
    pos: u64,
}

impl<'a> Region<'a> {
    /// The `len` bytes at `base` in `file`, with the cursor at their start. The caller has
    /// checked that the extent does not overflow.
    pub(crate) fn new(file: &'a File, base: u64, len: u64) -> Self {
        debug_assert!(base.checked_add(len).is_some());
        Region {
            file,
            base,
            len,
            pos: 0,
        }
    }

    /// How many of `want` bytes lie between the cursor and the region's end.
    fn room(&self, want: usize) -> usize {
        usize::try_from(self.len.saturating_sub(self.pos)).map_or(want, |left| left.min(want))
    }
}

impl Read for Region<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let want = self.room(buf.len());
        if want == 0 {
            return Ok(0);
        }
        let n = self.file.read_at(&mut buf[..want], self.base + self.pos)?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Write for Region<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let want = self.room(buf.len());
        if want == 0 && !buf.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                format!("a write past the end of its {}-byte partition", self.len),
            ));
        }
        let n = self.file.write_at(&buf[..want], self.base + self.pos)?;
        self.pos += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Seek for Region<'_> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let pos = match to {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::End(by) => self.len.checked_add_signed(by),
            SeekFrom::Current(by) => self.pos.checked_add_signed(by),
        };
        self.pos = pos.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "a seek ahead of the start of a partition",
            )
        })?;
        Ok(self.pos)
    }
}

/// The unit a [`SparseWriter`] looks for zeros in. Large enough that the check costs
/// nothing next to the write, small enough that the space between two files stays a hole.
const HOLE: usize = 64 << 10;

/// A destination that skips long runs of zeros instead of writing them.
///
/// An image is mostly unallocated filesystem, so its copy takes the space of its data and
/// not of its length. The file must hold zeros, or nothing, from the starting offset on:
/// what is skipped is taken to be zero already.
#[derive(Debug)]
pub(crate) struct SparseWriter<'a> {
    /// The file written into.
    file: &'a File,
    /// Where the next byte goes.
    at: u64,
}

impl<'a> SparseWriter<'a> {
    /// A stream into `file` from `offset` on.
    pub(crate) fn new(file: &'a File, offset: u64) -> Self {
        SparseWriter { file, at: offset }
    }

    /// End the stream, extending the file over a trailing run of zeros that was skipped.
    ///
    /// # Errors
    ///
    /// The error of reading or setting the file's length.
    pub(crate) fn finish(self) -> io::Result<()> {
        if self.file.metadata()?.len() < self.at {
            self.file.set_len(self.at)?;
        }
        Ok(())
    }
}

impl Write for SparseWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // Neighbouring pieces with data in them go out as one write.
        let mut pending = 0..0;
        for start in (0..buf.len()).step_by(HOLE) {
            let end = buf.len().min(start + HOLE);
            if is_zero(&buf[start..end]) {
                self.file
                    .write_all_at(&buf[pending.clone()], self.at + pending.start as u64)?;
                pending = end..end;
            } else {
                pending.end = end;
            }
        }
        self.file
            .write_all_at(&buf[pending.clone()], self.at + pending.start as u64)?;
        self.at += buf.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Whether every byte of `bytes` is zero.
pub(crate) fn is_zero(bytes: &[u8]) -> bool {
    // Folded a page at a time: a page of the fold is one pass the compiler vectorizes, and
    // data that is not zero is found in its first page.
    bytes
        .chunks(4096)
        .all(|page| page.iter().fold(0, |seen, b| seen | b) == 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    /// A region is a file of its own: its cursor starts at its first byte, its end is an
    /// end of file for a reader and an error for a writer, and neither touches a neighbour.
    #[test]
    fn a_region_cannot_reach_outside_itself() {
        let file = tempfile::tempfile().unwrap();
        file.write_all_at(&[0x5a; 300], 0).unwrap();
        let mut region = Region::new(&file, 100, 100);
        region.write_all(&[1; 60]).unwrap();
        region.write_all(&[2; 40]).unwrap();
        assert!(region.write_all(&[3]).is_err());
        assert_eq!(region.seek(SeekFrom::End(-40)).unwrap(), 60);
        let mut tail = Vec::new();
        region.read_to_end(&mut tail).unwrap();
        assert_eq!(tail, [2; 40]);
        assert!(region.seek(SeekFrom::Current(-101)).is_err());
        assert_eq!(region.seek(SeekFrom::Start(500)).unwrap(), 500);
        assert_eq!(region.read(&mut [0; 4]).unwrap(), 0);

        let mut whole = [0; 300];
        file.read_exact_at(&mut whole, 0).unwrap();
        assert_eq!(whole[..100], [0x5a; 100]);
        assert_eq!(whole[200..], [0x5a; 100]);
    }

    /// What is written reads back whole at its offset, the zeros between the data take no
    /// space, and a trailing run of them still counts toward the length.
    #[test]
    fn a_sparse_write_reads_back_whole_and_keeps_its_holes() {
        let mut data = vec![0u8; 8 << 20];
        data[..4].copy_from_slice(b"head");
        data[(3 << 20) + 5] = 1;
        data[(3 << 20) + HOLE] = 2;
        let file = tempfile::tempfile().unwrap();
        let mut out = SparseWriter::new(&file, 4096);
        // Two uneven writes, so a hole's edge falls inside one.
        out.write_all(&data[..(3 << 20) + 100]).unwrap();
        out.write_all(&data[(3 << 20) + 100..]).unwrap();
        out.finish().unwrap();
        let meta = file.metadata().unwrap();
        assert_eq!(meta.len(), 4096 + data.len() as u64);
        assert!(
            meta.blocks() * 512 <= 4 * HOLE as u64 + 8192,
            "{} blocks",
            meta.blocks()
        );
        let mut back = vec![0u8; data.len()];
        file.read_exact_at(&mut back, 4096).unwrap();
        assert!(back == data);

        // A longer file keeps its length.
        let mut out = SparseWriter::new(&file, 0);
        out.write_all(b"x").unwrap();
        out.finish().unwrap();
        assert_eq!(file.metadata().unwrap().len(), 4096 + data.len() as u64);
    }
}
