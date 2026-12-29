//! The artifact inventory's file side: reading and writing `<stem>.artifacts.toml`,
//! hashing what a stage publishes into it, and holding what a consumer reads to it.
//!
//! The document and its rules are [`boot2deb_core::inventory`]'s. The side effects are
//! here: the atomic write, and the hash of every file on the way in and
//! out. A consumer never takes a file because of its name. It takes the entry for the
//! stage that publishes it, and checks the entry against the lock it is acting on. It
//! then checks the file's bytes against the digest the entry records.

use boot2deb_core::hex::short;
use boot2deb_core::inventory::{DiskDigest, Inventory, InventoryFile, Stage, StageEntry};
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// The inventory beside `stem`'s artifacts in `out_dir`; empty when none has been written.
pub(crate) fn load(out_dir: &Path, stem: &str) -> Result<Inventory> {
    let path = out_dir.join(boot2deb_core::inventory::inventory_name(stem));
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(Inventory::from_toml_str(
            &text,
            &path.display().to_string(),
        )?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Inventory::default()),
        Err(e) => Err(format!("cannot read {} ({e})", path.display()).into()),
    }
}

/// Write `inventory` in place of `stem`'s, atomically, so a reader never sees half of
/// one.
pub(crate) fn save(out_dir: &Path, stem: &str, inventory: &Inventory) -> Result<()> {
    let path = out_dir.join(boot2deb_core::inventory::inventory_name(stem));
    boot2deb_engine::publish::write(&path, inventory.to_toml()?.as_bytes())?;
    Ok(())
}

/// Drop `stage`'s entry and write the inventory back: the stage has started, so nothing
/// it published before is current until it finishes again.
pub(crate) fn begin(out_dir: &Path, stem: &str, stage: Stage) -> Result<()> {
    let mut inventory = load(out_dir, stem)?;
    if inventory.entry(stage).is_some() {
        inventory.remove(stage);
        save(out_dir, stem, &inventory)?;
    }
    Ok(())
}

/// Record `entry`, replacing its stage's previous one, and write the inventory back. Then
/// delete the packages the stage published before.
///
/// A package that another point's inventory in `out_dir` lists stays.
pub(crate) fn publish(out_dir: &Path, stem: &str, entry: StageEntry) -> Result<()> {
    let mut inventory = load(out_dir, stem)?;
    let stage = entry.stage;
    inventory.put(entry);
    let old = inventory.take_superseded(stage);
    save(out_dir, stem, &inventory)?;
    if old.is_empty() {
        return Ok(());
    }
    let others = other_inventories(out_dir, stem)?;
    for file in old {
        // A name with a directory in it is not one this command wrote.
        let bare = boot2deb_core::names::bare_file_name(&file).is_ok();
        if bare && !others.iter().any(|o| o.artifact_names().any(|n| n == file)) {
            let path = out_dir.join(&file);
            match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(format!("cannot remove {} ({e})", path.display()).into())
                }
                _ => {}
            }
        }
    }
    Ok(())
}

/// The inventories in `out_dir` other than `stem`'s. Points share a directory where
/// `--out-dir` or `--work-dir` gives them the same one.
fn other_inventories(out_dir: &Path, stem: &str) -> Result<Vec<Inventory>> {
    let suffix = boot2deb_core::inventory::inventory_name("");
    let entries = std::fs::read_dir(out_dir)
        .map_err(|e| format!("cannot read {} ({e})", out_dir.display()))?;
    let mut others = Vec::new();
    for entry in entries {
        let name = entry
            .map_err(|e| format!("cannot read {} ({e})", out_dir.display()))?
            .file_name();
        let other = name.to_str().and_then(|n| n.strip_suffix(&suffix));
        if let Some(other) = other.filter(|other| *other != stem) {
            others.push(load(out_dir, other)?);
        }
    }
    Ok(others)
}

/// The files this run has hashed, each as it was then.
static HASHED: Mutex<BTreeMap<PathBuf, (Stamp, String)>> = Mutex::new(BTreeMap::new());

/// The smallest file worth remembering. A smaller one is hashed again in under a
/// millisecond.
const REMEMBERED_BYTES: u64 = 1 << 20;

/// How coarse a filesystem's clock can be. Two writes this close together can leave a file
/// with one change time.
const CLOCK_TICK: Duration = Duration::from_millis(20);

/// What a file's record says about its bytes. Every write moves the change time, and no
/// program can set it back.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Stamp {
    device: u64,
    inode: u64,
    bytes: u64,
    changed: (i64, i64),
}

