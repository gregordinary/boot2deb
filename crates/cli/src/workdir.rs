//! The build scratch dir: its ownership stamp, and the locks its users take.
//!
//! `clean --work-dir <path>` removes a tree recursively. It must therefore be able
//! to prove the target is boot2deb's own scratch, and not a mistyped path into the
//! user's home. A command that makes a work dir, or starts in an empty one, stamps it with a
//! marker file.
//! `clean` refuses to remove an unstamped one unless forced.
//!
//! # Locks
//!
//! Every path in a work dir is fixed by the recipe, so two commands on one recipe use the
//! same files. Each command that uses a work dir therefore takes a lock on it first, with
//! one of the functions here:
//!
//! | Function | Commands | Runs beside |
//! |---|---|---|
//! | [`lock_for_writing`] | `build`, `reproduce`, `update` with a .NET app | sessions |
//! | [`lock_scratch`] | `verify-config`, on its own work dir | nothing |
//! | [`lock_for_reading`] | `press`, `verify-image`, `sbom`, `size`, `try` | other readers, sessions |
//! | [`lock_trial`] | `try`, on its own directory in the work dir | everything except `try` |
//! | [`open_session`] | `shell` | everything except `clean` |
//! | [`lock_for_removal`] | `clean` | nothing |
//!
//! A command that has to wait says what it waits for, and then waits. `why-rebuild`
//! and `diff` only report, and take no lock.
//!
//! A command takes the lock once and passes it to whatever it calls. A second
//! acquisition in the same process waits for the first, which never ends.

use crate::fsutil::absolutize;
use crate::render::{advise, waiting};
use boot2deb_core::ConfigRoot;
use boot2deb_engine::error::EngineError;
use boot2deb_engine::lockfile::LockFile;
use boot2deb_engine::sandbox::{reclaim_tree, PublicationLock};
use std::ops::Deref;
use std::path::{Path, PathBuf};

/// A build's scratch tree and the places in it.
///
/// Every command names a directory of the tree through this type, so the command that
/// creates one, the commands that read it and the `clean` that removes it agree. It
/// dereferences to the tree's own path, which is always absolute: the sandbox binds the
/// tree at its host path, and a relative one would resolve against the wrong root there.
///
/// The layers a build stages over the shared base roots are the engine's own layout
/// ([`build_root_uppers`](boot2deb_engine::sandbox::build_root_uppers)).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkDir(PathBuf);

impl Deref for WorkDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl WorkDir {
    /// The scratch tree at `path`.
    pub(crate) fn at(path: PathBuf) -> Self {
        Self(absolutize(path))
    }

    /// The scratch tree a build of `recipe` uses: `explicit` when `--work-dir` gives one,
    /// else `<root>/build/<recipe>`.
    ///
    /// The default is anchored to the config root, not the process CWD, so every durable
    /// location a run touches lives in one tree: the artifact, patches, extra-deb, and
    /// verify-tree caches are all `<root>/cache/...`, and a `--root` run from elsewhere
    /// must not split its state between the config root and wherever it was invoked. An
    /// explicit `--work-dir` is the operator naming a path, so it keeps the ordinary
    /// CWD-relative meaning.
    pub(crate) fn of(root: &ConfigRoot, recipe: &str, explicit: Option<PathBuf>) -> Self {
        Self::at(explicit.unwrap_or_else(|| root.path().join("build").join(recipe)))
    }

    /// Where a build publishes: `explicit` when `--out-dir` gives one, else
    /// [`artifacts`](Self::artifacts). Always absolute, since a sandbox binds it too.
    pub(crate) fn out_dir(&self, explicit: Option<PathBuf>) -> PathBuf {
        explicit.map_or_else(|| self.artifacts(), absolutize)
    }

    /// The default output directory.
    pub(crate) fn artifacts(&self) -> PathBuf {
        self.0.join("artifacts")
    }

    /// The cache of finished rootfs trees. It stays across `--stage` runs.
    pub(crate) fn cache(&self) -> PathBuf {
        self.0.join("cache")
    }

    /// The disk and the guest kernel a `try` run boots.
    pub(crate) fn trial(&self) -> PathBuf {
        self.0.join("try")
    }

    /// The fetched GPU firmware of a board whose firmware partition contains it.
    pub(crate) fn gpu_firmware(&self) -> PathBuf {
        self.0.join("gpu-firmware")
    }
}

