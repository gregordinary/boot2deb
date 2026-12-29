//! Writing a file so that a reader sees the whole of it or none of it.
//!
//! Every file another run trusts by its presence is published the same way: a lock, a
//! cached artifact, a finished image. The bytes go to a uniquely named temporary beside
//! the destination, reach the disk, and are renamed over the name. The directory is then
//! synced too, since a rename is durable only once its directory entry is.
//!
//! The two syncs are what make this safe across a power cut. Without the first, a rename
//! can reach the disk before the file's bytes, which leaves a truncated file at the
//! final path.
//!
//! [`write()`], [`write_with`] and [`copy`] publish a file in one call. [`Staged`] is the
//! same thing in steps, for a caller that needs the temporary's path, and
//! [`Staged::publish_dir`] publishes a whole directory. No other module makes a
//! temporary's name or renames one into place.
//!
//! [`crate::gc`] sweeps the temporaries a killed run leaves behind, which
//! [`is_temp_file_name`] recognizes.

use crate::blobs::copy_hashed;
use crate::error::EngineError;
use sha2::Sha256;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// The ending every temporary's name has.
const TEMP_SUFFIX: &str = ".partial";

/// The directory containing `path`, as a path that can be opened: `.` for a bare name.
fn parent_of(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// The last component of `path`, which is the name its file has in a directory. Empty for
/// a path that ends in none, such as `/`.
#[must_use]
pub fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// A temporary's path beside `dest`: `.<name>.<pid>.<n>.partial`.
///
/// It shares the destination's directory so that the rename stays on one filesystem,
/// where it is atomic. The process id separates two runs, and the counter separates two
/// writers within one.
fn temp_sibling(dest: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    parent_of(dest).join(format!(
        ".{}.{}.{}{TEMP_SUFFIX}",
        file_name(dest),
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Whether `name` has the form of a temporary the engine makes: a leading dot, the
/// destination's name, two numbers and `.partial`.
///
/// Strict because the names are matched in directories an operator chose, where a file
/// that only mentions `.partial` is the operator's own.
pub fn is_temp_file_name(name: &str) -> bool {
    let is_number = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    name.strip_prefix('.')
        .and_then(|n| n.strip_suffix(TEMP_SUFFIX))
        .and_then(|stem| stem.rsplit_once('.'))
        .and_then(|(rest, n)| Some((rest.rsplit_once('.')?, n)))
        .is_some_and(|((dest, pid), n)| !dest.is_empty() && is_number(pid) && is_number(n))
}

/// Write `bytes` to `dest`, replacing any file there, so that `dest` is never partial.
///
/// # Errors
///
/// [`EngineError::Io`] naming the path that failed. The temporary is removed.
pub fn write(dest: &Path, bytes: &[u8]) -> Result<(), EngineError> {
    write_with(dest, |mut file| {
        file.write_all(bytes).map_err(|s| EngineError::io(dest, s))
    })
}

/// Publish at `dest` what `fill` writes into the new file it is given, and return what
/// `fill` returns. An error from `fill` leaves `dest` as it was.
///
/// # Errors
///
/// What `fill` returns, or [`EngineError::Io`] naming the path that failed. The temporary
/// is removed.
pub fn write_with<T>(
    dest: &Path,
    fill: impl FnOnce(&File) -> Result<T, EngineError>,
) -> Result<T, EngineError> {
    let staged = Staged::beside(dest);
    let filled = fill(&staged.create(0o666)?)?;
    staged.publish()?;
    Ok(filled)
}

/// Copy the file `src` to `dest`, replacing any file there, and return the byte length and
/// sha256 of what was copied. The caller then needs no second read to record the file.
///
/// # Errors
///
/// [`EngineError::Io`] naming the path that failed. The temporary is removed.
pub fn copy(src: &Path, dest: &Path) -> Result<(u64, String), EngineError> {
    let from = File::open(src).map_err(|s| EngineError::io(src, s))?;
    write_with(dest, |to| {
        copy_hashed::<Sha256>(from, to).map_err(|e| e.at(src, dest))
    })
}

/// Sync the finished file `tmp`, rename it over `dest`, and sync the directory.
///
/// # Errors
///
/// [`EngineError::Io`] naming the path that failed. An earlier `dest` is untouched unless
/// the rename itself succeeded.
fn persist(tmp: &Path, dest: &Path) -> Result<(), EngineError> {
    File::open(tmp)
        .and_then(|file| file.sync_all())
        .map_err(|s| EngineError::io(tmp, s))?;
    std::fs::rename(tmp, dest).map_err(|s| EngineError::io(dest, s))?;
    sync_dir(parent_of(dest))
}

/// A file or directory being put together beside its destination, under a temporary name.
/// Dropping it unpublished removes it.
///
/// It is also how a file is replaced together with another that records its digest, such
/// as a file beside a lock. Two files cannot be renamed at once.
/// [`publish_with`] therefore keeps both versions on disk while the lock changes, and
/// [`settle`] lets a reader finish a change that was interrupted.
#[derive(Debug)]
pub struct Staged {
    tmp: PathBuf,
    dest: PathBuf,
}

impl Staged {
    /// A temporary for `dest` that does not exist yet: the caller makes a file or a
    /// directory at [`path`](Self::path).
    #[must_use]
    pub fn beside(dest: &Path) -> Self {
        Staged {
            tmp: temp_sibling(dest),
            dest: dest.to_path_buf(),
        }
    }

    /// Write `bytes` beside `dest`, leaving `dest` as it is.
    ///
    /// # Errors
    ///
    /// [`EngineError::Io`] naming the path that failed.
    pub fn new(dest: &Path, bytes: &[u8]) -> Result<Self, EngineError> {
        let staged = Self::beside(dest);
        staged
            .create(0o666)?
            .write_all(bytes)
            .map_err(|s| EngineError::io(&staged.tmp, s))?;
        Ok(staged)
    }

    /// Create the temporary as a new file, readable and writable, with `mode` under the
    /// umask. The mode is set from the start, so a private file is never readable by
    /// anyone else.
    ///
    /// # Errors
    ///
    /// [`EngineError::Io`] naming the temporary.
    pub fn create(&self, mode: u32) -> Result<File, EngineError> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&self.tmp)
            .map_err(|s| EngineError::io(&self.tmp, s))
    }

    /// The temporary's path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.tmp
    }

    /// The file or directory this one is to replace.
    #[must_use]
    pub fn dest(&self) -> &Path {
        &self.dest
    }

    /// Give the finished file its name, replacing any file there, once its bytes are on
    /// disk.
    ///
    /// # Errors
    ///
    /// [`EngineError::Io`] naming the path that failed. The temporary is removed, and an
    /// earlier file is untouched unless the rename itself succeeded.
    pub fn publish(self) -> Result<(), EngineError> {
        persist(&self.tmp, &self.dest)
    }

    /// Give the finished directory its name, replacing any directory there.
    ///
    /// An earlier directory is renamed aside first and deleted last. A deletion cut short
    /// then never leaves half of one at the destination. When the new one cannot take the
    /// name, the earlier one gets it back.
    ///
    /// The files inside are not synced. A caller whose reader does not check them syncs
    /// each one as it writes it.
    ///
    /// # Errors
    ///
    /// [`EngineError::Io`] naming the path that failed. The temporary is removed.
    pub fn publish_dir(self) -> Result<(), EngineError> {
        let earlier = Staged::beside(&self.dest);
        match std::fs::rename(&self.dest, &earlier.tmp) {
            Err(e) if e.kind() != ErrorKind::NotFound => {
                return Err(EngineError::io(&self.dest, e))
            }
            _ => {}
        }
        if let Err(e) = std::fs::rename(&self.tmp, &self.dest) {
            let _ = std::fs::rename(&earlier.tmp, &self.dest);
            return Err(EngineError::io(&self.dest, e));
        }
        sync_dir(parent_of(&self.dest))
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        // Nothing has the name any more once it is published.
        if let Err(e) = std::fs::remove_file(&self.tmp) {
            if e.kind() != ErrorKind::NotFound {
                let _ = std::fs::remove_dir_all(&self.tmp);
            }
        }
    }
}

/// Where a staged file waits while the file that names its digest is replaced:
/// `.<name>.pending`. The name is fixed, so [`settle`] finds it.
fn pending_sibling(dest: &Path) -> PathBuf {
    parent_of(dest).join(format!(".{}.pending", file_name(dest)))
}

/// Publish `parts` together with the file that records their digests, which `index` writes.
///
/// Every part is moved to its pending name, then `index` runs, then each part takes its
/// final name. Up to the write in `index`, the old index and the old parts are in place.
/// After it, the new index is, and each part it lists is on disk under its final or its
/// pending name. So the index never records a digest that no file has. The caller keeps
/// other writers of the same files out.
///
/// # Errors
///
/// What `index` returns, or [`EngineError::Io`] from a rename. An interruption or an error
/// after `index` is what [`settle`] repairs.
pub fn publish_with(
    parts: &[Staged],
    index: impl FnOnce() -> Result<(), EngineError>,
) -> Result<(), EngineError> {
    for part in parts {
        persist(&part.tmp, &pending_sibling(&part.dest))?;
    }
    index()?;
    for part in parts {
        persist(&pending_sibling(&part.dest), &part.dest)?;
    }
    Ok(())
}

/// Finish an interrupted [`publish_with`] for `dest`, whose index records `sha256`. When
/// `dest` has other bytes and its pending file has those, the pending file takes its place.
/// Otherwise nothing changes, and the caller's own digest check says what is wrong.
///
/// # Errors
///
/// [`EngineError::Io`] when the pending file cannot be moved.
pub fn settle(dest: &Path, sha256: &str) -> Result<(), EngineError> {
    let has = |path: &Path| crate::blobs::sha256_file(path).is_ok_and(|(_, d)| d == sha256);
    let pending = pending_sibling(dest);
    if pending.exists() && !has(dest) && has(&pending) {
        persist(&pending, dest)?;
    }
    Ok(())
}

/// Flush a directory's entries to disk, which is what makes a rename in it durable.
///
/// # Errors
///
/// [`EngineError::Io`] when the directory cannot be opened or synced. A filesystem that
/// cannot sync a directory is not an error, since there is nothing further to ask of it.
pub fn sync_dir(dir: &Path) -> Result<(), EngineError> {
    match File::open(dir).and_then(|d| d.sync_all()) {
        Err(e)
            if !matches!(
                e.kind(),
                std::io::ErrorKind::InvalidInput | std::io::ErrorKind::Unsupported
            ) =>
        {
            Err(EngineError::io(dir, e))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_and_the_index_naming_it_are_replaced_without_a_gap() {
        let dir = tempfile::tempdir().unwrap();
        let sidecar = dir.path().join("forky.pkgs.lock");
        let digest = crate::blobs::sha256_hex;
        std::fs::write(&sidecar, "old").unwrap();

        // An index that fails leaves the old file, and the staged one waiting unnamed.
        let part = Staged::new(&sidecar, b"new").unwrap();
        assert!(matches!(
            publish_with(&[part], || Err(EngineError::io(
                dir.path(),
                std::io::Error::other("interrupted")
            ))),
            Err(EngineError::Io { .. })
        ));
        assert_eq!(std::fs::read(&sidecar).unwrap(), b"old");
        // The old index still names the old file, so a reader changes nothing.
        settle(&sidecar, &digest(b"old")).unwrap();
        assert_eq!(std::fs::read(&sidecar).unwrap(), b"old");
        // Had the new index been written before the interruption, its reader finds the
        // file it names.
        settle(&sidecar, &digest(b"new")).unwrap();
        assert_eq!(std::fs::read(&sidecar).unwrap(), b"new");

        // While the index is written, both versions are on disk.
        let part = Staged::new(&sidecar, b"newer").unwrap();
        publish_with(&[part], || {
            assert_eq!(std::fs::read(&sidecar).unwrap(), b"new");
            assert_eq!(std::fs::read(pending_sibling(&sidecar)).unwrap(), b"newer");
            Ok(())
        })
        .unwrap();
        assert_eq!(std::fs::read(&sidecar).unwrap(), b"newer");

        // An unpublished one leaves nothing behind.
        drop(Staged::new(&sidecar, b"unused").unwrap());
        assert_eq!(names(dir.path()), ["forky.pkgs.lock"]);
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_write_replaces_the_file_and_leaves_no_temporary() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("recipe.lock");
        write(&dest, b"one").unwrap();
        write(&dest, b"two").unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"two");
        assert_eq!(names(tmp.path()), ["recipe.lock"]);
    }

    #[test]
    fn a_failed_publish_removes_its_temporary_and_keeps_the_destination() {
        let tmp = tempfile::tempdir().unwrap();
        // A directory that is not empty cannot be renamed over.
        let dest = tmp.path().join("dest");
        std::fs::create_dir_all(dest.join("kept")).unwrap();
        assert!(write(&dest, b"x").is_err());
        assert_eq!(names(tmp.path()), ["dest"]);
        assert!(dest.join("kept").is_dir());
    }

    /// A copy reports the digest of what it copied, and one whose source cannot be read
    /// leaves the destination alone.
    #[test]
    fn a_copy_reports_what_it_copied() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, dest) = (tmp.path().join("src"), tmp.path().join("dest"));
        std::fs::write(&src, b"bytes").unwrap();
        assert_eq!(
            copy(&src, &dest).unwrap(),
            (5, crate::blobs::sha256_hex(b"bytes"))
        );
        assert_eq!(std::fs::read(&dest).unwrap(), b"bytes");
        assert!(copy(tmp.path(), &dest).is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"bytes");
        assert_eq!(names(tmp.path()), ["dest", "src"]);
    }

    /// A directory replaces another whole, and one that is dropped or cannot be published
    /// leaves the earlier one in place and nothing beside it.
    #[test]
    fn a_directory_is_replaced_whole_or_not_at_all() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("entry");
        let stage = |file: &str| {
            let staged = Staged::beside(&dest);
            std::fs::create_dir(staged.path()).unwrap();
            std::fs::write(staged.path().join(file), b"x").unwrap();
            staged
        };
        stage("one").publish_dir().unwrap();
        stage("two").publish_dir().unwrap();
        assert_eq!(names(&dest), ["two"]);

        drop(stage("three"));
        // Never made, so there is nothing to give the name to.
        assert!(Staged::beside(&dest).publish_dir().is_err());
        assert_eq!(names(&dest), ["two"]);
        assert_eq!(names(tmp.path()), ["entry"]);
    }

    #[test]
    fn two_writers_in_one_process_get_two_temporaries() {
        let dest = Path::new("/x/a.deb");
        assert_ne!(temp_sibling(dest), temp_sibling(dest));
    }

    #[test]
    fn a_temporary_is_recognized_and_a_users_file_is_not() {
        for dest in ["/x/a.tar.xz", "/x/linux-image_7.4.0_arm64.deb", "/x/3f"] {
            let made = file_name(&temp_sibling(Path::new(dest)));
            assert!(is_temp_file_name(&made), "{made}");
        }
        for theirs in [
            "notes.partial.md",
            "holiday.partial",
            ".partial",
            ".notes.partial",
            ".1.23.partial",
            ".a.123.partial",
            ".a.1.x.partial",
            "a.1.23.partial",
            ".a.1.23.partial.txt",
        ] {
            assert!(!is_temp_file_name(theirs), "{theirs}");
        }
    }
}
