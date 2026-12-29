//! Advisory locks between boot2deb processes that share a directory.
//!
//! A work directory, a cached source tree, a base root and the package cache each have fixed
//! paths. Two runs that reach the same one would overwrite each other. The run that uses such a directory
//! keeps a [`LockFile`] for as long as it does.
//!
//! The lock is the kernel's, on an open file. It ends when the holder drops it, or with the
//! holder and the children it started, however they end. A killed run never leaves one
//! behind, so nothing has to judge whether a lock is stale. The file itself stays.
//!
//! One run does remove it: a run that deletes the directory the file is for, while it
//! has that lock alone. A run that waited then finds that its file has lost the name,
//! and locks the file that has the name instead. Two runs therefore never both have the
//! lock through two different files.
//!
//! # Order
//!
//! A run that needs several takes the work directory first, then a cached tree, then a
//! base root, then the package cache. With one order, two runs cannot each wait for the
//! other. The last two are shared by every recipe, so no run waits to have one *alone*
//! ([`BaseRoot`](crate::sandbox::BaseRoot)).
//!
//! A lock belongs to one [`LockFile`], not to the process. Taking the same path twice in
//! one process waits forever, so a function whose caller already has the lock says so
//! and takes none.

use crate::error::EngineError;
use std::fs::{File, OpenOptions, TryLockError};
use std::path::Path;

/// An advisory lock, released when it is dropped.
#[derive(Debug)]
#[must_use = "the lock is released as soon as this is dropped"]
pub struct LockFile {
    file: File,
}

/// Unlocks rather than only closing the file. A child between its fork and its exec has a
/// copy of every open file, and that copy would keep the lock held after this one closes.
impl Drop for LockFile {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Which of the two forms of a lock is wanted.
#[derive(Clone, Copy)]
enum Mode {
    Exclusive,
    Shared,
}

impl LockFile {
    /// Take the lock at `path` alone, waiting for every other holder to finish.
    ///
    /// `waiting` runs once, before the wait, and only if there is one. It is where the
    /// caller tells the operator why nothing is happening.
    ///
    /// # Errors
    ///
    /// [`EngineError::Io`] when the file cannot be created or the filesystem has no locks.
    pub fn exclusive(path: &Path, waiting: impl FnOnce()) -> Result<Self, EngineError> {
        Self::acquire(path, Mode::Exclusive, waiting)
    }

    /// Take the lock at `path` together with any other shared holder, waiting for an
    /// exclusive one to finish. For a reader of a directory another run could replace.
    ///
    /// A file that exists and that this user can only read is enough, so one account can
    /// read what another one builds.
    ///
    /// # Errors
    ///
    /// As [`exclusive`](Self::exclusive).
    pub fn shared(path: &Path, waiting: impl FnOnce()) -> Result<Self, EngineError> {
        Self::acquire(path, Mode::Shared, waiting)
    }

    /// Take the lock at `path` alone if it is free, and return `None` if it is not. For
    /// work that is optional while the directory is in use, such as a sweep.
    ///
    /// # Errors
    ///
    /// As [`exclusive`](Self::exclusive).
    pub fn try_exclusive(path: &Path) -> Result<Option<Self>, EngineError> {
        loop {
            let file = Self::open(path, Mode::Exclusive)?;
            if !Self::try_lock(&file, Mode::Exclusive, path)? {
                return Ok(None);
            }
            let lock = Self { file };
            if lock.is_at(path) {
                return Ok(Some(lock));
            }
        }
    }

    fn acquire(path: &Path, mode: Mode, waiting: impl FnOnce()) -> Result<Self, EngineError> {
        let mut waiting = Some(waiting);
        loop {
            let file = Self::open(path, mode)?;
            if !Self::try_lock(&file, mode, path)? {
                if let Some(waiting) = waiting.take() {
                    waiting();
                }
                loop {
                    let locked = match mode {
                        Mode::Exclusive => file.lock(),
                        Mode::Shared => file.lock_shared(),
                    };
                    match locked {
                        Ok(()) => break,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(e) => return Err(EngineError::io(path, e)),
                    }
                }
            }
            let lock = Self { file };
            if lock.is_at(path) {
                return Ok(lock);
            }
        }
    }

