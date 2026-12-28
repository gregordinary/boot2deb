//! A private directory for one assembly's intermediate files.
//!
//! An assembly formats a filesystem of several gigabytes before it places it, and
//! extracts the kernel it signs. Each run does that in a directory of its own, so two runs
//! under one work directory cannot place each other's files.
//!
//! The directory is readable by its owner only, since the filesystem in it contains the
//! image's password hash. It is removed when the assembly ends. A killed run cannot remove
//! its own, so each new run removes the ones no running process has locked.

use crate::error::EngineError;
use crate::lockfile::LockFile;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use tempfile::TempDir;

/// What every scratch directory's name starts with.
const PREFIX: &str = "scratch-";

/// The lock taken while a scratch directory is created or an abandoned one removed. It
/// keeps a run from removing a directory another has made and not yet locked.
const GATE: &str = ".scratch.lock";

/// The lock inside each scratch directory that says its run is alive.
const HELD: &str = ".lock";

/// One assembly's scratch directory, removed when this is dropped.
///
/// The fields drop in order: the directory goes while its lock is still held.
pub(crate) struct Scratch {
    /// The directory.
    dir: TempDir,
    /// The lock on it.
    _held: LockFile,
}

impl Scratch {
    /// Make a scratch directory under `parent`, which is created if missing, and remove
    /// any that a killed run left there.
    ///
    /// # Errors
    ///
    /// [`EngineError::Io`] when the directory cannot be created or locked.
    pub(crate) fn new(parent: &Path) -> Result<Self, EngineError> {
        std::fs::create_dir_all(parent).map_err(|s| EngineError::io(parent, s))?;
        let _gate = LockFile::exclusive(&parent.join(GATE), || {})?;
        remove_abandoned(parent)?;
        let dir = tempfile::Builder::new()
            .prefix(PREFIX)
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(parent)
            .map_err(|s| EngineError::io(parent, s))?;
        let held = LockFile::exclusive(&dir.path().join(HELD), || {})?;
        Ok(Self { dir, _held: held })
    }

    /// The directory.
    pub(crate) fn path(&self) -> &Path {
        self.dir.path()
    }
}

/// Remove each scratch directory under `parent` whose run has ended. The caller has the
/// [`GATE`].
fn remove_abandoned(parent: &Path) -> Result<(), EngineError> {
    let listed = std::fs::read_dir(parent).map_err(|s| EngineError::io(parent, s))?;
    for entry in listed.flatten() {
        let ours = entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.starts_with(PREFIX));
        if !ours || !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let dir = entry.path();
        // A directory that cannot be locked or removed costs space and nothing else, so
        // it does not stop this run.
        if let Ok(Some(_free)) = LockFile::try_exclusive(&dir.join(HELD)) {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two runs under one parent get two private directories, and neither outlives its
    /// run.
    #[test]
    fn each_run_has_a_private_directory_that_ends_with_it() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path().join("work/press");
        let a = Scratch::new(&parent).unwrap();
        let b = Scratch::new(&parent).unwrap();
        assert_ne!(a.path(), b.path());
        for run in [&a, &b] {
            let mode = std::fs::metadata(run.path()).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        let gone = a.path().to_path_buf();
        drop(a);
        assert!(!gone.exists());
        assert!(b.path().is_dir(), "a running one is left alone");
    }

    /// A directory whose run was killed is removed by the next run, and one whose run is
    /// alive is not. A directory that is not a scratch one is never touched.
    #[test]
    fn a_killed_runs_directory_is_removed_by_the_next_run() {
        let tmp = tempfile::tempdir().unwrap();
        let running = Scratch::new(tmp.path()).unwrap();
        let killed = tmp.path().join("scratch-killed");
        std::fs::create_dir(&killed).unwrap();
        std::fs::write(killed.join("rootfs.ext4"), b"big").unwrap();
        let other = tmp.path().join("linux");
        std::fs::create_dir(&other).unwrap();

        let next = Scratch::new(tmp.path()).unwrap();
        assert!(!killed.exists());
        assert!(running.path().is_dir() && next.path().is_dir() && other.is_dir());
    }
}
