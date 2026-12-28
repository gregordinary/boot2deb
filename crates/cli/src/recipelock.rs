//! Reading a recipe's committed lock when it need not exist, and replacing it safely.
//!
//! `update` writes a lock, and `build --save-*` writes its own two fields into one. Both
//! work for a long time first. So each reads the lock again just before it writes, under
//! [`guard`], and refuses if the lock is not the one it started from. The guard is taken
//! last, after any lock on a work dir or a cached tree, and only for the write.

use boot2deb_core::lock::Lock;
use boot2deb_core::{ConfigError, ConfigRoot};
use boot2deb_engine::lockfile::LockFile;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// `recipe`'s lock, or `None` when it has none yet.
///
/// # Errors
///
/// A lock that exists and cannot be read or parsed. Treating that one as missing would
/// drop every pin it has without saying so.
pub(crate) fn read(root: &ConfigRoot, recipe: &str) -> Result<Option<Lock>> {
    match root.lock(recipe) {
        Ok(lock) => Ok(Some(lock)),
        Err(ConfigError::NotFound { .. }) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Keep other commands from writing `recipe`'s lock and the files beside it until the
/// returned value is dropped.
///
/// The lock file is in the config root's cache rather than beside the lock, since a file
/// there would make the config tree read as changed.
pub(crate) fn guard(root: &ConfigRoot, recipe: &str) -> Result<LockFile> {
    // Validates the reference, which becomes a file name here.
    root.lock_path(recipe)?;
    let path = crate::config::cache_dir(root)
        .join("recipe-locks")
        .join(format!("{}.lock", recipe.replace('/', "__")));
    Ok(LockFile::exclusive(&path, || {
        eprintln!("waiting for another run to write the lock of '{recipe}'")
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
        assert!(read(&root, "board/forky").unwrap().is_none());
        std::fs::write(recipes.join("forky.lock"), "<<<<<<< HEAD\n").unwrap();
        assert!(read(&root, "board/forky").is_err());
    }
}