    /// Whether `path` still leads to the file this lock is on. It does not when the
    /// previous holder removed the file between this run's open and its lock.
    fn is_at(&self, path: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        match (self.file.metadata(), std::fs::metadata(path)) {
            (Ok(held), Ok(named)) => (held.dev(), held.ino()) == (named.dev(), named.ino()),
            _ => false,
        }
    }

    /// Open the lock file, creating it and its directory. Never truncated, since another
    /// run may hold it.
    fn open(path: &Path, mode: Mode) -> Result<File, EngineError> {
        loop {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).map_err(|e| EngineError::io(dir, e))?;
            }
            let opened = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(path);
            match opened {
                Ok(file) => return Ok(file),
                // The directory went between the two calls, with the run that removed it.
                Err(e)
                    if e.kind() == std::io::ErrorKind::NotFound
                        && path.parent().is_some_and(|dir| !dir.exists()) => {}
                Err(e)
                    if e.kind() == std::io::ErrorKind::PermissionDenied
                        && matches!(mode, Mode::Shared) =>
                {
                    return File::open(path).map_err(|_| EngineError::io(path, e))
                }
                Err(e) => return Err(EngineError::io(path, e)),
            }
        }
    }

    fn try_lock(file: &File, mode: Mode, path: &Path) -> Result<bool, EngineError> {
        let tried = match mode {
            Mode::Exclusive => file.try_lock(),
            Mode::Shared => file.try_lock_shared(),
        };
        match tried {
            Ok(()) => Ok(true),
            Err(TryLockError::WouldBlock) => Ok(false),
            Err(TryLockError::Error(e)) => Err(EngineError::io(path, e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn an_exclusive_lock_excludes_and_ends_with_its_guard() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("dir/.lock");
        let held = LockFile::exclusive(&path, || panic!("nothing holds it")).unwrap();
        assert!(LockFile::try_exclusive(&path).unwrap().is_none());
        drop(held);
        assert!(LockFile::try_exclusive(&path).unwrap().is_some());
    }

    #[test]
    fn shared_holders_coexist_and_keep_an_exclusive_one_out() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".lock");
        let one = LockFile::shared(&path, || panic!("nothing holds it")).unwrap();
        let two = LockFile::shared(&path, || panic!("a shared holder is no wait")).unwrap();
        assert!(LockFile::try_exclusive(&path).unwrap().is_none());
        drop((one, two));
        assert!(LockFile::try_exclusive(&path).unwrap().is_some());
    }

    #[test]
    fn a_file_this_user_can_only_read_is_shared_and_not_taken_alone() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".lock");
        std::fs::write(&path, "").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        // Root writes to it regardless, so only another user sees the refusal.
        if OpenOptions::new().write(true).open(&path).is_err() {
            assert!(LockFile::try_exclusive(&path).is_err());
        }
        let _one = LockFile::shared(&path, || panic!("nothing holds it")).unwrap();
        let _two = LockFile::shared(&path, || panic!("a shared holder is no wait")).unwrap();
    }

    #[test]
    fn a_waiter_reports_the_wait_once_and_then_proceeds() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".lock");
        let held = LockFile::exclusive(&path, || {}).unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::scope(|s| {
            let path = &path;
            s.spawn(move || {
                let waiting = tx.clone();
                let _lock = LockFile::exclusive(path, || waiting.send("waiting").unwrap()).unwrap();
                tx.send("locked").unwrap();
            });
            assert_eq!(rx.recv_timeout(Duration::from_secs(10)), Ok("waiting"));
            assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
            drop(held);
            assert_eq!(rx.recv_timeout(Duration::from_secs(10)), Ok("locked"));
        });
    }

    #[test]
    fn a_waiter_does_not_take_a_file_that_was_removed_under_it() {
        // The run that deletes a directory removes the lock file with it. A waiter on that
        // file must not proceed on it, or a third run would lock the new file beside it.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("dir/.lock");
        let held = LockFile::exclusive(&path, || {}).unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::scope(|s| {
            let path = &path;
            let waiter = s.spawn(move || LockFile::exclusive(path, || tx.send(()).unwrap()));
            rx.recv_timeout(Duration::from_secs(10)).unwrap();
            std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
            drop(held);
            let _lock = waiter.join().unwrap().unwrap();
            assert!(path.exists());
            assert!(LockFile::try_exclusive(path).unwrap().is_none());
        });
    }
}
