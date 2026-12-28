//! Fetching prebuilt firmware blobs from their upstream repository at a pinned commit.
//!
//! Firmware blobs are fetched, never stored beside the config: the rkbin files a
//! Rockchip u-boot packs and the GPU firmware a Raspberry Pi boots through. A layer
//! lists each file and the repository it comes from ([`BlobUpstream`]). The lock pins a
//! commit of that repository plus each file's sha256
//! ([`BlobsPin`](boot2deb_core::lock::BlobsPin),
//! [`GpuFirmwarePin`](boot2deb_core::lock::GpuFirmwarePin)). This module is the one
//! place those files cross the network:
//!
//! - [`resolve`] is `update`'s half. It picks the commit to pin and returns the listed
//!   files' bytes there, for [`blobs::pin`] to hash.
//! - [`ensure_files`] is the build's half. It materializes the lock's files into a
//!   commit-addressed cache and refuses any whose hash differs from its pin.
//!   [`gpu_firmware`] is that half for a Raspberry Pi's boot volume, which also stages
//!   the verified files for the rootfs stage.
//!
//! Both repositories are large: rkbin contains every Rockchip SoC's firmware, and
//! Raspberry Pi's firmware repository every kernel module it has shipped. Both halves
//! therefore fetch the commit depth-1 with no file contents (`--filter=blob:none`),
//! which costs a commit and its trees. They then read only the listed files, which git
//! fetches one object at a time. A server without partial-clone support sends the
//! whole commit instead: slower, same bytes.
//!
//! Linux side effects: `git` subprocesses in a scratch repository and writes under the
//! cache root. Every network call is bounded against a stalled transfer, as every
//! other git fetch of the engine is.

use crate::blobs;
use crate::build;
use crate::error::EngineError;
use crate::event::Step;
use boot2deb_core::lock::Lock;
use boot2deb_core::model::{BlobUpstream, ResolvedBuild};
use std::path::{Path, PathBuf};
use std::process::Output;

/// The commit `update` pins and the listed files' bytes at it, in the order asked for.
#[derive(Debug)]
pub struct Resolved {
    /// The commit every file was read at.
    pub commit: String,
    /// `(filename, bytes)` for each requested file.
    pub files: Vec<(String, Vec<u8>)>,
}

/// Pick the commit to pin for `files` and read each one there.
///
/// `keep` is the commit the previous lock pinned from this same repository and ref.
/// It is kept while it still contains every listed file, so an `update` that moves an
/// unrelated axis leaves the blob pin where it was. Otherwise the head of
/// `upstream.git_ref` is pinned (the tag's commit, for a tag). rkbin deletes a blob's
/// older versions when it publishes a newer one. Following the branch on every update
/// would therefore make the next blob release fail the update of every recipe still
/// naming the old file. A `keep` commit the repository has dropped falls through to the
/// head too: the hashes are recomputed from whichever commit is pinned.
///
/// Dropped means the server refused the commit by its id, and the ref's whole history,
/// fetched to ask, lacks it. A fetch that failed for any other reason says nothing about
/// the commit, so it is an error. The pin never moves because the network did not answer.
///
/// # Errors
///
/// [`EngineError::BlobFileMissing`] when the pinned commit lacks a listed file: the
/// layer lists a file the repository has deleted, or misspells one.
/// [`EngineError::GitFailed`] or [`EngineError::GitSpawn`] when the fetch fails.
pub fn resolve(
    upstream: &BlobUpstream,
    keep: Option<&str>,
    files: &[&str],
) -> Result<Resolved, EngineError> {
    let scratch = Scratch::new()?;
    if let Some(commit) = keep {
        if scratch.fetch_commit(upstream, commit)?
            && scratch.missing(commit, &upstream.dir, files)?.is_empty()
        {
            return scratch.read_all(upstream, commit, files);
        }
    }
    let head = scratch.fetch(&upstream.git, &upstream.git_ref, &["--depth", "1"])?;
    if let Some(file) = scratch.missing(&head, &upstream.dir, files)?.first() {
        return Err(missing(upstream, &head, file));
    }
    scratch.read_all(upstream, &head, files)
}

