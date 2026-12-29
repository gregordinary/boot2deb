//! Rootfs early-cutoff cache — skip the expensive bootstrap when the *solved*
//! package set is unchanged, without ever serving a stale solve.
//!
//! The rootfs node's cost is dominated by the qemu-emulated package configure
//! (~250 s), not by the dependency solve (seconds). So this caches on the **solved
//! manifest** rather than on the input package *names* ("early cutoff"). The
//! provisioner resolves the plan up front, the exact versions the current mirror
//! offers, without downloading. That solved set hashes into a [`Signature`], and a
//! stored rootfs is reused only when the hash matches. A moved mirror resolves
//! different versions → a different key → an automatic fresh bootstrap, so a cache
//! hit can never reflect an out-of-date mirror.
//!
//! **What the key covers.** The solved set folds as `name version arch sha256`, with the
//! digest the archive's signed index gives each `.deb`. A version alone does not identify
//! a package. A feature repository belongs to its vendor, who can publish different bytes
//! under a version that is already out. The build's own `.deb`s are folded by content as
//! well ([`RootfsStore`] callers pass their sha256s), as is the assembled overlay tree.
//!
//! What is deliberately **not** folded is the first-boot password. It is image config
//! rather than rootfs content, and a generated one is unique per image by design. It is
//! applied *after* restore, when the image stage splices it into `/etc/shadow`
//! ([`splice_shadow`]), which keeps the cached tree reusable.
//!
//! **The tree is not only its packages.** Three further inputs shape it without moving
//! any package.
//!
//! The **customize step** writes the parts of the tree that come from resolved config
//! rather than from a staged file. Those are the account and its groups, its sudoers
//! drop-in, its `authorized_keys` and the boot files. The key folds the program it runs and every
//! environment variable it runs with, from the same list the step receives. A value
//! added to the step is therefore in the key without anyone adding it there. None of them
//! is a secret: the account's password is not among them, and an authorized key is a
//! public one.
//!
//! The **interpreter**: on a cross host every maintainer script runs under the host's
//! `qemu-user`, and so does everything they invoke. That covers the initramfs
//! generator writing the initrd the image boots, `ldconfig`, `locale-gen`, and a depthcharge
//! board's kernel signing. Those bytes are the interpreter's as much as the package's.
//!
//! The **feature apt repositories**: the provisioner writes each one's
//! `sources.list.d` entry and its keyring into the tree. A re-pointed URI or a rotated
//! key therefore changes the image while the solve stands still.
//!
//! The last two fold only when present, and an absent fold contributes nothing rather
//! than an empty record. A native build can therefore never key alike with a cross build
//! whose interpreter is merely missing. A build with no feature repository folds no such
//! record at all. Labels and values are length-prefixed
//! ([`SignatureBuilder`]), so an absent fold cannot be forged by a present one.
//!
//! The **archive components** fold unconditionally, because unlike those two they are
//! not optional — every build provisions from some set. They are usually implied by
//! the solved set, but only usually. A libre build narrows to `main` and would solve
//! identically to an ordinary one on a board whose layers declare no nonfree firmware.
//!
//! Pure except [`dir_fingerprints`] (which hashes files) and
//! [`RootfsStore`] (the on-disk store). The parse, key, and splice are deterministic
//! and unit-tested.

use crate::artstore::ArtifactStore;
use crate::blobs::sha256_file;
use crate::error::EngineError;
use crate::event::Step;
use crate::signature::{Signature, SignatureBuilder};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// Stage-recipe version for the rootfs cache key: the node's own logic, as an input.
///
/// An entry stored under a different version is never served — the key covers the
/// declared inputs, and this covers everything about the node that turns those inputs
/// into a tree. Bump it whenever a change alters the produced tree for unchanged
/// inputs: the overlay merge order, which config files the node generates, how the
/// bootstrap establishes ownership. Without the bump a hit would restore a tree the
/// current node would not produce, which is the one thing a content cache must not do.
///
/// The provisioner library counts as the node's logic: ferroday-cage decides the
/// bootstrapped tree's dpkg state, apt configuration, and configure ordering, so a
/// dependency bump that changes the emitted tree for unchanged inputs is a bump here
/// too.
const ROOTFS_STAGE_VERSION: u32 = 19;

