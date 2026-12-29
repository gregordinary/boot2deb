//! Reading a recipe's committed lock when it need not exist, and replacing it safely.
//!
//! `update` writes a lock, and `build --save-*` writes its own two fields into one. Both
//! work for a long time first. So each reads the lock again just before it writes, under
//! [`guard`], and refuses if the lock is not the one it started from. The guard is taken
//! last, after any lock on a work dir or a cached tree, and only for the write.

use crate::render::waiting;
use boot2deb_core::lock::Lock;
use boot2deb_core::{BuildPoint, ConfigError, ConfigRoot};
use boot2deb_engine::lockfile::LockFile;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// `point`'s lock, or `None` when it has none yet.
///
/// # Errors
///
/// A lock that exists and cannot be read or parsed. Treating that one as missing would
/// drop every pin it has without saying so.
pub(crate) fn read(root: &ConfigRoot, point: &BuildPoint) -> Result<Option<Lock>> {
    match root.lock(point) {
        Ok(lock) => Ok(Some(lock)),
        Err(ConfigError::NotFound { .. }) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Keep other commands from writing `point`'s lock and the files beside it until the
/// returned value is dropped.
///
/// The lock file is in the config root's cache rather than beside the lock, since a file
/// there would make the config tree read as changed.
///
/// `json` says that stdout is an event stream, so a wait is reported on that stream.
pub(crate) fn guard(root: &ConfigRoot, point: &BuildPoint, json: bool) -> Result<LockFile> {
    let path = crate::config::cache_dir(root)
        .join("recipe-locks")
        .join(format!("{}.lock", point.reference().replace('/', "__")));
    Ok(LockFile::exclusive(&path, || {
        waiting(
            json,
            format!("waiting for another run to write the lock of '{point}'"),
        )
    })?)
}

/// Whether `a` and `b` pin the same build. The two fields `build` writes back are left
/// out: the captured snapshot, and the digest of the solved package manifest.
pub(crate) fn same_pins(a: &Lock, b: &Lock) -> bool {
    let pins = |lock: &Lock| {
        let mut lock = lock.clone();
        lock.snapshot = None;
        if let Some(rootfs) = &mut lock.rootfs {
            rootfs.manifest_sha256 = None;
        }
        lock
    };
    pins(a) == pins(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_absent_lock_reads_as_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = ConfigRoot::new(tmp.path());
        let recipes = tmp.path().join("recipes/board");
        std::fs::create_dir_all(&recipes).unwrap();
        let point = BuildPoint::parse("board/forky").unwrap();
        assert!(read(&root, &point).unwrap().is_none());
        std::fs::write(recipes.join("forky.lock"), "<<<<<<< HEAD\n").unwrap();
        assert!(read(&root, &point).is_err());
    }
}