/// The marker file [`mark_work_dir`] stamps into every work dir `build` creates
/// and [`check_work_dir_removable`] requires before `clean` removes one.
/// Its presence means "boot2deb created this scratch tree," so `clean` can prove
/// a removal target is its own rather than an arbitrary `--work-dir` typo.
pub(crate) const WORK_DIR_MARKER: &str = ".boot2deb-work";

/// The lock on a work dir's contents: alone for a command that writes them, shared for
/// one that reads the artifacts.
pub(crate) const WORK_DIR_LOCK: &str = ".boot2deb-lock";

/// The lock every open `shell` session shares, and `clean` takes alone. A session is not
/// under [`WORK_DIR_LOCK`], because one can be opened while a build runs.
pub(crate) const SESSION_LOCK: &str = ".boot2deb-sessions";

/// The result of taking a lock on a work dir.
type Locked<T> = Result<T, Box<dyn std::error::Error>>;

/// Create `work_dir` (if needed) and stamp it with the [`WORK_DIR_MARKER`], so a
/// later `clean` recognizes it as boot2deb-owned.
///
/// Only a directory this command found absent or empty is stamped. One that already has
/// files is somebody's: it is used as asked, without the stamp, and `clean` then needs
/// `--force` to remove it. boot2deb's own dot files in a work dir do not count as such
/// files. A directory stamped before stays stamped.
pub(crate) fn mark_work_dir(work_dir: &Path) -> Result<(), Box<dyn std::error::Error>> {
    std::fs::create_dir_all(work_dir)
        .map_err(|e| format!("failed to create {}: {e}", work_dir.display()))?;
    let marker = work_dir.join(WORK_DIR_MARKER);
    if marker.exists() {
        return Ok(());
    }
    if has_foreign_files(work_dir)? {
        advise(format!(
            "{} already had files in it, so it is not marked as a boot2deb work dir; \
             `boot2deb clean` will not remove it without --force",
            work_dir.display()
        ));
        return Ok(());
    }
    std::fs::write(
        &marker,
        "boot2deb work dir; `boot2deb clean` may remove this tree\n",
    )
    .map_err(|e| format!("failed to write {}: {e}", marker.display()))?;
    Ok(())
}

