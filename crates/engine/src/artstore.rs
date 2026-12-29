//! Content-addressed store of build-node **output artifacts** (Tier 2).
//!
//! Tier 1 ([`crate::signature`]) caches a compile node's *source tree*, so a lock
//! bump does not silently reuse a stale checkout. It never caches the node's
//! *output*, so the expensive `make`/`dpkg-buildpackage` step re-runs on every build
//! (the ~30 min kernel cross-compile, the ~70 min qemu ffmpeg build).
//!
//! This store closes that gap. Each node's produced `.deb`s (and the u-boot raw
//! payloads) are kept under a directory keyed by the node's **output signature**.
//! That signature is the full set of inputs that determine the output, not just the
//! tree. On a signature hit `build` restores the files instead of recompiling. On a
//! miss it compiles and [`put`](ArtifactStore::put)s.
//!
//! A hit is sound because the key covers every output-affecting input. The store
//! lives outside any recipe work dir, so it outlives them and is shared across work
//! dirs. A rebuilt or freshly-cloned checkout restores rather than recompiles.
//! `clean --artifacts` prunes it to the entries some lock still uses
//! ([`entries`] is what that sweep reads), and the
//! `--all-caches` sweep of the tree it sits in empties it.
//!
//! An entry is a directory `<node>/<signature>/` that contains the artifact files plus a
//! `manifest.toml`. It is written atomically, assembled in a temp dir and renamed into
//! place, so a present entry is always complete.
//!
//! The store verifies itself, like [`crate::contentstore`]. The manifest records the size and
//! sha256 of each file, and a restore hashes the bytes that it delivers. An entry that is
//! unreadable, incomplete or altered is a **miss**, and the
//! [`put`](ArtifactStore::put) after the rebuild replaces it. That is the same fail-safe
//! bias as the signature stamps: a spurious miss only wastes time, and a spurious hit
//! ships a stale artifact.
//!
//! This is the signature-keyed restore half of Tier 2. The output-hash *early
//! cutoff* (skipping a dependent when a changed input reproduces a byte-identical
//! output) is a separate future addition that waits on byte-reproducible outputs
//! — it is not implemented here.

use crate::blobs::{copy_hashed, sha256_file, CopyError};
use crate::error::EngineError;
use crate::publish::{self, Staged};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::path::{Path, PathBuf};

/// One stored artifact: the role its producing node assigns it (e.g. `image_deb`,
/// `idbloader`, `deb`) and the file name it is stored and restored under. The role
/// lets a node reconstruct its typed artifact struct on restore. The file name is
/// the artifact's on-disk name (preserved so downstream stages see the names that a
/// fresh build produces).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredArtifact {
    /// The producing node's role for this file.
    pub role: String,
    /// The file's name (basename), shared by the store copy and the restored copy.
    pub file: String,
    /// The file's length in bytes.
    pub size: u64,
    /// The file's sha256, as 64 lowercase hex characters. A restore checks it.
    pub sha256: String,
}

impl StoredArtifact {
    /// Whether `file` is a bare name, so that joining it to a directory stays inside.
    fn has_bare_name(&self) -> bool {
        Path::new(&self.file).file_name() == Some(std::ffi::OsStr::new(&self.file))
    }
}

/// The `manifest.toml` beside a stored node output: which node + output signature
/// it is, and the ordered artifacts it contains. Serialized as TOML so a stale/foreign
/// entry simply fails to parse and is treated as a miss.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoreManifest {
    /// The build node (e.g. `kernel`, `userspace:mpp`, `ffmpeg`).
    node: String,
    /// The output signature this entry is keyed by.
    signature: String,
    /// The stored artifacts, in the order the producing node listed them.
    artifacts: Vec<StoredArtifact>,
}