/// Everything that determines the produced rootfs tree *except* the per-image
/// password (applied on restore) — the inputs [`cache_key`] hashes.
///
/// A struct rather than positional arguments because most of these are
/// `&[String]`/`&str` shaped. A swapped pair would silently change every key rather
/// than fail to compile. A silent key change is the one failure mode a cache cannot
/// recover from on its own.
#[derive(Debug, Clone, Copy)]
pub struct CacheKeyInputs<'a> {
    /// The solved package set, `name version arch sha256` per package, from the resolved
    /// [`Plan`](ferroday_cage::provision::debian::Plan). Order-insensitive: apt gets to
    /// the same set either way.
    pub solved: &'a [String],
    /// Content fingerprints of the assembled overlay trees ([`dir_fingerprints`]),
    /// including the config the node generates into them.
    pub overlay: &'a [String],
    /// The sha256 of each of the build's local-repo `.deb`s — the packages no archive index
    /// vouches for, so their bytes are the key. Order-insensitive, and two of the same
    /// digest count once.
    pub repo_debs: &'a [String],
    /// One opaque record per feature apt repository: its identity and the content of
    /// the keyring it is verified against. The provisioner writes both into the tree.
    /// Empty when the build's features contribute no repository, and an empty set
    /// folds nothing at all.
    pub apt_sources: &'a [String],
    /// Target Debian architecture.
    pub arch: &'a str,
    /// Target Debian suite.
    pub suite: &'a str,
    /// The archive components the tree was provisioned from, comma-separated: the
    /// distro layer's free subset on a libre build, its full set otherwise.
    ///
    /// Folded in even though it is *usually* implied by the solved set, because
    /// "usually" is not a cache guarantee. Two builds differing only in whether they
    /// permit nonfree firmware can solve to the same packages, when the layers declare
    /// none. They would then share a key, serving one a tree the other's apt
    /// configuration produced.
    pub components: &'a str,
    /// Every environment variable the customize step runs with, as `NAME=value` in the
    /// order it receives them. It is the whole list, taken from the value the step itself
    /// is given. Each entry decides something in the tree, such as the account, its
    /// groups, `sudo`'s policy, the authorized keys or the boot files.
    ///
    /// Order-sensitive, unlike the package set. Some values are the lines of a file, and
    /// the key must describe the bytes rather than the intent.
    pub customize: &'a [String],
    /// sha256 of the customize program, so a changed program is a changed tree.
    pub customize_sha256: &'a str,
    /// Identity of the interpreter that executes the target's maintainer scripts
    /// ([`RootfsOptions::interpreter_id`](crate::rootfs::RootfsOptions::interpreter_id)).
    /// It is `None` on a native host, where nothing is interpreted and no such input
    /// exists.
    pub interpreter: Option<&'a str>,
    /// The rootfs `SOURCE_DATE_EPOCH`
    /// ([`RootfsOptions::source_date_epoch`](crate::rootfs::RootfsOptions::source_date_epoch)).
    ///
    /// It decides every time the tree contains: the export's mtime upper bound, and what the
    /// customize step stamps into the initrd and the account databases. It moves only
    /// when a lock pin moves, so folding it costs no hit a moved pin would not already
    /// have cost.
    pub source_date_epoch: u64,
}