impl Stamp {
    /// The stamp of the file at `path` now.
    fn of(path: &Path) -> Result<Self> {
        let meta =
            std::fs::metadata(path).map_err(|e| format!("cannot read {} ({e})", path.display()))?;
        Ok(Stamp {
            device: meta.dev(),
            inode: meta.ino(),
            bytes: meta.len(),
            changed: (meta.ctime(), meta.ctime_nsec()),
        })
    }

    /// Wait until a write from now on would give the file another change time.
    fn settle(&self) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let changed = Duration::new(
            u64::try_from(self.changed.0).unwrap_or(0),
            u32::try_from(self.changed.1).unwrap_or(0),
        );
        if now.saturating_sub(changed) < CLOCK_TICK {
            std::thread::sleep(CLOCK_TICK);
        }
    }
}

/// The byte length and lowercase-hex sha256 of the file at `path`.
///
/// A build publishes a multi-gigabyte file, records it, checks it before the next stage
/// reads it, and records it again in the provenance manifest. The file is read once for
/// all of these, as long as its stamp says nothing has written to it since. The record ends with the
/// process: a later command trusts nothing an earlier one hashed.
pub(crate) fn digest(path: &Path) -> Result<(u64, String)> {
    let stamp = Stamp::of(path)?;
    if let Some((hashed, sha256)) = lock_hashed().get(path) {
        if *hashed == stamp {
            return Ok((stamp.bytes, sha256.clone()));
        }
    }
    let (bytes, sha256) = boot2deb_engine::blobs::sha256_file(path)?;
    if Stamp::of(path)? == stamp {
        remember(path, stamp, &sha256);
    }
    Ok((bytes, sha256))
}

/// Record that the engine wrote `bytes` bytes with this `sha256` to `path`, so that
/// [`digest`] need not read them back.
pub(crate) fn known(path: &Path, bytes: u64, sha256: &str) -> Result<()> {
    let stamp = Stamp::of(path)?;
    if stamp.bytes == bytes {
        remember(path, stamp, sha256);
    }
    Ok(())
}

/// Keep the digest of the file `stamp` describes.
fn remember(path: &Path, stamp: Stamp, sha256: &str) {
    if stamp.bytes >= REMEMBERED_BYTES {
        stamp.settle();
        lock_hashed().insert(path.to_path_buf(), (stamp, sha256.to_string()));
    }
}

/// The record itself. Another thread's panic leaves it whole, since every change to it is
/// one insertion.
fn lock_hashed() -> MutexGuard<'static, BTreeMap<PathBuf, (Stamp, String)>> {
    HASHED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `path` as an inventory row under `role`: its file name, size and sha256.
pub(crate) fn hashed(path: &Path, role: &str) -> Result<InventoryFile> {
    let (size, sha256) = digest(path)?;
    Ok(InventoryFile {
        role: role.to_string(),
        file: file_name(path)?,
        size,
        sha256,
        disk: None,
    })
}

/// A disk image as an inventory row: hashed as stored, with the disk it contains.
pub(crate) fn hashed_disk(path: &Path, role: &str, disk: DiskDigest) -> Result<InventoryFile> {
    Ok(InventoryFile {
        disk: Some(disk),
        ..hashed(path, role)?
    })
}

/// The entry `stage` published for the lock whose digest is `lock_sha256`.
///
/// # Errors
///
/// When there is no entry, naming the stage to run; when the entry is another lock's,
/// saying so.
pub(crate) fn current<'a>(
    inventory: &'a Inventory,
    stage: Stage,
    lock_sha256: &str,
    out_dir: &Path,
    recipe: &str,
) -> Result<&'a StageEntry> {
    let entry = inventory.entry(stage).ok_or_else(|| {
        format!(
            "no {} artifacts in {} are recorded as current: none has been published, or \
             its last run did not finish — run `boot2deb build {recipe} --stage {}`",
            stage.as_str(),
            out_dir.display(),
            stage.as_str()
        )
    })?;
    entry.of_lock(lock_sha256)?;
    Ok(entry)
}

/// The row of `entry` under the role `name`.
///
/// # Errors
///
/// When the stage published no such file.
pub(crate) fn listed<'a>(entry: &'a StageEntry, name: &str) -> Result<&'a InventoryFile> {
    entry.file(name).ok_or_else(|| {
        format!(
            "the {} stage's inventory entry lists no {name} — rebuild it",
            entry.stage.as_str()
        )
        .into()
    })
}