impl StoreManifest {
    /// Whether every file in the entry directory `dir` has its recorded size.
    fn has_every_size(&self, dir: &Path) -> bool {
        self.artifacts.iter().all(|a| {
            std::fs::metadata(dir.join(&a.file))
                .is_ok_and(|meta| meta.is_file() && meta.len() == a.size)
        })
    }

    /// Whether every file in the entry directory `dir` has its recorded sha256. The sizes
    /// come first, so a truncated entry is refused with nothing read.
    fn verifies(&self, dir: &Path) -> bool {
        self.has_every_size(dir)
            && self.artifacts.iter().all(|a| {
                sha256_file(&dir.join(&a.file)).is_ok_and(|(_, sha256)| sha256 == a.sha256)
            })
    }
}

/// The address of one store entry: the producing node and the output signature it is
/// keyed by. Two keys name the same entry exactly when both fields match. A liveness
/// sweep relies on that to compare the keys a build would ask for against the keys
/// the store contains.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StoreKey {
    /// The build node (e.g. `kernel`, `userspace:mpp`, `kmod-fw:aic8800`).
    pub node: String,
    /// The node's output signature, in hex.
    pub signature: String,
}

/// One directory in the store, as [`entries`] finds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreEntry {
    /// The entry directory.
    pub dir: PathBuf,
    /// The key the entry's manifest records, or `None` when no restore can ever read
    /// it. That is a manifest that is missing or unparseable, or that records a
    /// signature other than the directory's name. [`ArtifactStore::restore`] treats
    /// such an entry as a miss, so it contains bytes nothing will read.
    pub key: Option<StoreKey>,
}

/// A content-addressed store of build-node output artifacts, one directory per
/// `(node, signature)` under a single root (`<root>/cache/artifacts`).
pub struct ArtifactStore {
    root: PathBuf,
}

impl ArtifactStore {
    /// Open the store rooted at `root`, creating it if needed.
    pub fn open(root: &Path) -> Result<ArtifactStore, EngineError> {
        std::fs::create_dir_all(root).map_err(|s| EngineError::io(root, s))?;
        Ok(ArtifactStore {
            root: root.to_path_buf(),
        })
    }

    /// Filesystem-safe directory component for a node name: `userspace:mpp` →
    /// `userspace-mpp`, so a `:` never appears in a path component.
    fn node_dir(&self, node: &str) -> PathBuf {
        self.root.join(node.replace(':', "-"))
    }

    /// The entry directory for one `(node, signature)`, present or not.
    fn entry_dir(&self, node: &str, signature: &str) -> PathBuf {
        self.node_dir(node).join(signature)
    }

    /// The manifest of `(node, signature)`, or `None` when no restore can use the entry:
    /// it is absent or unparseable, or it records another signature or a file name that
    /// is not bare.
    fn manifest(&self, node: &str, signature: &str) -> Option<StoreManifest> {
        let text =
            std::fs::read_to_string(self.entry_dir(node, signature).join("manifest.toml")).ok()?;
        toml::from_str::<StoreManifest>(&text).ok().filter(|man| {
            man.signature == signature && man.artifacts.iter().all(StoredArtifact::has_bare_name)
        })
    }

    /// Whether the store has an entry for `(node, signature)` with every file at its
    /// recorded size.
    ///
    /// It reads no contents, so it is cheap enough for a prediction such as
    /// `why-rebuild`. Only [`restore`](Self::restore) checks the hashes, so a build must
    /// act on what `restore` returns and never on this.
    pub fn has(&self, node: &str, signature: &str) -> bool {
        let dir = self.entry_dir(node, signature);
        self.manifest(node, signature)
            .is_some_and(|man| man.has_every_size(&dir))
    }