/// The rootfs cache key: a [`Signature`] over [`CacheKeyInputs`]. Pure.
pub fn cache_key(inputs: &CacheKeyInputs) -> Signature {
    let mut b = SignatureBuilder::new("rootfs", ROOTFS_STAGE_VERSION);
    b.fold_scalar("arch", inputs.arch);
    b.fold_scalar("suite", inputs.suite);
    b.fold_scalar("components", inputs.components);
    b.fold_ordered("customize", inputs.customize);
    b.fold_scalar("customize_sha256", inputs.customize_sha256);
    b.fold_set("solved", inputs.solved);
    b.fold_set("overlay", inputs.overlay);
    let mut repo_debs = inputs.repo_debs.to_vec();
    repo_debs.sort();
    repo_debs.dedup();
    b.fold_set("repo_debs", &repo_debs);
    // Order-insensitive: each repository writes its own distinct pair of files, so
    // their order is not a property of the tree.
    if !inputs.apt_sources.is_empty() {
        b.fold_set("apt_sources", inputs.apt_sources);
    }
    if let Some(interpreter) = inputs.interpreter {
        b.fold_scalar("interpreter", interpreter);
    }
    b.fold_scalar("source_date_epoch", &inputs.source_date_epoch.to_string());
    b.finish()
}

/// Fingerprints of everything under `dir`, sorted, NUL-separated so no path can forge a
/// field boundary:
///
/// - `relpath\0<octal-mode>\0<sha256>` for a file.
/// - `relpath\0L\0<target>` for a symlink.
/// - `relpath\0D\0<octal-mode>` for a directory. The overlay copy creates an empty one
///   in the tree, and gives every one its mode.
///
/// A non-existent `dir` yields an empty list. Used to fold the assembled overlay tree into
/// [`cache_key`].
pub fn dir_fingerprints(dir: &Path) -> Result<Vec<String>, EngineError> {
    let mut out = Vec::new();
    if dir.exists() {
        walk_fingerprints(dir, dir, &mut out)?;
    }
    out.sort();
    Ok(out)
}

/// Recursive worker for [`dir_fingerprints`]: descend `dir`, recording each entry
/// relative to `base`. A symlink is not followed.
fn walk_fingerprints(dir: &Path, base: &Path, out: &mut Vec<String>) -> Result<(), EngineError> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|s| EngineError::io(dir, s))?
        .map(|e| e.map(|e| e.path()))
        .collect::<Result<_, _>>()
        .map_err(|s| EngineError::io(dir, s))?;
    entries.sort();
    for path in entries {
        let rel = path.strip_prefix(base).unwrap_or(&path).to_string_lossy();
        let meta = std::fs::symlink_metadata(&path).map_err(|s| EngineError::io(&path, s))?;
        if meta.file_type().is_symlink() {
            let target = std::fs::read_link(&path).map_err(|s| EngineError::io(&path, s))?;
            out.push(format!("{rel}\0L\0{}", target.to_string_lossy()));
            continue;
        }
        let mode = meta.permissions().mode() & 0o7777;
        if meta.is_dir() {
            out.push(format!("{rel}\0D\0{mode:o}"));
            walk_fingerprints(&path, base, out)?;
        } else {
            let (_, sha256) = sha256_file(&path)?;
            out.push(format!("{rel}\0{mode:o}\0{sha256}"));
        }
    }
    Ok(())
}

/// Replace `user`'s line in an `/etc/shadow` text with the crypt `hash`. Returns `None`
/// if `user` has no line — the caller treats that as a hard error, never a silent no-op.
/// Pure.
///
/// The rewritten line is `user:hash:<lastchg>:0:99999:7:::` — min 0, max 99999, warn 7,
/// the standard remaining defaults. `lastchg` is `0` when `expire` is set, which forces
/// a change at first login (the `passwd -e` equivalent). It is empty otherwise, which
/// turns password aging off for the account, so the password stands until the account
/// changes it. Neither form contains a date, so the line is a function of its inputs
/// alone. Only the matching line changes, and every other account is preserved verbatim.
pub fn splice_shadow(shadow: &str, user: &str, hash: &str, expire: bool) -> Option<String> {
    let lastchg = if expire { "0" } else { "" };
    let prefix = format!("{user}:");
    let mut found = false;
    let mut out = String::with_capacity(shadow.len() + hash.len());
    for line in shadow.split_inclusive('\n') {
        let (content, nl) = match line.strip_suffix('\n') {
            Some(c) => (c, "\n"),
            None => (line, ""),
        };
        if content.starts_with(&prefix) {
            found = true;
            out.push_str(&format!("{user}:{hash}:{lastchg}:0:99999:7:::{nl}"));
        } else {
            out.push_str(line);
        }
    }
    found.then_some(out)
}

