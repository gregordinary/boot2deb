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
//! The store verifies itself, like [`crate::debstore`]. The manifest records the size and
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

use crate::blobs::Sha256Writer;
use crate::error::EngineError;
use crate::publish;
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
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
    /// Open the store rooted at `root`, creating it if needed. Opportunistically
    /// sweeps stale `.partial` temps left by a hard-killed `put` — including
    /// the per-node subdir temps — before serving this build.
    pub fn open(root: &Path) -> Result<ArtifactStore, EngineError> {
        std::fs::create_dir_all(root).map_err(|s| EngineError::io(root, s))?;
        crate::gc::sweep_stale_temps(root);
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
        self.manifest(node, signature).is_some_and(|man| {
            man.artifacts.iter().all(|a| {
                std::fs::metadata(dir.join(&a.file))
                    .is_ok_and(|meta| meta.is_file() && meta.len() == a.size)
            })
        })
    }

    /// Whether every file of `(node, signature)` still has its recorded sha256.
    fn verifies(&self, node: &str, signature: &str) -> bool {
        let dir = self.entry_dir(node, signature);
        self.has(node, signature)
            && self.manifest(node, signature).is_some_and(|man| {
                man.artifacts.iter().all(|a| {
                    matches!(
                        copy_hashed(&dir.join(&a.file), None),
                        Ok(Some((_, sha256))) if sha256 == a.sha256
                    )
                })
            })
    }

    /// Restore a stored `(node, signature)` output into `dest`, returning the ordered
    /// `(role, restored-path)` list, or `None` on a miss.
    ///
    /// An entry is a **miss** in any of these cases, so the caller rebuilds:
    ///
    /// - Its manifest is unreadable.
    /// - Its recorded signature does not match.
    /// - One of its files is missing, or cannot be read.
    /// - The sha256 of one of its files is not the recorded one.
    ///
    /// Files are copied into `dest` (created if needed) under their stored names,
    /// matching the paths a fresh build would stage there. Each copy is hashed as it is
    /// written, to a temporary name. Nothing appears in `dest` until every file has
    /// verified, so a damaged entry restores none of its artifacts.
    pub fn restore(
        &self,
        node: &str,
        signature: &str,
        dest: &Path,
    ) -> Result<Option<Vec<(String, PathBuf)>>, EngineError> {
        let dir = self.entry_dir(node, signature);
        let Some(man) = self.manifest(node, signature) else {
            return Ok(None);
        };
        std::fs::create_dir_all(dest).map_err(|s| EngineError::io(dest, s))?;
        let mut copies: Vec<(PathBuf, PathBuf)> = Vec::with_capacity(man.artifacts.len());
        let discard = |copies: &[(PathBuf, PathBuf)]| {
            for (tmp, _) in copies {
                let _ = std::fs::remove_file(tmp);
            }
        };
        for a in &man.artifacts {
            let dst = dest.join(&a.file);
            let tmp = publish::temp_sibling(&dst);
            copies.push((tmp.clone(), dst));
            match copy_hashed(&dir.join(&a.file), Some(&tmp)) {
                Ok(Some((_, sha256))) if sha256 == a.sha256 => {}
                Ok(_) => {
                    discard(&copies);
                    return Ok(None);
                }
                Err(e) => {
                    discard(&copies);
                    return Err(e);
                }
            }
        }
        for (tmp, dst) in &copies {
            if let Err(e) = std::fs::rename(tmp, dst) {
                discard(&copies);
                return Err(EngineError::io(dst, e));
            }
        }
        Ok(Some(
            man.artifacts
                .into_iter()
                .zip(copies)
                .map(|(a, (_, dst))| (a.role, dst))
                .collect(),
        ))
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
    pub fn put(
        &self,
        node: &str,
        signature: &str,
        artifacts: &[(&str, &Path)],
    ) -> Result<(), EngineError> {
        let same_roles = self.manifest(node, signature).is_some_and(|man| {
            man.artifacts
                .iter()
                .map(|a| a.role.as_str())
                .eq(artifacts.iter().map(|(role, _)| *role))
        });
        if same_roles && self.verifies(node, signature) {
            return Ok(());
        }
        let node_dir = self.node_dir(node);
        std::fs::create_dir_all(&node_dir).map_err(|s| EngineError::io(&node_dir, s))?;
        let final_dir = self.entry_dir(node, signature);
        let tmp = publish::temp_sibling(&final_dir);
        let stored = assemble(&tmp, node, signature, artifacts)
            .and_then(|()| self.publish_entry(&tmp, &final_dir, node, signature));
        if stored.is_err() {
            let _ = std::fs::remove_dir_all(&tmp);
        }
        stored
    }

    /// Rename the assembled entry `tmp` to `final_dir`, moving a damaged entry there out
    /// of the way first.
    fn publish_entry(
        &self,
        tmp: &Path,
        final_dir: &Path,
        node: &str,
        signature: &str,
    ) -> Result<(), EngineError> {
        // Renamed aside rather than deleted in place: a deletion cut short would leave
        // half an entry at the final path.
        let damaged = publish::temp_sibling(final_dir);
        if std::fs::rename(final_dir, &damaged).is_ok() {
            let _ = std::fs::remove_dir_all(&damaged);
        }
        match std::fs::rename(tmp, final_dir) {
            Ok(()) => publish::sync_dir(&self.node_dir(node)),
            // Lost the race to a concurrent put of the same key. Theirs is equivalent.
            Err(_) if self.verifies(node, signature) => {
                let _ = std::fs::remove_dir_all(tmp);
                Ok(())
            }
            Err(e) => Err(EngineError::io(final_dir, e)),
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
        let file = src
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| {
                EngineError::io(src, std::io::Error::other("the artifact has no file name"))
            })?
            .to_string();
        let copy = dir.join(&file);
        let (size, sha256) = copy_hashed(src, Some(&copy))?.ok_or_else(|| {
            EngineError::io(src, std::io::Error::other("the artifact cannot be read"))
        })?;
        std::fs::File::open(&copy)
            .and_then(|f| f.sync_all())
            .map_err(|s| EngineError::io(&copy, s))?;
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

/// Hash `src`, copying it to `dst` where one is given, and return its size and sha256.
///
/// `None` is a source that cannot be read, which to the store is a missing file. An
/// error is always about `dst`: a full disk must not look like a cache miss.
fn copy_hashed(src: &Path, dst: Option<&Path>) -> Result<Option<(u64, String)>, EngineError> {
    let Ok(mut from) = std::fs::File::open(src) else {
        return Ok(None);
    };
    let mut to = match dst {
        Some(path) => Some((
            path,
            std::fs::File::create(path).map_err(|e| EngineError::io(path, e))?,
        )),
        None => None,
    };
    let mut hasher = Sha256Writer::default();
    let mut size = 0u64;
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Ok(None),
        };
        // Writing into a hash cannot fail.
        let _ = hasher.write_all(&buf[..n]);
        size += n as u64;
        if let Some((path, file)) = &mut to {
            file.write_all(&buf[..n])
                .map_err(|e| EngineError::io(path, e))?;
        }
    }
    Ok(Some((size, hasher.hex())))
}

/// Every entry directory the store rooted at `root` contains, sorted by path, with the
/// key each one's manifest records.
///
/// A read of the store and nothing else. It neither creates the store nor runs the
/// stale-temp sweep that [`ArtifactStore::open`] does, so a `--dry-run` that lists it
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
        std::fs::create_dir_all(tmp.path().join("kernel/.sigD.1234.partial")).unwrap();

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