    /// Restore a stored `(node, signature)` output into the directory `dest`, returning the
    /// ordered `(role, restored-path)` list, or `None` on a miss.
    ///
    /// Files keep their stored names, matching the paths a fresh build would stage there.
    /// See [`restore_as`](Self::restore_as) for what a miss is.
    ///
    /// # Errors
    ///
    /// [`EngineError::Io`] when a file cannot be written to `dest`.
    pub fn restore(
        &self,
        node: &str,
        signature: &str,
        dest: &Path,
    ) -> Result<Option<Vec<(String, PathBuf)>>, EngineError> {
        std::fs::create_dir_all(dest).map_err(|s| EngineError::io(dest, s))?;
        let to = |a: &StoredArtifact| Some(dest.join(&a.file));
        Ok(self
            .restore_as(node, signature, to)?
            .map(|files| files.into_iter().map(|(a, path)| (a.role, path)).collect()))
    }

    /// Restore a stored `(node, signature)` output, each file to the path `to` gives it.
    /// Returns the ordered files with those paths, or `None` on a miss.
    ///
    /// An entry is a **miss** in any of these cases, so the caller rebuilds:
    ///
    /// - Its manifest is unreadable.
    /// - Its recorded signature does not match.
    /// - `to` gives one of its files no path, since it is not the caller's.
    /// - One of its files is missing, or cannot be read.
    /// - The sha256 of one of its files is not the recorded one.
    ///
    /// Each copy is hashed as it is written, to a temporary name. Nothing appears at a
    /// final path until every file has verified, so a damaged entry restores none of its
    /// artifacts.
    ///
    /// # Errors
    ///
    /// [`EngineError::Io`] when a file cannot be written.
    pub fn restore_as(
        &self,
        node: &str,
        signature: &str,
        to: impl Fn(&StoredArtifact) -> Option<PathBuf>,
    ) -> Result<Option<Vec<(StoredArtifact, PathBuf)>>, EngineError> {
        let dir = self.entry_dir(node, signature);
        let Some(man) = self.manifest(node, signature) else {
            return Ok(None);
        };
        // Dropping the copies, on a miss or an error, removes them.
        let mut copies = Vec::with_capacity(man.artifacts.len());
        for a in man.artifacts {
            let Some(dest) = to(&a) else {
                return Ok(None);
            };
            let staged = Staged::beside(&dest);
            match deliver(&dir.join(&a.file), &staged)? {
                Some((_, sha256)) if sha256 == a.sha256 => copies.push((a, staged)),
                _ => return Ok(None),
            }
        }
        let mut restored = Vec::with_capacity(copies.len());
        for (a, staged) in copies {
            let path = staged.dest().to_path_buf();
            staged.publish()?;
            restored.push((a, path));
        }
        Ok(Some(restored))
    }

    /// Store `artifacts` (role, source-file pairs) under `(node, signature)`.
    ///
    /// Atomic: the files + manifest are assembled in a uniquely-named sibling temp
    /// dir and renamed into place, so a present entry directory is always complete.
    ///
    /// An entry that exists and still verifies is kept, since any sound entry of one
    /// signature is equivalent. That is an idempotent rebuild, or a concurrent build that
    /// won the rename race. An entry that does not verify, or that lists other roles, is
    /// replaced. A damaged one then costs one rebuild and not one per build.
    ///
    /// # Errors
    ///
    /// [`EngineError::Io`] when a source cannot be read or the entry cannot be written.
    pub fn put(
        &self,
        node: &str,
        signature: &str,
        artifacts: &[(&str, &Path)],
    ) -> Result<(), EngineError> {
        let kept = self.manifest(node, signature).is_some_and(|man| {
            let stored = man.artifacts.iter().map(|a| a.role.as_str());
            stored.eq(artifacts.iter().map(|(role, _)| *role))
                && man.verifies(&self.entry_dir(node, signature))
        });
        if kept {
            return Ok(());
        }
        self.replace(node, signature, artifacts)
    }