/// Make the files `pins` name, each `"<file>@sha256:<hex>"` at `commit`, available
/// under `cache_root/<commit>/` and return that directory, ready for
/// [`blobs::verify_to`]. `label` identifies the blob set in log lines (`rkbin`,
/// `gpu firmware`).
///
/// The cache is durable and commit-addressed. A file is written there only after its
/// bytes hash to the pin, through a temp sibling of the writer's own and an atomic
/// rename. A present file is therefore always a complete one some lock vouched for, and
/// two builds that fill the same commit at once both succeed. A file already present is
/// re-hashed and reused without touching the network, and a damaged one is fetched
/// again. A build that needs one more file of the same commit fetches only that file.
///
/// `upstream` is the resolved upstream the files live in, whose URL the drift gate has
/// already held equal to the lock's source.
///
/// # Errors
///
/// - [`EngineError::BlobPinMalformed`] for a pin not in `"<file>@sha256:<hex>"` form.
/// - [`EngineError::BlobFileMissing`] when the commit lacks a listed file.
/// - [`EngineError::BlobMismatch`] when the fetched bytes differ from the pin.
/// - A git or I/O error from the fetch or the cache write.
pub fn ensure_files(
    label: &str,
    commit: &str,
    pins: &[&str],
    upstream: &BlobUpstream,
    cache_root: &Path,
    step: &Step,
) -> Result<PathBuf, EngineError> {
    let dest = cache_root.join(commit);
    let wanted: Vec<(&str, &str)> = pins
        .iter()
        .map(|p| {
            blobs::parse_pin(p).ok_or_else(|| EngineError::BlobPinMalformed { pin: p.to_string() })
        })
        .collect::<Result<_, _>>()?;
    let absent: Vec<(&str, &str)> = wanted
        .into_iter()
        .filter(|(file, hex)| !cached(&dest.join(file), hex))
        .collect();
    if absent.is_empty() {
        step.log(format!(
            "{label}: reusing cached blobs at {}",
            short(commit)
        ));
        return Ok(dest);
    }
    std::fs::create_dir_all(&dest).map_err(|s| EngineError::io(&dest, s))?;
    crate::gc::sweep_stale_temps(&dest);
    step.log(format!(
        "{label}: fetching {} from {} at {}",
        absent
            .iter()
            .map(|(f, _)| *f)
            .collect::<Vec<_>>()
            .join(", "),
        upstream.git,
        short(commit)
    ));
    let scratch = Scratch::new()?;
    if !scratch.fetch_commit(upstream, commit)? {
        return Err(EngineError::GitFailed {
            context: format!("fetch commit {commit} from {}", upstream.git),
            status: None,
            stderr: format!(
                "the server does not serve it by id, and it is not in the history of {}",
                upstream.git_ref
            ),
        });
    }
    let names: Vec<&str> = absent.iter().map(|(f, _)| *f).collect();
    if let Some(file) = scratch.missing(commit, &upstream.dir, &names)?.first() {
        return Err(missing(upstream, commit, file));
    }
    for (file, expected) in absent {
        let bytes = scratch.read(commit, &upstream.dir, file)?;
        publish(&dest, file, expected, &bytes)?;
    }
    step.log(format!("{label}: verified and cached at {}", short(commit)));
    Ok(dest)
}