/// The node every entry is stored under, beside nothing else.
const NODE: &str = "rootfs";

/// The role of a stored tarball. It is password-free: the account is present but locked,
/// and the image stage splices the per-image password in.
const TAR: &str = "tar";

/// The role of the content-pinned solved manifest stored with a tarball.
const MANIFEST: &str = "manifest";

/// Store of bootstrapped rootfs trees under `<cache>/rootfs/`, keyed by the [`cache_key`]
/// signature.
///
/// Each entry is an [`ArtifactStore`] entry with a tarball and its manifest. It is
/// published whole, and a hit is verified by digest as it is copied out. A damaged tarball
/// is therefore a miss, and the bootstrap that follows replaces it.
pub struct RootfsStore {
    store: ArtifactStore,
}

impl RootfsStore {
    /// The store under `<cache_dir>/rootfs`, created if needed.
    ///
    /// # Errors
    ///
    /// [`EngineError::Io`] when the directory cannot be created.
    pub fn open(cache_dir: &Path) -> Result<Self, EngineError> {
        Ok(RootfsStore {
            store: ArtifactStore::open(&cache_dir.join("rootfs"))?,
        })
    }

    /// Copy the rootfs stored under `key` to `tar`, and its manifest to `manifest`. Returns
    /// the tarball's byte length and sha256, or `None` on a miss, with neither file
    /// touched.
    ///
    /// # Errors
    ///
    /// [`EngineError::Io`] when either file cannot be written.
    pub fn restore(
        &self,
        key: &Signature,
        tar: &Path,
        manifest: &Path,
    ) -> Result<Option<(u64, String)>, EngineError> {
        let to = |role: &str| match role {
            TAR => Some(tar.to_path_buf()),
            MANIFEST => Some(manifest.to_path_buf()),
            _ => None,
        };
        let restored = self
            .store
            .restore_as(NODE, key.as_str(), |file| to(&file.role))?;
        Ok(restored.and_then(|files| {
            files
                .into_iter()
                .find(|(file, _)| file.role == TAR)
                .map(|(file, _)| (file.size, file.sha256))
        }))
    }