    /// [`put`](Self::put), replacing an entry that is sound as well. For a caller that was
    /// asked to rebuild what the store has.
    ///
    /// # Errors
    ///
    /// As [`put`](Self::put).
    pub fn replace(
        &self,
        node: &str,
        signature: &str,
        artifacts: &[(&str, &Path)],
    ) -> Result<(), EngineError> {
        let node_dir = self.node_dir(node);
        std::fs::create_dir_all(&node_dir).map_err(|s| EngineError::io(&node_dir, s))?;
        // The writer clears what a killed one left, so a run that only reads walks nothing.
        crate::gc::sweep_stale_temps(&self.root);
        let entry = self.entry_dir(node, signature);
        let staged = Staged::beside(&entry);
        assemble(staged.path(), node, signature, artifacts)?;
        match staged.publish_dir() {
            // Lost the race to a concurrent put of the same key. Theirs is equivalent.
            Err(_)
                if self
                    .manifest(node, signature)
                    .is_some_and(|man| man.verifies(&entry)) =>
            {
                Ok(())
            }
            published => published,
        }
    }
}

/// Write a whole entry, files and manifest, into the new directory `dir` and sync it.
fn assemble(
    dir: &Path,
    node: &str,
    signature: &str,
    artifacts: &[(&str, &Path)],
) -> Result<(), EngineError> {
    std::fs::create_dir_all(dir).map_err(|s| EngineError::io(dir, s))?;
    let mut entries = Vec::with_capacity(artifacts.len());
    for (role, src) in artifacts {
        let file = publish::file_name(src);
        let (size, sha256) = publish::copy(src, &dir.join(&file))?;
        entries.push(StoredArtifact {
            role: role.to_string(),
            file,
            size,
            sha256,
        });
    }
    let man = StoreManifest {
        node: node.to_string(),
        signature: signature.to_string(),
        artifacts: entries,
    };
    let text = toml::to_string(&man).map_err(|e| EngineError::io(dir, std::io::Error::other(e)))?;
    publish::write(&dir.join("manifest.toml"), text.as_bytes())
}

/// Copy the stored file `src` to the temporary `staged` and return its size and sha256.
///
/// `None` is a source that cannot be read, which to the store is a missing file. An
/// error is always about the copy: a full disk must not look like a cache miss.
fn deliver(src: &Path, staged: &Staged) -> Result<Option<(u64, String)>, EngineError> {
    let Ok(from) = std::fs::File::open(src) else {
        return Ok(None);
    };
    match copy_hashed::<Sha256>(from, staged.create(0o666)?) {
        Ok(digest) => Ok(Some(digest)),
        Err(CopyError::Read(_)) => Ok(None),
        Err(e) => Err(e.at(src, staged.path())),
    }
}

/// Every entry directory the store rooted at `root` contains, sorted by path, with the
/// key each one's manifest records.
///
/// A read of the store and nothing else. It neither creates the store nor clears
/// abandoned temporaries, so a `--dry-run` that lists it
/// changes nothing.
///
/// The node name is read back from the manifest rather than from the directory. The
/// directory name is the path-safe form of it (`:` becomes `-`), which does not
/// invert. An in-flight or abandoned `put` temp is not an entry and is never listed.
/// The store's own sweep is responsible for those ([`crate::gc`]), and a concurrent build's temp is
/// not garbage.
///
/// # Errors
///
/// A store directory that exists and cannot be listed. An absent store has no
/// entries.
pub fn entries(root: &Path) -> Result<Vec<StoreEntry>, EngineError> {
    let mut out = Vec::new();
    for node_dir in list_dirs(root)? {
        for dir in list_dirs(&node_dir)? {
            let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            let key = std::fs::read_to_string(dir.join("manifest.toml"))
                .ok()
                .and_then(|text| toml::from_str::<StoreManifest>(&text).ok())
                .filter(|man| man.signature == name)
                .map(|man| StoreKey {
                    node: man.node,
                    signature: man.signature,
                });
            out.push(StoreEntry { dir, key });
        }
    }
    out.sort_by(|a, b| a.dir.cmp(&b.dir));
    Ok(out)
}