/// An `rpi-firmware` build's GPU firmware: fetched at the lock's commit into
/// `cache_root` ([`ensure_files`]), then verified again and copied into `stage_dir`.
/// Returns one path per file the SoC lists, in that order, which is what the rootfs
/// stage takes
/// ([`RootfsOptions::gpu_firmware`](crate::rootfs::RootfsOptions::gpu_firmware)).
/// Empty under any other boot method.
///
/// The staged copies are the bytes that were hashed, so a cache file replaced after
/// the check is not what the rootfs stage reads ([`blobs::verify_to`]).
///
/// # Errors
///
/// [`EngineError::MissingPin`] when the lock pins no GPU firmware, or no file the SoC
/// lists. Otherwise what [`ensure_files`] and [`blobs::verify_to`] return.
pub fn gpu_firmware(
    build: &ResolvedBuild,
    lock: &Lock,
    cache_root: &Path,
    stage_dir: &Path,
    step: &Step,
) -> Result<Vec<PathBuf>, EngineError> {
    let Some(rpi) = build.boot.rpi_firmware() else {
        return Ok(Vec::new());
    };
    let unpinned = || EngineError::MissingPin {
        what: "gpu_firmware",
        stage: "rootfs",
    };
    let pin = lock.gpu_firmware.as_ref().ok_or_else(unpinned)?;
    let pins = rpi
        .gpu_firmware
        .files
        .iter()
        .map(|name| {
            pin.files
                .iter()
                .map(String::as_str)
                .find(|p| blobs::parse_pin(p).is_some_and(|(file, _)| file == name))
                .ok_or_else(unpinned)
        })
        .collect::<Result<Vec<&str>, _>>()?;
    let dir = ensure_files(
        "gpu firmware",
        &pin.commit,
        &pins,
        &rpi.gpu_firmware.upstream,
        cache_root,
        step,
    )?;
    pins.iter()
        .map(|p| blobs::verify_to(&dir, p, stage_dir))
        .collect()
}

/// Publish `bytes` as `dir/file` once they hash to `expected`, the pin's hex digest.
///
/// Every build of one commit shares `dir`, and two of them can find it cold at once.
/// Each writer therefore stages into a temp of its own, created exclusively beside the
/// target as `.<file>.<random>.partial`, and renames it over the target. The rename
/// replaces atomically, so a reader finds no file or a whole one, never a mix of two
/// writers' bytes. Both writers publish the same verified bytes, so the rename that
/// happens second changes nothing. A rename that fails while the target already hashes
/// to `expected` is a concurrent build's publication, and counts as success.
///
/// The temp is fsynced before the rename and the directory is not. After a crash the
/// name is therefore either absent, a miss the next build fills, or a complete file. A
/// cache owes no more durability than that. A writer killed mid-stage leaves its temp,
/// which [`sweep_stale_temps`](crate::gc::sweep_stale_temps) removes once it is stale.
/// The sweep's minimum age keeps it from removing a live writer's temp. Any failure here
/// removes the temp.
///
/// # Errors
///
/// [`EngineError::BlobMismatch`] when `bytes` do not hash to `expected`, with nothing
/// written. An I/O error from staging or renaming the file.
fn publish(dir: &Path, file: &str, expected: &str, bytes: &[u8]) -> Result<(), EngineError> {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let actual = blobs::sha256_hex(bytes);
    if actual != expected {
        return Err(EngineError::BlobMismatch {
            filename: file.to_string(),
            expected: expected.to_string(),
            actual,
        });
    }
    let target = dir.join(file);
    // 0o666 under the umask, the mode a plain `fs::write` gives a file, rather than a
    // temp file's 0o600: the temp becomes the cache entry.
    let mut tmp = tempfile::Builder::new()
        .prefix(&format!(".{file}."))
        .suffix(".partial")
        .permissions(std::fs::Permissions::from_mode(0o666))
        .tempfile_in(dir)
        .map_err(|s| EngineError::io(dir, s))?;
    tmp.write_all(bytes)
        .map_err(|s| EngineError::io(tmp.path(), s))?;
    tmp.as_file()
        .sync_all()
        .map_err(|s| EngineError::io(tmp.path(), s))?;
    match tmp.persist(&target) {
        Ok(_) => Ok(()),
        // The error contains the temp, and dropping it removes the file.
        Err(_) if cached(&target, expected) => Ok(()),
        Err(e) => Err(EngineError::io(&target, e.error)),
    }
}

/// Whether `path` exists and hashes to `hex`. Unreadable counts as absent.
fn cached(path: &Path, hex: &str) -> bool {
    blobs::sha256_file(path).is_ok_and(|(_, actual)| actual == hex)
}

