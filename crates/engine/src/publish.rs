//! Writing a file so that a reader sees the whole of it or none of it.
//!
//! Every file another run trusts by its presence is published the same way: a lock, a
//! cached artifact, a finished image. The bytes go to a uniquely named temporary beside
//! the destination, reach the disk, and are renamed over the name. The directory is then
//! synced too, since a rename is durable only once its directory entry is.
//!
//! The two syncs are what make this hold across a power cut. Without the first, a rename
//! can reach the disk before the file's bytes, which leaves a truncated file at the
//! final path.
//!
//! [`crate::gc`] sweeps the temporaries a killed run leaves behind. [`temp_sibling`] is
//! the one place that forms such a name and [`is_temp_file_name`] the one that recognizes it.

use crate::error::EngineError;
use std::fs::{File, OpenOptions};
use std::io::Write;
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

/// A temporary's path beside `dest`: `.<name>.<pid>.<n>.partial`.
///
/// It shares the destination's directory so that the rename stays on one filesystem,
/// where it is atomic. The process id separates two runs, and the counter separates two
/// writers within one.
pub fn temp_sibling(dest: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    parent_of(dest).join(format!(
        ".{name}.{}.{}{TEMP_SUFFIX}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Whether `name` has the form of a temporary file the engine makes.
///
/// That form is a leading dot, the destination's name, the process id, at most two further
/// parts, and `.partial`.
///
/// Strict because the names are matched in directories an operator chose, where a file
/// that only mentions `.partial` is the operator's own.
pub fn is_temp_file_name(name: &str) -> bool {
    let Some(stem) = name
        .strip_prefix('.')
        .and_then(|n| n.strip_suffix(TEMP_SUFFIX))
    else {
        return false;
    };
    let is_pid = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    // The destination's own name comes first and may contain dots, so the process id is
    // looked for from the right, and never in the first part.
    let parts: Vec<&str> = stem.split('.').collect();
    let first_candidate = parts.len().saturating_sub(3).max(1);
    !parts[0].is_empty() && parts[first_candidate..].iter().any(|p| is_pid(p))
}

/// Write `bytes` to `dest`, replacing any file there, so that `dest` is never partial.
///
/// # Errors
///
/// [`EngineError::Io`] naming the path that failed. The temporary is removed.
pub fn write(dest: &Path, bytes: &[u8]) -> Result<(), EngineError> {
    let tmp = temp_sibling(dest);
    let written = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .and_then(|mut file| file.write_all(bytes));
    if let Err(source) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(EngineError::io(&tmp, source));
    }
    persist(&tmp, dest)
}

/// Sync the finished file `tmp`, rename it over `dest`, and sync the directory.
///
/// For a caller that produced the temporary itself, by a copy or a long write. `tmp`
/// has to be on `dest`'s filesystem, which a [`temp_sibling`] is.
///
/// # Errors
///
/// [`EngineError::Io`] naming the path that failed. The temporary is removed, and any
/// earlier `dest` is untouched unless the rename itself succeeded.
pub fn persist(tmp: &Path, dest: &Path) -> Result<(), EngineError> {
    let synced = File::open(tmp).and_then(|file| file.sync_all());
    if let Err(source) = synced {
        let _ = std::fs::remove_file(tmp);
        return Err(EngineError::io(tmp, source));
    }
    if let Err(source) = std::fs::rename(tmp, dest) {
        let _ = std::fs::remove_file(tmp);
        return Err(EngineError::io(dest, source));
    }
    sync_dir(parent_of(dest))
}

/// A finished file waiting beside its destination, for a file that another one names by
/// digest. Dropping it unpublished removes it.
///
/// A lock records the digest of a file beside it, and two files cannot be renamed at
/// once. [`publish_with`] therefore keeps both versions on disk while the lock changes,
/// and [`settle`] lets a reader finish a change that was interrupted.
#[derive(Debug)]
pub struct Staged {
    tmp: PathBuf,
    dest: PathBuf,
}

impl Staged {
    /// Write `bytes` beside `dest`, leaving `dest` as it is.
    ///
    /// # Errors
    ///
    /// [`EngineError::Io`] naming the path that failed.
    pub fn new(dest: &Path, bytes: &[u8]) -> Result<Self, EngineError> {
        let staged = Staged {
            tmp: temp_sibling(dest),
            dest: dest.to_path_buf(),
        };
        std::fs::write(&staged.tmp, bytes).map_err(|s| EngineError::io(&staged.tmp, s))?;
        Ok(staged)
    }

    /// The file this one is to replace.
    pub fn dest(&self) -> &Path {
        &self.dest
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        // Already renamed, once published.
        let _ = std::fs::remove_file(&self.tmp);
    }
}

/// Where a staged file waits while the file that names its digest is replaced:
/// `.<name>.pending`. The name is fixed, so [`settle`] finds it.
fn pending_sibling(dest: &Path) -> PathBuf {
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    parent_of(dest).join(format!(".{name}.pending"))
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

    #[test]
    fn two_writers_in_one_process_get_two_temporaries() {
        let dest = Path::new("/x/a.deb");
        assert_ne!(temp_sibling(dest), temp_sibling(dest));
    }

    #[test]
    fn a_temporary_is_recognized_and_a_users_file_is_not() {
        let made = temp_sibling(Path::new("/x/a.tar.xz"));
        assert!(is_temp_file_name(
            made.file_name().unwrap().to_str().unwrap()
        ));
        for ours in [
            ".linux-image_7.4.0_arm64.deb.123.partial",
            ".rootfs.tar.9.splice.partial",
            ".a.img.12.0f3c.press.partial",
        ] {
            assert!(is_temp_file_name(ours), "{ours}");
        }
        for theirs in [
            "notes.partial.md",
            "holiday.partial",
            ".partial",
            ".notes.partial",
            ".123.partial",
            "a.123.partial",
            ".a.123.partial.txt",
        ] {
            assert!(!is_temp_file_name(theirs), "{theirs}");
        }
    }
}