/// The subdirectories of `dir`, unsorted. An absent `dir` has none, and a file in it
/// is not an entry of the store's layout, so it is skipped rather than reported.
fn list_dirs(dir: &Path) -> Result<Vec<PathBuf>, EngineError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(EngineError::io(dir, e)),
    };
    let mut out = Vec::new();
    for entry in entries {
        let path = entry.map_err(|e| EngineError::io(dir, e))?.path();
        if path.is_dir() {
            out.push(path);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_lists_every_stored_key_and_names_the_unreadable_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ArtifactStore::open(tmp.path()).unwrap();
        let src = write(tmp.path(), "a.deb", b"x");
        store.put("kernel", "sigA", &[("deb", &src)]).unwrap();
        store
            .put("userspace:librga", "sigB", &[("deb", &src)])
            .unwrap();
        // An entry whose manifest went missing can never restore, so it is listed
        // without a key rather than hidden.
        std::fs::create_dir_all(tmp.path().join("ffmpeg/sigC")).unwrap();
        // A `put` temp belongs to the store's own sweep, never to a liveness decision.
        std::fs::create_dir_all(tmp.path().join("kernel/.sigD.1234.0.partial")).unwrap();

        let entries = entries(tmp.path()).unwrap();
        let keys: Vec<Option<(&str, &str)>> = entries
            .iter()
            .map(|e| {
                e.key
                    .as_ref()
                    .map(|k| (k.node.as_str(), k.signature.as_str()))
            })
            .collect();
        assert_eq!(
            keys,
            [
                None,
                Some(("kernel", "sigA")),
                Some(("userspace:librga", "sigB")),
            ],
            "{entries:?}"
        );
        // The node name comes back from the manifest, colon and all, which the
        // directory name alone could not give.
        assert!(entries[2].dir.ends_with("userspace-librga/sigB"));
    }

    #[test]
    fn an_entry_whose_manifest_names_another_signature_has_no_key() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ArtifactStore::open(tmp.path()).unwrap();
        let src = write(tmp.path(), "a.deb", b"x");
        store.put("kernel", "sigA", &[("deb", &src)]).unwrap();
        std::fs::rename(
            tmp.path().join("kernel/sigA"),
            tmp.path().join("kernel/sigZ"),
        )
        .unwrap();
        // `restore` refuses it for the same reason, so it is not a live entry.
        let entries = entries(tmp.path()).unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].key.is_none());
        assert!(!store.has("kernel", "sigA"));
    }

    #[test]
    fn an_absent_store_has_no_entries() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(entries(&tmp.path().join("never-created"))
            .unwrap()
            .is_empty());
    }

    /// Write a file with `content` under `dir`, returning its path.
    fn write(dir: &Path, name: &str, content: &[u8]) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, content).unwrap();
        p
    }

    #[test]
    fn put_then_restore_round_trips_roles_and_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ArtifactStore::open(&tmp.path().join("store")).unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let image = write(&src, "linux-image_1_arm64.deb", b"image-bytes");
        let headers = write(&src, "linux-headers_1_arm64.deb", b"headers-bytes");

        assert!(!store.has("kernel", "sigA"));
        store
            .put(
                "kernel",
                "sigA",
                &[("image_deb", &image), ("headers_deb", &headers)],
            )
            .unwrap();
        assert!(store.has("kernel", "sigA"));

        let dest = tmp.path().join("out");
        let restored = store.restore("kernel", "sigA", &dest).unwrap().unwrap();
        // Roles preserved in order; files restored under their names, with bytes.
        assert_eq!(restored[0].0, "image_deb");
        assert_eq!(restored[1].0, "headers_deb");
        assert_eq!(restored[0].1, dest.join("linux-image_1_arm64.deb"));
        assert_eq!(std::fs::read(&restored[0].1).unwrap(), b"image-bytes");
        assert_eq!(std::fs::read(&restored[1].1).unwrap(), b"headers-bytes");
    }

    #[test]
    fn restore_is_a_miss_for_absent_or_mismatched_key() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ArtifactStore::open(tmp.path()).unwrap();
        let dest = tmp.path().join("out");
        // Never stored.
        assert!(store.restore("kernel", "sigX", &dest).unwrap().is_none());
        // A different node / signature does not collide.
        let src = write(tmp.path(), "a.deb", b"x");
        store.put("kernel", "sigA", &[("deb", &src)]).unwrap();
        assert!(store.restore("kernel", "sigB", &dest).unwrap().is_none());
        assert!(store.restore("ffmpeg", "sigA", &dest).unwrap().is_none());
    }

    #[test]
    fn node_names_with_colons_are_path_safe() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ArtifactStore::open(tmp.path()).unwrap();
        let src = write(tmp.path(), "librga2_2_arm64.deb", b"rga");
        store
            .put("userspace:librga", "sig1", &[("deb", &src)])
            .unwrap();
        // Stored under a `:`-free directory, yet addressed by the colon name.
        assert!(tmp.path().join("userspace-librga").join("sig1").is_dir());
        assert!(store.has("userspace:librga", "sig1"));
        let dest = tmp.path().join("out");
        assert!(store
            .restore("userspace:librga", "sig1", &dest)
            .unwrap()
            .is_some());
    }

    #[test]
    fn a_partial_entry_missing_a_file_is_a_miss() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ArtifactStore::open(tmp.path()).unwrap();
        let src = write(tmp.path(), "a.deb", b"x");
        store.put("kernel", "sigA", &[("deb", &src)]).unwrap();
        // Corrupt the entry by deleting the stored file but leaving the manifest.
        std::fs::remove_file(tmp.path().join("kernel").join("sigA").join("a.deb")).unwrap();
        let dest = tmp.path().join("out");
        assert!(store.restore("kernel", "sigA", &dest).unwrap().is_none());
    }

    #[test]
    fn put_is_idempotent_and_leaves_no_temp() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ArtifactStore::open(tmp.path()).unwrap();
        let src = write(tmp.path(), "a.deb", b"x");
        store.put("kernel", "sigA", &[("deb", &src)]).unwrap();
        // A second put of the same key is a no-op (kept the existing entry).
        store.put("kernel", "sigA", &[("deb", &src)]).unwrap();
        // No leftover `.partial` temp dirs under the node dir.
        let node_dir = tmp.path().join("kernel");
        let strays: Vec<_> = std::fs::read_dir(&node_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".partial"))
            .collect();
        assert!(strays.is_empty(), "left a partial temp: {strays:?}");
    }

    /// A restore by role puts each file where the caller wants it, whatever name it was
    /// stored under, and is a miss when the entry has a role the caller does not know.
    /// `replace` stores new bytes under a key that already has a sound entry.
    #[test]
    fn a_restore_by_role_chooses_each_path() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ArtifactStore::open(&tmp.path().join("store")).unwrap();
        let one = write(tmp.path(), "one.tar", b"one");
        let two = write(tmp.path(), "two.tar", b"two");
        let dest = tmp.path().join("chosen.tar");
        let restore = |role: &str| {
            store
                .restore_as("rootfs", "sig", |a| (a.role == role).then(|| dest.clone()))
                .unwrap()
        };
        store.put("rootfs", "sig", &[("tar", &one)]).unwrap();
        store.put("rootfs", "sig", &[("tar", &two)]).unwrap();
        assert!(restore("manifest").is_none());
        let files = restore("tar").unwrap();
        assert_eq!(files[0].1, dest);
        assert_eq!(files[0].0.sha256, crate::blobs::sha256_hex(b"one"));
        assert_eq!(
            std::fs::read(&dest).unwrap(),
            b"one",
            "a put keeps a sound entry"
        );
        store.replace("rootfs", "sig", &[("tar", &two)]).unwrap();
        restore("tar").unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"two");
    }

    /// A stored file whose bytes changed after the store wrote it is a miss, delivers
    /// nothing, and is repaired by the next put.
    #[test]
    fn an_altered_file_is_a_miss_until_a_put_replaces_the_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ArtifactStore::open(&tmp.path().join("store")).unwrap();
        let good = write(tmp.path(), "a.deb", b"good");
        let second = write(tmp.path(), "b.deb", b"more");
        let files: [(&str, &Path); 2] = [("deb", &good), ("deb", &second)];
        store.put("kernel", "sigA", &files).unwrap();
        // The same length, so only the hash can tell.
        let stored = tmp.path().join("store/kernel/sigA/b.deb");
        std::fs::write(&stored, b"MORE").unwrap();

        let dest = tmp.path().join("out");
        assert!(store.restore("kernel", "sigA", &dest).unwrap().is_none());
        assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 0);

        store.put("kernel", "sigA", &files).unwrap();
        assert_eq!(std::fs::read(&stored).unwrap(), b"more");
        assert!(store.restore("kernel", "sigA", &dest).unwrap().is_some());
        // The damaged entry is gone, not set aside for good.
        let node_dir = tmp.path().join("store/kernel");
        assert_eq!(std::fs::read_dir(node_dir).unwrap().count(), 1);
    }

    #[test]
    fn a_put_replaces_an_entry_that_lacks_a_file_or_a_readable_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ArtifactStore::open(&tmp.path().join("store")).unwrap();
        let src = write(tmp.path(), "a.deb", b"x");
        let entry = tmp.path().join("store/kernel/sigA");
        let dest = tmp.path().join("out");

        store.put("kernel", "sigA", &[("deb", &src)]).unwrap();
        std::fs::remove_file(entry.join("a.deb")).unwrap();
        assert!(!store.has("kernel", "sigA"));
        store.put("kernel", "sigA", &[("deb", &src)]).unwrap();
        assert!(store.restore("kernel", "sigA", &dest).unwrap().is_some());

        std::fs::write(entry.join("manifest.toml"), b"not toml [").unwrap();
        assert!(!store.has("kernel", "sigA"));
        store.put("kernel", "sigA", &[("deb", &src)]).unwrap();
        assert!(store.restore("kernel", "sigA", &dest).unwrap().is_some());
    }

    /// The manifest is a file on disk like any other, so a name in it that leaves the
    /// entry is refused rather than followed.
    #[test]
    fn a_manifest_that_names_a_path_is_a_miss() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ArtifactStore::open(&tmp.path().join("store")).unwrap();
        let src = write(tmp.path(), "a.deb", b"x");
        store.put("kernel", "sigA", &[("deb", &src)]).unwrap();
        let manifest = tmp.path().join("store/kernel/sigA/manifest.toml");
        let text = std::fs::read_to_string(&manifest).unwrap();
        std::fs::write(&manifest, text.replace("a.deb", "../../../a.deb")).unwrap();
        let dest = tmp.path().join("out");
        assert!(store.restore("kernel", "sigA", &dest).unwrap().is_none());
    }

    /// An entry that lists other files than the build now stores is replaced, so a node
    /// whose set of packages grew is not left with the shorter set.
    #[test]
    fn a_put_replaces_an_entry_that_lists_other_roles() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ArtifactStore::open(&tmp.path().join("store")).unwrap();
        let image = write(tmp.path(), "a.deb", b"a");
        let headers = write(tmp.path(), "b.deb", b"b");
        store
            .put("kernel", "sigA", &[("image_deb", &image)])
            .unwrap();
        store
            .put(
                "kernel",
                "sigA",
                &[("image_deb", &image), ("headers_deb", &headers)],
            )
            .unwrap();
        let dest = tmp.path().join("out");
        let restored = store.restore("kernel", "sigA", &dest).unwrap().unwrap();
        assert_eq!(restored.len(), 2);
    }
}