    /// Store `tar` + `manifest` under `key`, replacing any entry there, since a
    /// `--refresh-rootfs` rebuild must refresh the stored bytes.
    ///
    /// # Errors
    ///
    /// [`EngineError::Io`] when a source cannot be read or the entry cannot be written.
    pub fn put(
        &self,
        key: &Signature,
        tar: &Path,
        manifest: &Path,
        step: &Step,
    ) -> Result<(), EngineError> {
        self.store
            .replace(NODE, key.as_str(), &[(TAR, tar), (MANIFEST, manifest)])?;
        step.log(format!("cached rootfs {} in the store", key.short()));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The inputs the key tests vary one field of at a time (`..base`).
    fn inputs<'a>(
        solved: &'a [String],
        overlay: &'a [String],
        repo_debs: &'a [String],
    ) -> CacheKeyInputs<'a> {
        CacheKeyInputs {
            solved,
            overlay,
            repo_debs,
            apt_sources: &[],
            arch: "arm64",
            suite: "forky",
            components: "main,contrib,non-free,non-free-firmware",
            customize: &[],
            customize_sha256: "ccc",
            interpreter: None,
            source_date_epoch: 1_790_347_034,
        }
    }

    #[test]
    fn cache_key_reacts_to_every_folded_input_but_not_order() {
        let solved = vec![
            "libc6 2.41-2 arm64 aa".to_string(),
            "bash 5.2-1 arm64 bb".to_string(),
        ];
        let overlay = vec!["ov1".to_string()];
        let debs = vec!["deb1".to_string()];
        let base = inputs(&solved, &overlay, &debs);
        let key = cache_key(&base);
        // Order-insensitive in the solved set (apt resolves the same set either way).
        let reordered = vec![
            "bash 5.2-1 arm64 bb".to_string(),
            "libc6 2.41-2 arm64 aa".to_string(),
        ];
        assert_eq!(
            key,
            cache_key(&CacheKeyInputs {
                solved: &reordered,
                ..base
            })
        );
        // A different solved version, overlay, repo deb, arch, or suite each moves it.
        let bumped = vec![
            "libc6 2.41-3 arm64 cc".to_string(),
            "bash 5.2-1 arm64 bb".to_string(),
        ];
        let other_overlay = vec!["ov2".to_string()];
        let other_deb = vec!["deb2".to_string()];
        assert_ne!(
            key,
            cache_key(&CacheKeyInputs {
                solved: &bumped,
                ..base
            })
        );
        assert_ne!(
            key,
            cache_key(&CacheKeyInputs {
                overlay: &other_overlay,
                ..base
            })
        );
        assert_ne!(
            key,
            cache_key(&CacheKeyInputs {
                repo_debs: &other_deb,
                ..base
            })
        );
        assert_ne!(
            key,
            cache_key(&CacheKeyInputs {
                arch: "amd64",
                ..base
            })
        );
        assert_ne!(
            key,
            cache_key(&CacheKeyInputs {
                suite: "sid",
                ..base
            })
        );
        // The epoch decides the times the tree contains, so a re-pin that moved it is a
        // different tree even over the same package set.
        assert_ne!(
            key,
            cache_key(&CacheKeyInputs {
                source_date_epoch: 1_800_000_000,
                ..base
            })
        );
        // A libre build narrows the archive it provisions from. It usually also solves
        // to a different package set, but not always — a board whose layers declare no
        // nonfree firmware solves identically — so without this the two would share a
        // key and one would be served the other's tree.
        assert_ne!(
            key,
            cache_key(&CacheKeyInputs {
                components: "main",
                ..base
            })
        );
        // The same version with other bytes, which a repository that republishes serves.
        let republished = vec![
            "libc6 2.41-2 arm64 dd".to_string(),
            "bash 5.2-1 arm64 bb".to_string(),
        ];
        assert_ne!(
            key,
            cache_key(&CacheKeyInputs {
                solved: &republished,
                ..base
            })
        );
        // The customize step, by its program and by its environment, whose order is the
        // order of the lines it writes.
        assert_ne!(
            key,
            cache_key(&CacheKeyInputs {
                customize_sha256: "ddd",
                ..base
            })
        );
        let env = ["A=1".to_string(), "B=2".to_string()];
        let reversed = ["B=2".to_string(), "A=1".to_string()];
        let with_env = cache_key(&CacheKeyInputs {
            customize: &env,
            ..base
        });
        assert_ne!(key, with_env);
        assert_ne!(
            with_env,
            cache_key(&CacheKeyInputs {
                customize: &reversed,
                ..base
            })
        );
    }

    #[test]
    fn the_interpreter_and_feature_repositories_key_only_when_present() {
        let solved = vec!["libc6 2.41-2 arm64 aa".to_string()];
        let overlay = vec!["ov1".to_string()];
        let debs = vec!["deb1".to_string()];
        let base = inputs(&solved, &overlay, &debs);
        let native = cache_key(&base);

        // The interpreter that configures the tree is an input: a cross host keys apart
        // from a native one, and a qemu upgrade keys apart from the version before it —
        // a tree configured under one interpreter is never restored for the other.
        let cross = cache_key(&CacheKeyInputs {
            interpreter: Some("qemu-aarch64 version 9.2.0"),
            ..base
        });
        let upgraded = cache_key(&CacheKeyInputs {
            interpreter: Some("qemu-aarch64 version 9.3.0"),
            ..base
        });
        assert_ne!(native, cross, "a cross build's interpreter must key");
        assert_ne!(cross, upgraded, "a qemu upgrade must key");

        // Feature repositories reach the image as a sources entry and a keyring, so
        // their content moves the key — including a rotated key at an unchanged URI.
        let one = vec!["jellyfin\0https://repo.jellyfin.org/debian\0trixie\0main\0aaa".to_string()];
        let rotated =
            vec!["jellyfin\0https://repo.jellyfin.org/debian\0trixie\0main\0bbb".to_string()];
        let with_one = cache_key(&CacheKeyInputs {
            apt_sources: &one,
            ..base
        });
        assert_ne!(native, with_one, "a feature repository must key");
        assert_ne!(
            with_one,
            cache_key(&CacheKeyInputs {
                apt_sources: &rotated,
                ..base
            }),
            "a rotated keyring must key"
        );

        // Their order is not a property of the tree — each writes its own files.
        let second = "extra\0https://example.invalid/debian\0forky\0main\0ccc".to_string();
        let ab = vec![one[0].clone(), second.clone()];
        let ba = vec![second, one[0].clone()];
        assert_eq!(
            cache_key(&CacheKeyInputs {
                apt_sources: &ab,
                ..base
            }),
            cache_key(&CacheKeyInputs {
                apt_sources: &ba,
                ..base
            })
        );
    }

    #[test]
    fn the_key_is_stable_for_a_fixed_input_set() {
        // A golden key, and the guard on the rule above: an absent optional fold must
        // contribute *nothing*, so a build with neither an interpreter nor a feature
        // repository keys on exactly these bytes however many optional inputs are added
        // later. This hash may only move with a deliberate
        // ROOTFS_STAGE_VERSION bump — any other change to it orphans every stored rootfs
        // on every host.
        let solved = vec!["libc6 2.41-2 arm64 aa".to_string()];
        let overlay = vec!["etc/hostname\x00644\0abc".to_string()];
        let debs = vec!["def".to_string()];
        assert_eq!(
            cache_key(&inputs(&solved, &overlay, &debs)).as_str(),
            "6d45e069efd6c8954520e2ffcaebb2e48c084ebe2362b665252e272663a845d6"
        );
    }

    #[test]
    fn dir_fingerprints_capture_content_mode_and_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("etc")).unwrap();
        std::fs::write(root.join("etc/hostname"), "rk1\n").unwrap();
        std::os::unix::fs::symlink("/proc/self/mounts", root.join("etc/mtab")).unwrap();
        let base = dir_fingerprints(root).unwrap();
        // A content change moves the fingerprint set.
        std::fs::write(root.join("etc/hostname"), "changed\n").unwrap();
        assert_ne!(base, dir_fingerprints(root).unwrap());
        // A mode change moves it too.
        std::fs::write(root.join("etc/hostname"), "rk1\n").unwrap();
        std::fs::set_permissions(
            root.join("etc/hostname"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        assert_ne!(base, dir_fingerprints(root).unwrap());
        // The symlink target is recorded (a retarget would show up).
        assert!(dir_fingerprints(root)
            .unwrap()
            .iter()
            .any(|f| f.contains("/proc/self/mounts")));
        // A non-existent dir is an empty set, not an error.
        assert!(dir_fingerprints(&root.join("nope")).unwrap().is_empty());
    }

    /// An empty directory in an overlay is part of the image, and so is a directory's mode,
    /// so each moves the fingerprints.
    #[test]
    fn dir_fingerprints_capture_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir(root.join("srv")).unwrap();
        let base = dir_fingerprints(root).unwrap();
        std::fs::create_dir(root.join("srv/media")).unwrap();
        let added = dir_fingerprints(root).unwrap();
        assert_ne!(base, added);
        std::fs::set_permissions(
            root.join("srv/media"),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        assert_ne!(added, dir_fingerprints(root).unwrap());
    }

    /// The local packages key by content alone: neither their order nor a repeat is a
    /// property of the tree.
    #[test]
    fn the_key_reads_the_local_packages_as_a_set() {
        let of = |debs: &[&str]| {
            let debs: Vec<String> = debs.iter().map(|d| d.to_string()).collect();
            cache_key(&inputs(&[], &[], &debs))
        };
        assert_eq!(of(&["aa", "bb"]), of(&["bb", "aa", "bb"]));
        assert_ne!(of(&["aa", "bb"]), of(&["aa", "bc"]));
    }

    #[test]
    fn splice_shadow_replaces_only_the_user_line_and_forces_change() {
        let shadow =
            "root:*:20000:0:99999:7:::\ndebian:!:20000:0:99999:7:::\ndaemon:*:20000::::::\n";
        let out = splice_shadow(shadow, "debian", "$6$salt$hash", true).unwrap();
        // The debian line contains the hash and last-change 0 (force change at login).
        assert!(out.contains("debian:$6$salt$hash:0:0:99999:7:::\n"));
        // root and daemon are untouched.
        assert!(out.contains("root:*:20000:0:99999:7:::\n"));
        assert!(out.contains("daemon:*:20000::::::\n"));
        // The old locked debian entry is gone.
        assert!(!out.contains("debian:!:"));
        // A missing user is a hard None, never a silent no-op.
        assert!(splice_shadow(shadow, "nobody-here", "$6$x", true).is_none());

        // Without expiry the last-change field is empty: aging off, no forced change, and
        // no date for the line to depend on.
        let standing = splice_shadow(shadow, "debian", "$y$j9T$s$h", false).unwrap();
        assert!(
            standing.contains("debian:$y$j9T$s$h::0:99999:7:::\n"),
            "{standing}"
        );
        assert!(standing.contains("root:*:20000:0:99999:7:::\n"));
    }

    /// A stored rootfs comes back byte for byte with its digest, a refresh replaces it, and
    /// a tarball whose bytes changed on disk is a miss that leaves the output alone.
    #[test]
    fn a_stored_rootfs_is_verified_as_it_is_restored() {
        let tmp = tempfile::tempdir().unwrap();
        let store = RootfsStore::open(tmp.path()).unwrap();
        let key = cache_key(&inputs(&["libc6 2.41-2 arm64 aa".to_string()], &[], &[]));
        let (tar, manifest) = (tmp.path().join("src.tar"), tmp.path().join("src.pkgs"));
        let (tar_out, manifest_out) = (tmp.path().join("out.tar"), tmp.path().join("out.pkgs"));
        let sink = |_: crate::event::Event| {};
        let step = Step::start(&sink, "rootfs");
        let restore = || store.restore(&key, &tar_out, &manifest_out).unwrap();

        assert_eq!(restore(), None);
        for bytes in [b"TARBYTES", b"REBUILT!"] {
            std::fs::write(&tar, bytes).unwrap();
            std::fs::write(&manifest, b"libc6 2.41-2 arm64 abc\n").unwrap();
            store.put(&key, &tar, &manifest, &step).unwrap();
            assert_eq!(restore(), Some((8, crate::blobs::sha256_hex(bytes))));
            assert_eq!(std::fs::read(&tar_out).unwrap(), bytes);
            assert_eq!(
                std::fs::read(&manifest_out).unwrap(),
                b"libc6 2.41-2 arm64 abc\n"
            );
        }

        let stored = tmp
            .path()
            .join("rootfs/rootfs")
            .join(key.as_str())
            .join("src.tar");
        std::fs::write(&stored, b"BITROT!!").unwrap();
        assert_eq!(restore(), None);
        assert_eq!(std::fs::read(&tar_out).unwrap(), b"REBUILT!");
        let other = cache_key(&inputs(&["bash 5.2-1 arm64 bb".to_string()], &[], &[]));
        assert_eq!(
            store.restore(&other, &tar_out, &manifest_out).unwrap(),
            None
        );
    }
}
