//! Advisory locks between boot2deb processes that share a directory.
//!
//! A work directory, a cached source tree and a build root each have fixed paths. Two runs
//! that reach the same one would overwrite each other. The run that uses such a directory
//! keeps a [`LockFile`] for as long as it does.
//!
//! The lock is the kernel's, on an open file. It ends when the holder drops it, or with the
//! holder and the children it started, however they end. A killed run never leaves one
//! behind, so nothing has to judge whether a lock is stale. The file itself stays, because
//! removing it would let a waiting run lock a file that has lost its name.
//!
//! # Order
//!
//! A run that needs several takes the work directory first, then a cached tree, then a
//! build root. With one order, two runs cannot each wait for the other.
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
    /// # Errors
    ///
    /// As [`exclusive`](Self::exclusive).
    pub fn shared(path: &Path, waiting: impl FnOnce()) -> Result<Self, EngineError> {
        Self::acquire(path, Mode::Shared, waiting)
    }

    /// Take the lock at `path` alone if it is free, and return `None` if it is not. For work that is optional while the directory is in use, such as a sweep.
    ///
    /// # Errors
    ///
    /// As [`exclusive`](Self::exclusive).
    pub fn try_exclusive(path: &Path) -> Result<Option<Self>, EngineError> {
        let file = Self::open(path)?;
        Ok(Self::try_lock(&file, Mode::Exclusive, path)?.then_some(Self { file }))
    }

    fn acquire(path: &Path, mode: Mode, waiting: impl FnOnce()) -> Result<Self, EngineError> {
        let file = Self::open(path)?;
        if !Self::try_lock(&file, mode, path)? {
            waiting();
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
        Ok(Self { file })
    }

    /// Open the lock file, creating it and its directory. Never truncated, since another
    /// run may hold it.
    fn open(path: &Path) -> Result<File, EngineError> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| EngineError::io(dir, e))?;
        }
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(|e| EngineError::io(path, e))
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
}