/// The error for a listed file the commit does not contain.
fn missing(upstream: &BlobUpstream, commit: &str, file: &str) -> EngineError {
    EngineError::BlobFileMissing {
        file: file.to_string(),
        dir: upstream.dir.clone(),
        repo: upstream.git.clone(),
        commit: commit.to_string(),
    }
}

/// Whether `error` is a server's answer that it does not serve the commit asked for by
/// id, rather than a fetch that failed on the way. The three are git's own texts: from a
/// server that lacks the commit or hides it, and from the client when the server's
/// protocol only serves what it advertises.
fn refused_by_id(error: &EngineError) -> bool {
    matches!(error, EngineError::GitFailed { stderr, .. }
        if ["not our ref", "unadvertised object", "couldn't find remote ref"]
            .iter()
            .any(|refusal| stderr.contains(refusal)))
}

/// The first 12 hex digits of a commit, for log lines.
fn short(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

/// A throwaway partial-clone repository the fetches land in. Removed on drop.
struct Scratch {
    tmp: tempfile::TempDir,
}

impl Scratch {
    fn new() -> Result<Self, EngineError> {
        let tmp = tempfile::Builder::new()
            .prefix("boot2deb-blobs-")
            .tempdir()
            .map_err(|s| EngineError::io(&std::env::temp_dir(), s))?;
        let scratch = Scratch { tmp };
        scratch.git(
            &["init", "-q"],
            "init a scratch repository for blobs",
            false,
        )?;
        Ok(scratch)
    }

    /// Run `git` in the scratch repository. `network` bounds a stalled transfer, for
    /// the commands that fetch: `fetch` itself and the reads that fill in a blob.
    fn git(&self, args: &[&str], context: &str, network: bool) -> Result<Output, EngineError> {
        let mut cmd = crate::git::command(Some(self.tmp.path()));
        if network {
            build::bound_git_network(&mut cmd);
        }
        let out = cmd
            .args(args)
            .output()
            .map_err(|source| EngineError::GitSpawn {
                context: context.to_string(),
                source,
            })?;
        if out.status.success() {
            Ok(out)
        } else {
            Err(EngineError::GitFailed {
                context: context.to_string(),
                status: out.status.code(),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            })
        }
    }

    /// Fetch `rev` of `url` with no file contents and return the commit it refers to.
    fn fetch(&self, url: &str, rev: &str, extra: &[&str]) -> Result<String, EngineError> {
        build::reject_optionlike("source", url)?;
        build::reject_optionlike("ref", rev)?;
        let mut args = vec!["fetch", "--quiet", "--filter=blob:none"];
        args.extend_from_slice(extra);
        args.extend_from_slice(&["--end-of-options", url, rev]);
        self.git(&args, &format!("fetch {rev} from {url}"), true)?;
        let out = self.git(
            &["rev-parse", "--verify", "FETCH_HEAD^{commit}"],
            "read the fetched blob commit",
            false,
        )?;
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// Fetch exactly `commit`, or answer `false` when the repository does not have it. A
    /// server that serves a commit by its id (GitHub does) takes one depth-1 fetch. One
    /// that does not is asked for the whole history of the upstream's ref, still without
    /// file contents, and the commit has to be in it.
    ///
    /// `false` needs both halves to be conclusive: a refusal by the server, and a
    /// complete history without the commit. Any other failure is returned as the error
    /// it is.
    fn fetch_commit(&self, upstream: &BlobUpstream, commit: &str) -> Result<bool, EngineError> {
        let by_id = match self.fetch(&upstream.git, commit, &["--depth", "1"]) {
            Ok(_) => return Ok(true),
            Err(e) => e,
        };
        self.fetch(&upstream.git, &upstream.git_ref, &[])?;
        // Listed, not looked up: a lookup of a commit this partial clone lacks makes git
        // ask the remote for it, so its failure could be the network's again.
        let history = self.git(
            &["rev-list", "FETCH_HEAD"],
            &format!("list the history of {}", upstream.git_ref),
            false,
        )?;
        if String::from_utf8_lossy(&history.stdout)
            .lines()
            .any(|c| c == commit)
        {
            Ok(true)
        } else if refused_by_id(&by_id) {
            Ok(false)
        } else {
            Err(by_id)
        }
    }

    /// The names in `files` that `commit` has no regular file for under `dir`, in the
    /// order given. Read from the fetched trees, so no file content is fetched.
    fn missing<'f>(
        &self,
        commit: &str,
        dir: &str,
        files: &[&'f str],
    ) -> Result<Vec<&'f str>, EngineError> {
        let prefix = format!("{}/", dir.trim_end_matches('/'));
        let out = self.git(
            &["ls-tree", "--end-of-options", commit, "--", &prefix],
            &format!("list {prefix} at {commit}"),
            false,
        )?;
        let listing = String::from_utf8_lossy(&out.stdout);
        let present: std::collections::BTreeSet<&str> = listing
            .lines()
            .filter_map(|line| {
                // `<mode> <type> <object>\t<path>`: only regular files are blobs to pin.
                let (meta, path) = line.split_once('\t')?;
                (meta.split(' ').nth(1) == Some("blob")).then_some(path)
            })
            .filter_map(|path| path.strip_prefix(&prefix))
            .collect();
        Ok(files
            .iter()
            .copied()
            .filter(|f| !present.contains(f))
            .collect())
    }

    /// The bytes of `dir/file` at `commit`. git fetches the one object on demand.
    fn read(&self, commit: &str, dir: &str, file: &str) -> Result<Vec<u8>, EngineError> {
        let path = format!("{commit}:{}/{file}", dir.trim_end_matches('/'));
        Ok(self
            .git(&["cat-file", "blob", &path], &format!("read {path}"), true)?
            .stdout)
    }

    /// Read every file, which [`missing`](Self::missing) has already found present.
    fn read_all(
        &self,
        upstream: &BlobUpstream,
        commit: &str,
        files: &[&str],
    ) -> Result<Resolved, EngineError> {
        let files = files
            .iter()
            .map(|f| Ok((f.to_string(), self.read(commit, &upstream.dir, f)?)))
            .collect::<Result<_, EngineError>>()?;
        Ok(Resolved {
            commit: commit.to_string(),
            files,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::Event;
    use boot2deb_core::lock::{BlobsPin, GpuFirmwarePin};
    use std::process::Command;

    /// Run git in `dir`, asserting success, and return trimmed stdout.
    fn git_in(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// An rkbin-shaped origin: `bin/rk35/` holding the given files, one commit per
    /// call to [`commit`]. It serves partial clones and commits by id, as GitHub does.
    fn origin(dir: &Path) -> BlobUpstream {
        std::fs::create_dir_all(dir.join("bin/rk35")).unwrap();
        git_in(dir, &["init", "-q", "-b", "master"]);
        git_in(dir, &["config", "user.email", "t@t"]);
        git_in(dir, &["config", "user.name", "t"]);
        git_in(dir, &["config", "uploadpack.allowFilter", "true"]);
        git_in(dir, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
        BlobUpstream {
            git: format!("file://{}", dir.display()),
            git_ref: "master".into(),
            dir: "bin/rk35".into(),
        }
    }

    /// Replace the origin's `bin/rk35/` with `files` and commit; return the commit.
    fn commit(dir: &Path, files: &[(&str, &[u8])]) -> String {
        let rk35 = dir.join("bin/rk35");
        std::fs::remove_dir_all(&rk35).unwrap();
        std::fs::create_dir_all(&rk35).unwrap();
        for (name, bytes) in files {
            std::fs::write(rk35.join(name), bytes).unwrap();
        }
        std::fs::write(dir.join("README"), files.len().to_string()).unwrap();
        git_in(dir, &["add", "-A"]);
        git_in(dir, &["commit", "-q", "-m", "release"]);
        git_in(dir, &["rev-parse", "HEAD"])
    }

    fn lock_pin(up: &BlobUpstream, commit: &str, tpl: &str, bytes: &[u8]) -> BlobsPin {
        BlobsPin {
            source: up.git.clone(),
            reference: up.git_ref.clone(),
            commit: commit.to_string(),
            atf: None,
            tpl: blobs::pin(tpl, bytes),
            bl32: None,
        }
    }

    #[test]
    fn a_fetch_that_failed_on_the_way_is_not_the_repository_lacking_the_commit() {
        let failed = |stderr: &str| EngineError::GitFailed {
            context: "fetch".into(),
            status: Some(128),
            stderr: stderr.into(),
        };
        assert!(refused_by_id(&failed(
            "fatal: remote error: upload-pack: not our ref 0123"
        )));
        assert!(refused_by_id(&failed(
            "error: Server does not allow request for unadvertised object 0123"
        )));
        for network in [
            "fatal: unable to access 'https://example.com/': Could not resolve host: example.com",
            "error: RPC failed; curl 28 Operation too slow",
            "fatal: early EOF",
        ] {
            assert!(!refused_by_id(&failed(network)), "{network}");
        }
    }

    #[test]
    fn an_unreachable_repository_is_an_error_whatever_was_pinned() {
        let up = BlobUpstream {
            git: "file:///nonexistent/rkbin".into(),
            git_ref: "main".into(),
            dir: "bin/rk35".into(),
        };
        let keep = "0123456789".repeat(4);
        assert!(matches!(
            resolve(&up, Some(&keep), &["ddr_v1.bin"]),
            Err(EngineError::GitFailed { .. })
        ));
    }

    #[test]
    fn update_keeps_a_commit_that_still_has_every_file_and_moves_when_it_does_not() {
        let tmp = tempfile::tempdir().unwrap();
        let o = tmp.path().join("rkbin");
        let up = origin(&o);
        let first = commit(
            &o,
            &[("bl31_v1.elf", b"bl31 one"), ("ddr_v1.bin", b"ddr one")],
        );
        // rkbin replaces a blob's old version when it publishes a new one.
        let second = commit(
            &o,
            &[("bl31_v2.elf", b"bl31 two"), ("ddr_v1.bin", b"ddr one")],
        );

        // The first update has nothing to keep: the head is pinned.
        let r = resolve(&up, None, &["ddr_v1.bin"]).unwrap();
        assert_eq!(r.commit, second);
        assert_eq!(
            r.files,
            vec![("ddr_v1.bin".to_string(), b"ddr one".to_vec())]
        );

        // A later update keeps the locked commit while it has every file, even though
        // the branch has moved on and the old BL31 is gone from the head.
        let r = resolve(&up, Some(&first), &["bl31_v1.elf", "ddr_v1.bin"]).unwrap();
        assert_eq!(r.commit, first);
        assert_eq!(r.files[0].1, b"bl31 one");

        // A layer naming the new file moves the pin to the head.
        let r = resolve(&up, Some(&first), &["bl31_v2.elf", "ddr_v1.bin"]).unwrap();
        assert_eq!(r.commit, second);

        // A commit the repository dropped is replaced by the head.
        let dropped = "0123456789".repeat(4);
        let r = resolve(&up, Some(&dropped), &["ddr_v1.bin"]).unwrap();
        assert_eq!(r.commit, second);

        // A file the head no longer has is named in the error.
        match resolve(&up, None, &["bl31_v1.elf"]) {
            Err(EngineError::BlobFileMissing { file, commit, .. }) => {
                assert_eq!(file, "bl31_v1.elf");
                assert_eq!(commit, second);
            }
            other => panic!("expected BlobFileMissing, got {other:?}"),
        }
    }

    #[test]
    fn ensure_files_fetches_verifies_caches_and_then_stays_offline() {
        let tmp = tempfile::tempdir().unwrap();
        let o = tmp.path().join("rkbin");
        let up = origin(&o);
        let first = commit(&o, &[("ddr.bin", b"ddr"), ("other.bin", b"not asked for")]);
        commit(&o, &[("ddr2.bin", b"newer")]);
        let cache = tmp.path().join("cache");
        let sink = |_e: Event| {};
        let pin = lock_pin(&up, &first, "ddr.bin", b"ddr");

        // A historical commit, fetched by id; only the requested file is materialized.
        let dir = ensure_files(
            "rkbin",
            &pin.commit,
            &[pin.tpl.as_str()],
            &up,
            &cache,
            &Step::start(&sink, "t"),
        )
        .unwrap();
        assert_eq!(dir, cache.join(&first));
        assert_eq!(std::fs::read(dir.join("ddr.bin")).unwrap(), b"ddr");
        assert!(!dir.join("other.bin").exists());

        // A hit reads no network: the origin is gone and the call still succeeds.
        std::fs::remove_dir_all(&o).unwrap();
        let again = ensure_files(
            "rkbin",
            &pin.commit,
            &[pin.tpl.as_str()],
            &up,
            &cache,
            &Step::start(&sink, "t"),
        )
        .unwrap();
        assert_eq!(again, dir);

        // A damaged cache entry is not trusted: it is fetched again, which now fails.
        std::fs::write(dir.join("ddr.bin"), b"damaged").unwrap();
        assert!(ensure_files(
            "rkbin",
            &pin.commit,
            &[pin.tpl.as_str()],
            &up,
            &cache,
            &Step::start(&sink, "t")
        )
        .is_err());
    }

    /// The GPU firmware comes back in the order the SoC lists it, whatever order the
    /// lock lists its pins in, each a verified copy in the stage directory. A board on
    /// another boot method has none, and a lock without the pin is reported.
    #[test]
    fn gpu_firmware_stages_the_files_the_soc_names_in_its_order() {
        let tmp = tempfile::tempdir().unwrap();
        let o = tmp.path().join("firmware");
        let up = origin(&o);
        let mut build = boot2deb_core::resolve_recipe(
            &crate::test_support::repo_root(),
            "raspberrypi-zero-w/forky",
            &boot2deb_core::Overrides::default(),
        )
        .unwrap();
        let boot2deb_core::model::ResolvedBoot::RpiFirmware(rpi) = &mut build.boot else {
            panic!("the Zero W boots through the GPU firmware");
        };
        rpi.gpu_firmware.upstream = up.clone();
        let named = rpi.gpu_firmware.files.clone();
        let mut files: Vec<(&str, Vec<u8>)> = named
            .iter()
            .map(|name| (name.as_str(), format!("{name} bytes").into_bytes()))
            .collect();
        let c = {
            let mut all: Vec<(&str, &[u8])> =
                files.iter().map(|(n, b)| (*n, b.as_slice())).collect();
            all.push(("start_x.elf", b"not named"));
            commit(&o, &all)
        };
        files.reverse();
        let mut lock = crate::test_support::rk1_lock();
        lock.gpu_firmware = Some(GpuFirmwarePin {
            source: up.git.clone(),
            reference: up.git_ref.clone(),
            commit: c.clone(),
            files: files.iter().map(|(n, b)| blobs::pin(n, b)).collect(),
        });
        let sink = |_e: Event| {};
        let step = Step::start(&sink, "t");
        let cache = tmp.path().join("cache");
        let stage = tmp.path().join("stage");

        let staged = gpu_firmware(&build, &lock, &cache, &stage, &step).unwrap();
        let names: Vec<&str> = staged
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(names, named);
        for path in &staged {
            assert!(path.starts_with(&stage));
            let name = path.file_name().unwrap().to_str().unwrap();
            assert_eq!(
                std::fs::read(path).unwrap(),
                format!("{name} bytes").into_bytes()
            );
        }
        assert!(!cache.join(&c).join("start_x.elf").exists());

        let rk1 = crate::test_support::rk1_build();
        assert!(gpu_firmware(&rk1, &lock, &cache, &stage, &step)
            .unwrap()
            .is_empty());
        lock.gpu_firmware = None;
        assert!(matches!(
            gpu_firmware(&build, &lock, &cache, &stage, &step),
            Err(EngineError::MissingPin {
                what: "gpu_firmware",
                ..
            })
        ));
    }

    #[test]
    fn ensure_files_refuses_bytes_that_differ_from_the_pin() {
        let tmp = tempfile::tempdir().unwrap();
        let o = tmp.path().join("rkbin");
        let up = origin(&o);
        let c = commit(&o, &[("ddr.bin", b"what upstream has")]);
        let cache = tmp.path().join("cache");
        let sink = |_e: Event| {};
        let pin = lock_pin(&up, &c, "ddr.bin", b"what the lock expects");
        assert!(matches!(
            ensure_files(
                "rkbin",
                &pin.commit,
                &[pin.tpl.as_str()],
                &up,
                &cache,
                &Step::start(&sink, "t")
            ),
            Err(EngineError::BlobMismatch { .. })
        ));
        // Nothing unverified is left for a later build to trust.
        assert!(!cache.join(&c).join("ddr.bin").exists());
    }

    /// Two builds sharing a pin can both find its cache cold. Every round clears the
    /// entry and has two writers publish it at once. Every publish succeeds, the entry
    /// is whole after each round, and no temp outlives the race.
    #[test]
    fn concurrent_cold_cache_publishes_of_one_pin_all_succeed() {
        const ROUNDS: usize = 50;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let target = dir.join("ddr.bin");
        // Large enough that one writer is still staging while the other renames.
        let bytes: Vec<u8> = (0..256 * 1024u32).map(|i| (i % 251) as u8).collect();
        let hex = blobs::sha256_hex(&bytes);
        let barrier = std::sync::Barrier::new(2);
        let failures: Vec<String> = std::thread::scope(|s| {
            let writers: Vec<_> = (0..2)
                .map(|_| {
                    s.spawn(|| {
                        // Failures are collected, not asserted: a writer that panicked
                        // would leave the other waiting at the barrier for ever.
                        let mut failures = Vec::new();
                        for round in 0..ROUNDS {
                            if barrier.wait().is_leader() {
                                let _ = std::fs::remove_file(&target);
                            }
                            barrier.wait();
                            if let Err(e) = publish(dir, "ddr.bin", &hex, &bytes) {
                                failures.push(format!("round {round}: {e}"));
                            }
                            barrier.wait();
                            if !cached(&target, &hex) {
                                failures.push(format!("round {round}: the entry is not whole"));
                            }
                        }
                        failures
                    })
                })
                .collect();
            writers
                .into_iter()
                .flat_map(|w| w.join().unwrap())
                .collect()
        });
        assert!(failures.is_empty(), "{failures:#?}");
        let left: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, vec!["ddr.bin"], "a temp outlived its publish");
    }

    #[test]
    fn publish_refuses_bytes_that_differ_from_the_pin_and_writes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let expected = blobs::sha256_hex(b"what the lock expects");
        assert!(matches!(
            publish(tmp.path(), "ddr.bin", &expected, b"something else"),
            Err(EngineError::BlobMismatch { .. })
        ));
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_missing_file_and_a_subdirectory_of_the_same_name_are_both_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let o = tmp.path().join("rkbin");
        let up = origin(&o);
        commit(&o, &[("ddr.bin", b"ddr")]);
        std::fs::create_dir_all(o.join("bin/rk35/sub.bin")).unwrap();
        std::fs::write(o.join("bin/rk35/sub.bin/x"), b"x").unwrap();
        git_in(&o, &["add", "-A"]);
        git_in(&o, &["commit", "-q", "-m", "a directory named like a blob"]);
        let head = git_in(&o, &["rev-parse", "HEAD"]);
        let scratch = Scratch::new().unwrap();
        scratch.fetch_commit(&up, &head).unwrap();
        assert_eq!(
            scratch
                .missing(&head, "bin/rk35", &["ddr.bin", "sub.bin", "gone.bin"])
                .unwrap(),
            vec!["sub.bin", "gone.bin"]
        );
    }
}