/// Whether `dir` has an entry that is not one of the `.boot2deb-*` files boot2deb keeps
/// at the top of a work dir.
fn has_foreign_files(dir: &Path) -> Result<bool, Box<dyn std::error::Error>> {
    let unreadable = |e| format!("failed to read {}: {e}", dir.display());
    for entry in std::fs::read_dir(dir).map_err(unreadable)? {
        let name = entry.map_err(unreadable)?.file_name();
        if !name.to_string_lossy().starts_with(".boot2deb-") {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Create `work_dir`, take it alone for a command that writes into it, and
/// [mark](mark_work_dir) it. Kept until the command has written everything, its records
/// included.
///
/// The mark comes after the lock, because a `clean` that this waited for removes it.
///
/// `json` says that stdout is an event stream, so a wait is reported on that stream.
pub(crate) fn lock_for_writing(work_dir: &Path, json: bool) -> Locked<LockFile> {
    let lock = lock_scratch(work_dir, json)?;
    mark_work_dir(work_dir)?;
    Ok(lock)
}

/// Take `work_dir` alone without stamping it, for a scratch tree that `clean` finds by
/// its place under the config root rather than by its stamp.
pub(crate) fn lock_scratch(work_dir: &Path, json: bool) -> Locked<LockFile> {
    Ok(LockFile::exclusive(&work_dir.join(WORK_DIR_LOCK), || {
        waiting(
            json,
            format!(
                "waiting for another boot2deb command to finish with {}",
                work_dir.display()
            ),
        )
    })?)
}

/// Share `work_dir` with other readers, for a command that reads what a build published
/// there. No build replaces the files while it does.
///
/// `None` for a directory with neither a stamp nor a lock file, which is one no build
/// writes into: it does not exist, or it is somewhere an operator copied artifacts to.
/// Nothing is created there.
/// `None` as well where no command has locked the directory yet and this user cannot
/// create the lock file, which is how one account reads what another one built.
pub(crate) fn lock_for_reading(work_dir: &Path) -> Locked<Option<LockFile>> {
    let path = work_dir.join(WORK_DIR_LOCK);
    if !work_dir.join(WORK_DIR_MARKER).exists() && !path.exists() {
        return Ok(None);
    }
    match share(work_dir) {
        Ok(lock) => Ok(Some(lock)),
        Err(_) if !path.exists() => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Take the lock on `work_dir` together with other readers.
fn share(work_dir: &Path) -> Result<LockFile, EngineError> {
    LockFile::shared(&work_dir.join(WORK_DIR_LOCK), || {
        // No reader prints an event stream, so a wait is a line on stderr.
        waiting(
            false,
            format!(
                "waiting for the boot2deb command that is writing {}",
                work_dir.display()
            ),
        )
    })
}

/// Create `work_dir` and [mark](mark_work_dir) it, for a command that reads what a build
/// published and has scratch files of its own beside it. `reading` is what
/// [`lock_for_reading`] returned to that command. The directory is shared from here on
/// even if there was nothing to lock then.
pub(crate) fn lock_for_scratch(work_dir: &Path, reading: Option<LockFile>) -> Locked<LockFile> {
    let reading = match reading {
        Some(lock) => lock,
        None => share(work_dir)?,
    };
    mark_work_dir(work_dir)?;
    Ok(reading)
}

/// The lock a `try` run has on the `try` directory it boots in.
const TRIAL_LOCK: &str = ".lock";

/// Take the `try` directory of a work dir alone. The disk a run boots and the guest kernel
/// it keeps have fixed paths, so a second run waits. The caller shares the work dir
/// already, from [`lock_for_scratch`].
pub(crate) fn lock_trial(try_dir: &Path) -> Locked<LockFile> {
    Ok(LockFile::exclusive(&try_dir.join(TRIAL_LOCK), || {
        waiting(
            false,
            format!(
                "waiting for another `boot2deb try` to finish with {}",
                try_dir.display()
            ),
        )
    })?)
}

/// Create `work_dir`, share it with every other open session, and [mark](mark_work_dir) it. Only `clean`
/// waits for this, so a session can be opened during a build.
pub(crate) fn open_session(work_dir: &Path) -> Locked<LockFile> {
    let lock = LockFile::shared(&work_dir.join(SESSION_LOCK), || {
        waiting(
            false,
            format!(
                "waiting for `boot2deb clean` to finish with {}",
                work_dir.display()
            ),
        )
    })?;
    mark_work_dir(work_dir)?;
    Ok(lock)
}

/// A work dir that nothing else is using, for as long as this value exists. `clean`
/// removes parts of it, or all of it with [`remove`](Self::remove).
#[derive(Debug)]
pub(crate) struct Removal {
    dir: PathBuf,
    _work: LockFile,
    _sessions: LockFile,
}

/// Take `work_dir` alone, from builds, readers and sessions alike, to remove what is in it.
///
/// `None` for a directory that no command locks, since it has neither a stamp nor a lock
/// file, and for one that another `clean` removed during the wait.
pub(crate) fn lock_for_removal(work_dir: &Path) -> Locked<Option<Removal>> {
    if ![WORK_DIR_MARKER, WORK_DIR_LOCK]
        .iter()
        .any(|name| work_dir.join(name).exists())
    {
        return Ok(None);
    }
    let work = lock_scratch(work_dir, false)?;
    let sessions = LockFile::exclusive(&work_dir.join(SESSION_LOCK), || {
        waiting(
            false,
            format!(
                "waiting for the open `boot2deb shell` sessions in {} to end",
                work_dir.display()
            ),
        )
    })?;
    let removal = Removal {
        dir: work_dir.to_path_buf(),
        _work: work,
        _sessions: sessions,
    };
    if removal.contents()?.is_empty() && !work_dir.join(WORK_DIR_MARKER).exists() {
        removal.remove()?;
        return Ok(None);
    }
    Ok(Some(removal))
}

impl Removal {
    /// The work dir this is for.
    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// Everything in the directory except the stamp and the lock files.
    fn contents(&self) -> Result<Vec<PathBuf>, Box<dyn std::error::Error>> {
        let failed = |e| format!("failed to read {}: {e}", self.dir.display());
        let mut found = Vec::new();
        for entry in std::fs::read_dir(&self.dir).map_err(failed)? {
            let entry = entry.map_err(failed)?;
            let own = [WORK_DIR_MARKER, WORK_DIR_LOCK, SESSION_LOCK]
                .iter()
                .any(|name| entry.file_name() == *name);
            if !own {
                found.push(entry.path());
            }
        }
        found.sort();
        Ok(found)
    }

    /// Remove the whole directory.
    ///
    /// The contents go first and the lock files last. A removal that stops partway
    /// therefore leaves a stamped directory, which the next `clean` accepts. A command
    /// that waited on a lock file finds that it is gone and creates the directory again
    /// ([`boot2deb_engine::lockfile`]).
    pub(crate) fn remove(self) -> Result<(), Box<dyn std::error::Error>> {
        for path in self.contents()? {
            reclaim_tree(&path, PublicationLock::Keep)?;
        }
        for name in [WORK_DIR_MARKER, SESSION_LOCK, WORK_DIR_LOCK] {
            let path = self.dir.join(name);
            match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(format!("failed to remove {}: {e}", path.display()).into());
                }
                _ => {}
            }
        }
        // Not empty when a command started using it since. It is that command's now.
        match std::fs::remove_dir(&self.dir) {
            Err(e)
                if !matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
                ) =>
            {
                Err(format!("failed to remove {}: {e}", self.dir.display()).into())
            }
            _ => Ok(()),
        }
    }
}

/// The removal guard: `Ok` when `clean` may remove (within) `work_dir` —
/// it is stamped with the [`WORK_DIR_MARKER`], the caller forced it, or it does
/// not exist (the removal loop then just reports it absent). `Err` contains the
/// refusal message.
pub(crate) fn check_work_dir_removable(work_dir: &Path, force: bool) -> Result<(), String> {
    if force || !work_dir.exists() || work_dir.join(WORK_DIR_MARKER).exists() {
        return Ok(());
    }
    Err(format!(
        "refusing to remove {}: not stamped as a boot2deb work dir (no {WORK_DIR_MARKER} marker); \
         re-check --work-dir, or pass --force to remove it anyway",
        work_dir.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_work_dir_follows_the_config_root() {
        // The failure this guards is a split state tree: every durable cache is
        // `<root>/cache/...`, so a CWD-relative scratch default would make `build`
        // start a fresh compile beside the cached one, and `why-rebuild`/`clean`
        // report an existing tree absent.
        let tmp = tempfile::tempdir().unwrap();
        let root = ConfigRoot::new(tmp.path());
        assert_eq!(
            &*WorkDir::of(&root, "turing-rk1/forky", None),
            tmp.path().join("build/turing-rk1/forky")
        );
        // An explicit --work-dir is the operator naming a path, so it keeps the
        // ordinary CWD-relative meaning — and comes out absolute either way.
        let explicit = WorkDir::of(&root, "turing-rk1/forky", Some(PathBuf::from("scratch")));
        assert!(explicit.is_absolute());
        assert_eq!(*explicit, *std::env::current_dir().unwrap().join("scratch"));
    }

    #[test]
    fn clean_guard_requires_the_ownership_stamp() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("not-a-work-dir");
        std::fs::create_dir_all(&dir).unwrap();
        // An unmarked existing directory is refused: a mistyped
        // --work-dir must not become a recursive delete.
        let err = check_work_dir_removable(&dir, false).unwrap_err();
        assert!(err.contains("refusing to remove"), "{err}");
        assert!(err.contains(WORK_DIR_MARKER), "{err}");
        // --force overrides.
        assert!(check_work_dir_removable(&dir, true).is_ok());
        // A dir `build` stamped is removable without force.
        mark_work_dir(&dir).unwrap();
        assert!(check_work_dir_removable(&dir, false).is_ok());
        // An absent dir passes; the removal loop reports it absent and skips.
        assert!(check_work_dir_removable(&tmp.path().join("missing"), false).is_ok());
    }

    #[test]
    fn a_directory_with_files_of_its_own_is_never_stamped() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("home");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("thesis.tex"), "").unwrap();
        mark_work_dir(&dir).unwrap();
        assert!(check_work_dir_removable(&dir, false).is_err());

        // A lock file of boot2deb's own does not make a new work dir somebody else's.
        let locked = tmp.path().join("work");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join(".boot2deb-lock"), "").unwrap();
        mark_work_dir(&locked).unwrap();
        assert!(check_work_dir_removable(&locked, false).is_ok());
        // Nor does what a build put there take the stamp away.
        std::fs::create_dir(locked.join("artifacts")).unwrap();
        mark_work_dir(&locked).unwrap();
        assert!(check_work_dir_removable(&locked, false).is_ok());
    }

    #[test]
    fn mark_work_dir_creates_and_stamps_idempotently() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("work");
        // Creates the directory and the marker in one step...
        mark_work_dir(&dir).unwrap();
        assert!(dir.join(WORK_DIR_MARKER).is_file());
        // ...and re-stamping an already-marked dir is a no-op, not an error.
        mark_work_dir(&dir).unwrap();
        assert!(dir.join(WORK_DIR_MARKER).is_file());
    }

    /// Whether another command could take `name` in `work_dir` alone right now.
    fn free(work_dir: &Path, name: &str) -> bool {
        LockFile::try_exclusive(&work_dir.join(name))
            .unwrap()
            .is_some()
    }

    #[test]
    fn a_writer_has_the_work_dir_alone_and_a_session_opens_beside_it() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("work");
        let writing = lock_for_writing(&dir, false).unwrap();
        assert!(dir.join(WORK_DIR_MARKER).is_file());
        assert!(!free(&dir, WORK_DIR_LOCK));
        // Neither waits: a session opens during a build, and a second one beside it.
        let sessions = (open_session(&dir).unwrap(), open_session(&dir).unwrap());
        assert!(!free(&dir, SESSION_LOCK));
        drop((writing, sessions));
        assert!(free(&dir, WORK_DIR_LOCK));
        assert!(free(&dir, SESSION_LOCK));
    }

    #[test]
    fn readers_share_a_work_dir_and_leave_no_file_in_one_that_is_not() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("work");
        assert!(lock_for_reading(&dir).unwrap().is_none());
        assert!(!dir.exists());
        std::fs::create_dir(&dir).unwrap();
        assert!(lock_for_reading(&dir).unwrap().is_none());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);

        // An operator's own directory that a build writes into has no stamp, only the lock.
        std::fs::write(dir.join("notes"), "").unwrap();
        drop(lock_for_writing(&dir, false).unwrap());
        assert!(!dir.join(WORK_DIR_MARKER).exists());
        let one = lock_for_reading(&dir).unwrap().unwrap();
        let two = lock_for_reading(&dir).unwrap().unwrap();
        assert!(!free(&dir, WORK_DIR_LOCK));
        drop((one, two));
        assert!(free(&dir, WORK_DIR_LOCK));
    }

    #[test]
    fn a_build_that_waited_for_a_clean_gets_a_stamped_work_dir_of_its_own() {
        // `clean` removes the directory with the lock file in it. The build waiting on
        // that file has to end up with the lock on the directory as it is afterwards.
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("work");
        drop(lock_for_writing(&dir, false).unwrap());
        std::fs::create_dir(dir.join("artifacts")).unwrap();
        let removal = lock_for_removal(&dir).unwrap().unwrap();
        std::thread::scope(|s| {
            let build = s.spawn(|| lock_for_writing(&dir, false).map_err(|e| e.to_string()));
            // Long enough for the build to be waiting. If it is not, it takes the lock
            // after the removal, and the assertions are the same.
            std::thread::sleep(std::time::Duration::from_millis(100));
            removal.remove().unwrap();
            let _lock = build.join().unwrap().unwrap();
            assert!(dir.join(WORK_DIR_MARKER).is_file());
            assert!(!dir.join("artifacts").exists());
            assert!(!free(&dir, WORK_DIR_LOCK));
        });
    }

    #[test]
    fn a_removal_waits_for_no_directory_that_nothing_locks() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(lock_for_removal(&tmp.path().join("missing"))
            .unwrap()
            .is_none());
        let plain = tmp.path().join("plain");
        std::fs::create_dir(&plain).unwrap();
        assert!(lock_for_removal(&plain).unwrap().is_none());
        assert_eq!(std::fs::read_dir(&plain).unwrap().count(), 0);
        // What another `clean` leaves if this one recreated the lock files after it.
        let vacated = tmp.path().join("vacated");
        drop(lock_scratch(&vacated, false).unwrap());
        assert!(lock_for_removal(&vacated).unwrap().is_none());
        assert!(!vacated.exists());
    }
}