/// `file`'s path in `out_dir`, once its bytes are the ones the inventory records.
///
/// Hashes the whole file, unless this run has already ([`digest`]). For a multi-gigabyte
/// container that is seconds of reading, which is the price of not trusting a name.
///
/// # Errors
///
/// When the file is missing, is not a regular file, or its size or digest differs from
/// the record.
pub(crate) fn verified(out_dir: &Path, file: &InventoryFile) -> Result<PathBuf> {
    let path = present(out_dir, file)?;
    let (_, sha256) = digest(&path)?;
    if sha256 != file.sha256 {
        return Err(format!(
            "{} is not the file its build recorded (sha256 {}, recorded {}) — it was \
             changed after the build; rebuild",
            path.display(),
            short(&sha256),
            short(&file.sha256)
        )
        .into());
    }
    Ok(path)
}

/// `file`'s path in `out_dir`, once it is a regular file of the recorded size. For a
/// consumer that hashes the bytes as it reads them, and compares the digest itself.
///
/// # Errors
///
/// When the file is missing, is not a regular file, or its size differs from the record.
pub(crate) fn present(out_dir: &Path, file: &InventoryFile) -> Result<PathBuf> {
    let path = out_dir.join(&file.file);
    let meta = std::fs::symlink_metadata(&path).map_err(|e| {
        format!(
            "{} is recorded as a current artifact but cannot be read ({e}) — rebuild",
            path.display()
        )
    })?;
    if !meta.file_type().is_file() {
        return Err(format!(
            "{} is recorded as a current artifact but is not a regular file",
            path.display()
        )
        .into());
    }
    if meta.len() != file.size {
        return Err(format!(
            "{} is {} bytes, and its build recorded {} — it was changed after the build; \
             rebuild",
            path.display(),
            meta.len(),
            file.size
        )
        .into());
    }
    Ok(path)
}

/// The final component of `path`, as the inventory and the provenance record name files.
///
/// Both are read back to find the file again, so a name that is not UTF-8 is an error here.
/// [`publish::file_name`](boot2deb_engine::publish::file_name) is the one for a message.
pub(crate) fn file_name(path: &Path) -> Result<String> {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(str::to_string)
        .ok_or_else(|| format!("{} has no UTF-8 file name", path.display()).into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use boot2deb_core::inventory::role;

    fn entry(lock: &str, artifacts: Vec<InventoryFile>) -> StageEntry {
        StageEntry::published(Stage::Rootfs, lock, "2026-11-21T00:00:00Z", artifacts)
    }

    /// A stage's start drops its entry from disk, its finish writes it back, and the
    /// document reads back as written.
    #[test]
    fn a_stage_entry_is_absent_while_the_stage_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let tar = tmp.path().join("p-rootfs.tar");
        std::fs::write(&tar, b"tar bytes").unwrap();
        publish(
            tmp.path(),
            "p",
            entry("l", vec![hashed(&tar, role::ROOTFS_TAR).unwrap()]),
        )
        .unwrap();
        assert!(load(tmp.path(), "p")
            .unwrap()
            .entry(Stage::Rootfs)
            .is_some());
        begin(tmp.path(), "p", Stage::Rootfs).unwrap();
        assert!(load(tmp.path(), "p")
            .unwrap()
            .entry(Stage::Rootfs)
            .is_none());
        assert_eq!(load(tmp.path(), "absent").unwrap(), Inventory::default());
    }

    /// A stage that publishes a new version of a package removes the old one, also when a
    /// run failed between them. It leaves what another point in the directory lists, what
    /// another stage published, and a disk image.
    #[test]
    fn a_new_package_replaces_the_one_before_it() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let row = |name: &str, role: &str| {
            let path = dir.join(name);
            std::fs::write(&path, name).unwrap();
            hashed(&path, role).unwrap()
        };
        let of = |stage, rows| StageEntry::published(stage, "l", "2026-11-21T00:00:00Z", rows);
        let deb = |name: &str| row(name, role::PACKAGE);
        let here = |name: &str| dir.join(name).exists();

        let kernel = vec![deb("linux_1.deb"), deb("shared_1.deb")];
        publish(dir, "other", of(Stage::Kernel, vec![deb("shared_1.deb")])).unwrap();
        publish(dir, "p", of(Stage::Kernel, kernel)).unwrap();
        publish(dir, "p", of(Stage::Kmod, vec![deb("kmod_1.deb")])).unwrap();
        publish(dir, "p", of(Stage::Image, vec![row("p.img", "image")])).unwrap();

        // The run that fails leaves what was there.
        begin(dir, "p", Stage::Kernel).unwrap();
        begin(dir, "p", Stage::Kmod).unwrap();
        assert!(here("linux_1.deb"));

        begin(dir, "p", Stage::Kernel).unwrap();
        publish(dir, "p", of(Stage::Kernel, vec![deb("linux_2.deb")])).unwrap();
        assert!(!here("linux_1.deb") && here("linux_2.deb"));
        assert!(here("shared_1.deb"), "another point lists it");
        assert!(here("kmod_1.deb"), "the kmod stage has not published again");

        publish(dir, "p", of(Stage::Kmod, vec![deb("kmod_1.deb")])).unwrap();
        assert!(here("kmod_1.deb"), "the newest entry lists it");
        publish(dir, "p", of(Stage::Image, vec![])).unwrap();
        assert!(here("p.img"), "only packages are removed");
        assert!(load(dir, "p").unwrap().superseded.is_empty());
    }

    /// A consumer gets a file only when it is the recorded bytes: a changed one, a
    /// swapped one of the same size, a missing one, and a symlink in its place are each
    /// refused.
    #[test]
    fn a_recorded_file_is_taken_only_as_recorded() {
        let tmp = tempfile::tempdir().unwrap();
        let tar = tmp.path().join("p-rootfs.tar");
        std::fs::write(&tar, b"tar bytes").unwrap();
        let row = hashed(&tar, role::ROOTFS_TAR).unwrap();
        assert_eq!(verified(tmp.path(), &row).unwrap(), tar);

        std::fs::write(&tar, b"tar BYTES").unwrap();
        assert!(verified(tmp.path(), &row)
            .unwrap_err()
            .to_string()
            .contains("changed after the build"));
        assert!(
            present(tmp.path(), &row).is_ok(),
            "same size passes presence"
        );

        std::fs::write(&tar, b"longer tar bytes").unwrap();
        assert!(present(tmp.path(), &row).is_err());

        std::fs::remove_file(&tar).unwrap();
        let other = tmp.path().join("elsewhere");
        std::fs::write(&other, b"tar bytes").unwrap();
        std::os::unix::fs::symlink(&other, &tar).unwrap();
        assert!(verified(tmp.path(), &row)
            .unwrap_err()
            .to_string()
            .contains("not a regular file"));
    }

    /// A file is hashed once for as long as nothing writes to it: a digest the engine
    /// returned is taken as given, and a write of the same length straight after, even one
    /// that puts the modification time back, is seen.
    #[test]
    fn a_digest_is_kept_until_the_file_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("p-rootfs.tar");
        let len = usize::try_from(REMEMBERED_BYTES).unwrap();
        std::fs::write(&path, vec![1; len]).unwrap();
        known(&path, REMEMBERED_BYTES, "from the engine").unwrap();
        assert_eq!(digest(&path).unwrap().1, "from the engine");

        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        std::os::unix::fs::FileExt::write_all_at(&file, &[2], 0).unwrap();
        file.set_modified(modified).unwrap();
        let changed = boot2deb_engine::blobs::sha256_file(&path).unwrap();
        assert_eq!(digest(&path).unwrap(), changed);

        // A length that is not the file's is not recorded.
        known(&path, REMEMBERED_BYTES + 1, "of another file").unwrap();
        assert_eq!(digest(&path).unwrap(), changed);
    }

    /// The current entry is the one for this lock; another lock's, or none, is an error
    /// naming the stage to run.
    #[test]
    fn only_the_current_locks_entry_is_current() {
        let mut inv = Inventory::default();
        let dir = Path::new("/out");
        let err = current(&inv, Stage::Rootfs, "l", dir, "b/f")
            .unwrap_err()
            .to_string();
        assert!(err.contains("--stage rootfs"), "{err}");
        inv.put(entry("old", vec![]));
        assert!(current(&inv, Stage::Rootfs, "new", dir, "b/f").is_err());
        assert!(current(&inv, Stage::Rootfs, "old", dir, "b/f").is_ok());
    }

    #[test]
    fn a_file_the_stage_did_not_list_is_named() {
        let entry = entry("l", vec![]);
        let err = listed(&entry, role::ROOTFS_TAR).unwrap_err().to_string();
        assert!(err.contains(role::ROOTFS_TAR), "{err}");
    }
}
