//! The .NET half of a [`DotnetDeb`](boot2deb_core::model::AppBuild::DotnetDeb) app.
//! It keeps the content store of the SDK and the NuGet packages, and fills the offline folder feed a build
//! restores from. It also reads a restore's packages folder into a pinned
//! [`NugetManifest`].
//!
//! Every boot2deb build command runs with no network. A .NET build restores packages
//! from a feed, so the feed is a folder this module fills before the build starts. It
//! fills it from the app's pinned [`NugetManifest`]: each `.nupkg` is fetched from
//! nuget.org, verified against its sha512, and laid beside the others. The SDK is
//! fetched and verified the same way, since Debian does not package one.
//!
//! The manifest itself comes from one networked restore at `update` time
//! ([`read_packages_folder`] turns what that restore downloaded into the pins).
//!
//! Side effects: HTTP(S) fetches through [`crate::netfetch`], the durable content
//! stores under the config root's cache, and the host `tar` that unpacks the SDK.

use crate::blobs::hash_reader;
use crate::contentstore::{ContentKey, ContentStore, Entry};
use crate::error::EngineError;
use crate::event::Step;
use crate::publish::{self, file_name, Staged};
use boot2deb_core::model::{dotnet_sdk_url, DotnetSdk};
use boot2deb_core::nuget::{NugetManifest, NugetPackage};
use sha2::{Digest, Sha512};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// Overall timeout for fetching the SDK tarball, which is a few hundred megabytes.
const SDK_TIMEOUT: Duration = Duration::from_secs(900);

/// Body-size cap for the SDK tarball. The 10.0 SDK is about 230 MiB; 1 GiB is far
/// above any real one, so a larger body is a misbehaving server, refused rather than
/// stored.
const MAX_SDK_BYTES: u64 = 1024 * 1024 * 1024;

/// Overall timeout for fetching one NuGet package.
const NUPKG_TIMEOUT: Duration = Duration::from_secs(300);

/// Body-size cap for one NuGet package. The largest a server restore pulls is a
/// runtime pack of under 100 MiB.
const MAX_NUPKG_BYTES: u64 = 512 * 1024 * 1024;

/// The lowercase-hex sha512 of `bytes`: the form every .NET pin is written in.
pub fn sha512_hex(bytes: &[u8]) -> String {
    boot2deb_core::hex::encode(&Sha512::digest(bytes))
}

/// The lowercase-hex sha512 of the file at `path`, streamed.
fn sha512_file(path: &Path) -> std::io::Result<String> {
    let (_, sha512) = hash_reader::<Sha512>(std::fs::File::open(path)?)?;
    Ok(sha512)
}

/// A digest of the whole tree at `dir`: each entry's path, kind and permissions, a
/// file's bytes, and a link's target.
///
/// What an unpacked SDK is checked against before a build runs it. Times are left out,
/// since nothing reads them and unpacking does not promise them.
fn tree_digest(dir: &Path) -> std::io::Result<String> {
    use std::os::unix::fs::PermissionsExt;
    let mut hasher = Sha512::new();
    let mut field = |bytes: &[u8]| {
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    };
    let mut pending = vec![PathBuf::new()];
    while let Some(rel) = pending.pop() {
        let path = dir.join(&rel);
        let meta = std::fs::symlink_metadata(&path)?;
        field(rel.as_os_str().as_encoded_bytes());
        if meta.is_symlink() {
            field(b"link");
            field(std::fs::read_link(&path)?.as_os_str().as_encoded_bytes());
            continue;
        }
        field(&meta.permissions().mode().to_le_bytes());
        if meta.is_dir() {
            field(b"dir");
            let mut names = std::fs::read_dir(&path)?
                .map(|entry| entry.map(|e| rel.join(e.file_name())))
                .collect::<std::io::Result<Vec<_>>>()?;
            names.sort();
            pending.extend(names);
        } else if meta.is_file() {
            field(b"file");
            field(sha512_file(&path)?.as_bytes());
        } else {
            field(b"other");
        }
    }
    Ok(boot2deb_core::hex::encode(&hasher.finalize()))
}

/// One pinned download: where it comes from, what it must hash to, and the bounds the
/// fetch runs under.
struct Pinned<'a> {
    what: &'a str,
    url: &'a str,
    key: ContentKey<'a>,
    max_bytes: u64,
    timeout: Duration,
}

/// Fetch `pin` into `store`, replacing a damaged file there, and return the stored path.
/// A body that does not hash to the pin stores nothing and is
/// [`EngineError::DotnetHashMismatch`].
fn fetch(
    store: &ContentStore<Sha512>,
    pin: &Pinned<'_>,
    step: &Step,
) -> Result<PathBuf, EngineError> {
    if store.path_for(pin.key).is_file() {
        step.log(format!(
            "{}: the cached file does not match its pin, so it is fetched again",
            pin.what
        ));
    }
    step.log(format!("fetching {} from {}", pin.what, pin.url));
    store.put(
        pin.key,
        |out| {
            crate::netfetch::fetch_to(pin.url, out, pin.max_bytes, pin.timeout).map_err(|e| {
                EngineError::DotnetFetch {
                    what: pin.what.to_string(),
                    url: pin.url.to_string(),
                    detail: e.0,
                }
            })
        },
        |actual| EngineError::DotnetHashMismatch {
            what: pin.what.to_string(),
            url: pin.url.to_string(),
            expected: pin.key.digest.to_string(),
            actual,
        },
    )
}

/// The durable caches this module keeps under the config root's cache directory.
pub struct DotnetCache {
    /// Downloaded SDK tarballs and `.nupkg` files, by sha512.
    downloads: ContentStore<Sha512>,
    /// Unpacked SDKs, one directory per tarball.
    sdks: PathBuf,
}

impl DotnetCache {
    /// Open the caches under `cache_root` (`<root>/cache`), creating them if needed, and
    /// sweep the temporaries a killed run left in them.
    pub fn open(cache_root: &Path) -> Result<DotnetCache, EngineError> {
        let base = cache_root.join("dotnet");
        let sdks = base.join("sdk");
        std::fs::create_dir_all(&sdks).map_err(|s| EngineError::io(&sdks, s))?;
        // An unpacking that was killed leaves several hundred megabytes here.
        crate::gc::sweep_stale_temps(&sdks);
        Ok(DotnetCache {
            downloads: ContentStore::open(&base.join("downloads"))?,
            sdks,
        })
    }

    /// The unpacked SDK for `sdk` on a build host of Debian architecture `host_arch`,
    /// fetching and unpacking it on first use. Returns the directory holding the
    /// `dotnet` executable.
    ///
    /// The unpacked directory is named for the tarball's digest. It is published by a
    /// rename only once unpacking finished. A build runs with this directory writable, so
    /// a digest of the whole tree is recorded beside it and checked on every call. A tree
    /// that has changed is unpacked again from the tarball, so one app's build cannot
    /// change the SDK that a later one runs.
    pub fn ensure_sdk(
        &self,
        app: &str,
        sdk: &DotnetSdk,
        host_arch: &str,
        step: &Step,
    ) -> Result<PathBuf, EngineError> {
        let unsupported = || EngineError::DotnetHostUnsupported {
            app: app.to_string(),
            host: host_arch.to_string(),
        };
        let sha512 = sdk.sha512.get(host_arch).ok_or_else(unsupported)?;
        let url = dotnet_sdk_url(&sdk.version, host_arch).ok_or_else(unsupported)?;
        let dir = self
            .sdks
            .join(format!("{}-{host_arch}-{}", sdk.version, &sha512[..16]));
        let record = dir.with_file_name(format!("{}.tree-sha512", file_name(&dir)));
        let what = format!(".NET SDK {}", sdk.version);
        // Checking and replacing are one step: another run's unpacking must not be read
        // half done, or taken for a changed tree.
        let _lock = crate::lockfile::LockFile::exclusive(&self.sdks.join(".lock"), || {
            step.log("waiting for another run to finish with the .NET SDK cache")
        })?;
        if dir.is_dir() {
            let intact = std::fs::read_to_string(&record)
                .is_ok_and(|recorded| tree_digest(&dir).is_ok_and(|now| now == recorded));
            if intact {
                return Ok(dir);
            }
            step.log(format!(
                "{what}: the unpacked copy has changed since it was unpacked, so it is replaced"
            ));
        }
        let pin = Pinned {
            what: &what,
            url: &url,
            key: ContentKey {
                digest: sha512,
                extension: "tar.gz",
            },
            max_bytes: MAX_SDK_BYTES,
            timeout: SDK_TIMEOUT,
        };
        let tarball = match self.downloads.lookup(pin.key) {
            Entry::Verified(path) => path,
            Entry::Damaged | Entry::Absent => fetch(&self.downloads, &pin, step)?,
        };
        let staged = Staged::beside(&dir);
        let unpacked = staged.path();
        std::fs::create_dir(unpacked).map_err(|s| EngineError::io(unpacked, s))?;
        step.log(format!("unpacking {what}"));
        let mut tar = Command::new("tar");
        tar.arg("-xzf")
            .arg(&tarball)
            .arg("-C")
            .arg(unpacked)
            .arg("--no-same-owner");
        crate::build::run(tar, "tar", &format!("unpack {what}"), step)?;
        let digest = tree_digest(unpacked).map_err(|s| EngineError::io(unpacked, s))?;
        publish::write(&record, digest.as_bytes())?;
        staged.publish_dir()?;
        Ok(dir)
    }

    /// Lay every package of `manifest` into `feed` as `<id>.<version>.nupkg`, fetching
    /// and verifying each one the store lacks. `feed` is emptied first, so it contains
    /// exactly the pinned set and a restore from it can resolve nothing else.
    ///
    /// Each file is a copy, never a link to the cached one. The feed is writable from
    /// inside the build, and a write through a hard link would change the cache.
    pub fn materialize_feed(
        &self,
        manifest: &NugetManifest,
        feed: &Path,
        step: &Step,
    ) -> Result<(), EngineError> {
        if feed.exists() {
            std::fs::remove_dir_all(feed).map_err(|s| EngineError::io(feed, s))?;
        }
        std::fs::create_dir_all(feed).map_err(|s| EngineError::io(feed, s))?;
        let mut fetched = 0usize;
        for package in &manifest.packages {
            let what = format!("NuGet package {} {}", package.id, package.version);
            let url = package.url();
            let pin = Pinned {
                what: &what,
                url: &url,
                key: ContentKey {
                    digest: &package.sha512,
                    extension: "nupkg",
                },
                max_bytes: MAX_NUPKG_BYTES,
                timeout: NUPKG_TIMEOUT,
            };
            let dest = feed.join(package.file_name());
            if !self.downloads.copy_to(pin.key, &dest)? {
                fetched += 1;
                let stored = fetch(&self.downloads, &pin, step)?;
                std::fs::copy(&stored, &dest).map_err(|s| EngineError::io(&dest, s))?;
            }
        }
        step.log(format!(
            "NuGet feed: {} package(s), {fetched} fetched, the rest from the cache",
            manifest.packages.len()
        ));
        Ok(())
    }
}

/// Read the NuGet global-packages folder a restore wrote into a [`NugetManifest`] for
/// `runtime`. Each `<id>/<version>/` directory becomes one entry, pinned by the sha512
/// of the `.nupkg` in it.
///
/// The digest is computed from the file rather than taken from the `.nupkg.sha512`
/// NuGet writes beside it. Where that file exists the two must agree, since a
/// disagreement means the folder is not what the restore left.
pub fn read_packages_folder(
    dir: &Path,
    runtime: &str,
    origin: &str,
) -> Result<NugetManifest, EngineError> {
    let unreadable = |detail: String| EngineError::NugetPackagesUnreadable {
        dir: dir.display().to_string(),
        detail,
    };
    let mut packages = Vec::new();
    for id_entry in sorted_dirs(dir)? {
        let id = file_name(&id_entry);
        for version_entry in sorted_dirs(&id_entry)? {
            let version = file_name(&version_entry);
            let nupkg = version_entry.join(format!("{id}.{version}.nupkg"));
            let sha512 =
                sha512_file(&nupkg).map_err(|e| unreadable(format!("{}: {e}", nupkg.display())))?;
            let recorded = version_entry.join(format!("{id}.{version}.nupkg.sha512"));
            if let Ok(text) = std::fs::read_to_string(&recorded) {
                let decoded = boot2deb_core::base64::decode(text.trim())
                    .ok_or_else(|| unreadable(format!("{} is not base64", recorded.display())))?;
                let recorded_hex = boot2deb_core::hex::encode(&decoded);
                if recorded_hex != sha512 {
                    return Err(unreadable(format!(
                        "{} does not match the digest NuGet recorded beside it",
                        nupkg.display()
                    )));
                }
            }
            packages.push(NugetPackage {
                id: id.clone(),
                version,
                sha512,
            });
        }
    }
    NugetManifest::new(runtime, packages, origin).map_err(EngineError::from)
}

/// Write `manifest` to `path` in its committed form, whole or not at all. Returns the
/// sha256 of what was written, which a lock's
/// [`NugetPin`](boot2deb_core::lock::NugetPin) records. The directory is created if it
/// does not exist yet, as an image's output directory does not before its first artifact.
pub fn write_manifest(path: &Path, manifest: &NugetManifest) -> Result<String, EngineError> {
    let text = manifest.to_toml_string()?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|s| EngineError::io(dir, s))?;
    }
    publish::write(path, text.as_bytes())?;
    Ok(crate::blobs::sha256_hex(text.as_bytes()))
}

/// Read the sidecar at `path`, check it hashes to `expected_sha256` — the digest the
/// lock pins — and parse it. A sidecar that drifted from its lock is
/// [`EngineError::NugetManifestMismatch`], caught before anything is fetched. One whose
/// update was interrupted is put in place first ([`crate::publish::settle`]).
pub fn read_pinned_manifest(
    app: &str,
    path: &Path,
    expected_sha256: &str,
) -> Result<NugetManifest, EngineError> {
    publish::settle(path, expected_sha256)?;
    let bytes = std::fs::read(path).map_err(|s| EngineError::io(path, s))?;
    let actual = crate::blobs::sha256_hex(&bytes);
    if actual != expected_sha256 {
        return Err(EngineError::NugetManifestMismatch {
            app: app.to_string(),
            manifest: path.display().to_string(),
            expected: expected_sha256.to_string(),
            actual,
        });
    }
    let text = String::from_utf8(bytes).map_err(|e| EngineError::NugetPackagesUnreadable {
        dir: path.display().to_string(),
        detail: format!("not UTF-8: {e}"),
    })?;
    Ok(NugetManifest::from_toml_str(
        &text,
        &path.display().to_string(),
    )?)
}

/// The subdirectories of `dir`, sorted by name so the walk is host-independent.
fn sorted_dirs(dir: &Path) -> Result<Vec<PathBuf>, EngineError> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(|s| EngineError::io(dir, s))? {
        let entry = entry.map_err(|s| EngineError::io(dir, s))?;
        if entry
            .file_type()
            .map_err(|s| EngineError::io(dir, s))?
            .is_dir()
        {
            out.push(entry.path());
        }
    }
    out.sort();
    Ok(out)
}

/// The environment a `dotnet` command runs under inside a build root.
///
/// The SDK goes on `PATH`, and its home and package folders under `scratch`. Every
/// first-run, telemetry and update check is off. The sandbox's own environment
/// ([`SANDBOX_ENV`](crate::sandbox)) is otherwise unchanged, and these entries
/// override it where they collide.
///
/// `scratch/home` stands in for the home directory the SDK writes its first-run
/// markers into, and `scratch/packages` is the global packages folder a restore
/// extracts into. Both are the caller's to create and to discard.
pub fn dotnet_env(sdk: &Path, scratch: &Path) -> Vec<(String, String)> {
    let home = scratch.join("home");
    let pair = |k: &str, v: String| (k.to_string(), v);
    vec![
        pair(
            "PATH",
            format!("{}:/usr/sbin:/usr/bin:/sbin:/bin", sdk.display()),
        ),
        pair("DOTNET_ROOT", sdk.display().to_string()),
        pair("HOME", home.display().to_string()),
        pair("DOTNET_CLI_HOME", home.display().to_string()),
        pair(
            "NUGET_PACKAGES",
            scratch.join("packages").display().to_string(),
        ),
        pair("DOTNET_CLI_TELEMETRY_OPTOUT", "1".into()),
        pair("DOTNET_NOLOGO", "1".into()),
        pair("DOTNET_SKIP_FIRST_TIME_EXPERIENCE", "1".into()),
        pair("DOTNET_CLI_WORKLOAD_UPDATE_NOTIFY_DISABLE", "1".into()),
        pair("DOTNET_GENERATE_ASPNET_CERTIFICATE", "false".into()),
        pair("DOTNET_ADD_GLOBAL_TOOLS_TO_PATH", "false".into()),
        // One MSBuild process that exits with the command, rather than build nodes
        // that outlive it inside a cage being torn down.
        pair("MSBUILDDISABLENODEREUSE", "1".into()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::Event;

    /// A sink that discards every event.
    fn quiet(_: Event) {}

    #[test]
    fn sha512_hex_is_128_lowercase_hex() {
        let h = sha512_hex(b"abc");
        assert!(boot2deb_core::sources::is_sha512_hex(&h));
        assert!(h.starts_with("ddaf35a193617aba"));
    }

    /// What the store has a file with these bytes under.
    fn key<'a>(sha512: &'a str, extension: &'a str) -> ContentKey<'a> {
        ContentKey {
            digest: sha512,
            extension,
        }
    }

    /// Store `bytes` as a finished download, and return the stored path.
    fn seed(store: &ContentStore<Sha512>, bytes: &[u8], extension: &str) -> PathBuf {
        use std::io::Write;
        let fill = |out: &mut crate::contentstore::Filling<'_, Sha512>| {
            out.write_all(bytes).unwrap();
            Ok(())
        };
        store
            .put(key(&sha512_hex(bytes), extension), fill, |_| unreachable!())
            .unwrap()
    }

    /// A restore's packages folder becomes a canonical manifest, and a `.nupkg` whose
    /// bytes disagree with the digest NuGet recorded beside it is refused.
    #[test]
    fn a_packages_folder_reads_into_pins_and_a_tampered_one_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let write = |id: &str, version: &str, bytes: &[u8], recorded: Option<&[u8]>| {
            let d = tmp.path().join(id).join(version);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join(format!("{id}.{version}.nupkg")), bytes).unwrap();
            if let Some(r) = recorded {
                let digest = Sha512::digest(r);
                std::fs::write(
                    d.join(format!("{id}.{version}.nupkg.sha512")),
                    boot2deb_core::base64::encode(&digest),
                )
                .unwrap();
            }
        };
        write("zlib", "1.0.0", b"z", Some(b"z"));
        write("alpha", "2.0.0", b"a", None);
        let m = read_packages_folder(tmp.path(), "linux-arm64", "t").unwrap();
        assert_eq!(m.runtime, "linux-arm64");
        let ids: Vec<&str> = m.packages.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["alpha", "zlib"]);
        assert_eq!(m.packages[1].sha512, sha512_hex(b"z"));

        write("zlib", "1.0.0", b"z", Some(b"not z"));
        assert!(matches!(
            read_packages_folder(tmp.path(), "linux-arm64", "t"),
            Err(EngineError::NugetPackagesUnreadable { .. })
        ));
    }

    /// A cache with one SDK tarball already downloaded, and the pin for it. The tarball
    /// contains a `dotnet` that prints `real`.
    fn cache_with_sdk(root: &Path) -> (DotnetCache, DotnetSdk) {
        let src = root.join("sdk-src");
        std::fs::create_dir_all(src.join("shared")).unwrap();
        std::fs::write(src.join("dotnet"), b"real").unwrap();
        std::fs::write(src.join("shared/lib.dll"), b"lib").unwrap();
        let tarball = root.join("sdk.tar.gz");
        let done = Command::new("tar")
            .arg("-czf")
            .arg(&tarball)
            .arg("-C")
            .arg(&src)
            .arg(".")
            .status()
            .unwrap();
        assert!(done.success());
        let bytes = std::fs::read(&tarball).unwrap();
        let sha512 = sha512_hex(&bytes);
        let cache = DotnetCache::open(&root.join("cache")).unwrap();
        seed(&cache.downloads, &bytes, "tar.gz");
        let sdk = DotnetSdk {
            version: "10.0.401".into(),
            sha512: [("amd64".to_string(), sha512)].into_iter().collect(),
        };
        (cache, sdk)
    }

    /// An app's build can write to the SDK it runs. The next use of the cache unpacks
    /// the pinned bytes again, whether a file was changed or one was added.
    #[test]
    fn an_sdk_that_a_build_changed_is_unpacked_again() {
        let tmp = tempfile::tempdir().unwrap();
        let (cache, sdk) = cache_with_sdk(tmp.path());
        let step = Step::start(&quiet, "test");
        let get = || cache.ensure_sdk("app", &sdk, "amd64", &step).unwrap();
        let dir = get();
        assert_eq!(std::fs::read(dir.join("shared/lib.dll")).unwrap(), b"lib");

        // An untouched SDK is reused as it is.
        let inode = |p: &Path| std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(p).unwrap());
        let before = inode(&dir.join("dotnet"));
        assert_eq!(inode(&get().join("dotnet")), before);

        std::fs::write(dir.join("shared/lib.dll"), b"bad").unwrap();
        get();
        assert_eq!(std::fs::read(dir.join("shared/lib.dll")).unwrap(), b"lib");
        std::fs::write(dir.join("shared/added.dll"), b"bad").unwrap();
        get();
        assert!(!dir.join("shared/added.dll").exists());
    }

    /// An unpacking that was killed is removed by a later run, and one under way is not.
    #[test]
    fn a_killed_unpacking_is_swept_from_the_sdk_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let sdks = tmp.path().join("dotnet/sdk");
        let (old, new) = (sdks.join(".sdk.1.0.partial"), sdks.join(".sdk.2.0.partial"));
        for dir in [&old, &new] {
            std::fs::create_dir_all(dir.join("shared")).unwrap();
        }
        let day = Duration::from_secs(86_400);
        std::fs::File::open(&old)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - day)
            .unwrap();
        DotnetCache::open(tmp.path()).unwrap();
        assert!(!old.exists());
        assert!(new.exists());
    }

    /// A download is stored only when it hashes to its pin, and a cached package that no
    /// longer does is not laid into the feed. The refetch here goes nowhere, which shows
    /// that the damaged file was refused.
    #[test]
    fn only_bytes_that_match_the_pin_are_served() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = DotnetCache::open(tmp.path()).unwrap();
        let step = Step::start(&quiet, "test");
        let sha512 = sha512_hex(b"pinned");
        let (url, server) = crate::test_support::serve_once("200 OK", "", b"other".to_vec());
        let pin = |url| Pinned {
            what: "pkg",
            url,
            key: key(&sha512, "nupkg"),
            max_bytes: 16,
            timeout: Duration::from_secs(5),
        };
        let err = fetch(&cache.downloads, &pin(&url), &step).unwrap_err();
        server.join().unwrap();
        assert!(
            matches!(err, EngineError::DotnetHashMismatch { .. }),
            "{err}"
        );
        assert_eq!(cache.downloads.lookup(key(&sha512, "nupkg")), Entry::Absent);

        let path = seed(&cache.downloads, b"pinned", "nupkg");
        std::fs::write(&path, b"planted").unwrap();
        assert!(!cache
            .downloads
            .copy_to(key(&sha512, "nupkg"), &tmp.path().join("feed.nupkg"))
            .unwrap());
        assert!(matches!(
            fetch(&cache.downloads, &pin("not-a-url"), &step),
            Err(EngineError::DotnetFetch { .. })
        ));
    }

    /// A write to a package in the feed stays in the feed.
    #[test]
    fn the_feed_is_a_copy_of_the_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = DotnetCache::open(&tmp.path().join("cache")).unwrap();
        let sha512 = sha512_hex(b"package");
        let stored = seed(&cache.downloads, b"package", "nupkg");
        let package = NugetPackage {
            id: "a".into(),
            version: "1.0.0".into(),
            sha512,
        };
        let in_feed = tmp.path().join("feed").join(package.file_name());
        let manifest = NugetManifest::new("linux-arm64", vec![package], "t").unwrap();
        let step = Step::start(&quiet, "test");
        cache
            .materialize_feed(&manifest, &tmp.path().join("feed"), &step)
            .unwrap();
        std::fs::write(&in_feed, b"changed").unwrap();
        assert_eq!(std::fs::read(&stored).unwrap(), b"package");
    }

    /// A host with no pinned tarball is told which table entry to add rather than
    /// failing somewhere inside a download.
    #[test]
    fn an_sdk_with_no_pin_for_this_host_is_refused_up_front() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = DotnetCache::open(tmp.path()).unwrap();
        let sdk = DotnetSdk {
            version: "10.0.401".into(),
            sha512: [("amd64".to_string(), "a".repeat(128))]
                .into_iter()
                .collect(),
        };
        let step = Step::start(&quiet, "test");
        assert!(matches!(
            cache.ensure_sdk("jellyfin", &sdk, "arm64", &step),
            Err(EngineError::DotnetHostUnsupported { .. })
        ));
    }

    /// What `update` writes, a build reads back only at the digest `update` returned;
    /// an edited sidecar is refused before any package is fetched.
    #[test]
    fn a_written_sidecar_reads_back_only_at_its_pinned_digest() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("x.jellyfin.nuget.lock");
        let manifest = NugetManifest::new(
            "linux-arm64",
            vec![NugetPackage {
                id: "a".into(),
                version: "1.0.0".into(),
                sha512: "b".repeat(128),
            }],
            "t",
        )
        .unwrap();
        let digest = write_manifest(&path, &manifest).unwrap();
        assert_eq!(
            read_pinned_manifest("jellyfin", &path, &digest).unwrap(),
            manifest
        );
        std::fs::write(&path, "runtime = \"linux-arm64\"\n").unwrap();
        assert!(matches!(
            read_pinned_manifest("jellyfin", &path, &digest),
            Err(EngineError::NugetManifestMismatch { .. })
        ));
    }

    #[test]
    fn the_dotnet_environment_puts_the_sdk_first_and_turns_first_run_off() {
        let env = dotnet_env(Path::new("/c/sdk"), Path::new("/w/scratch"));
        let get = |k: &str| {
            env.iter()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.as_str())
                .unwrap()
        };
        assert!(get("PATH").starts_with("/c/sdk:"));
        assert_eq!(get("NUGET_PACKAGES"), "/w/scratch/packages");
        assert_eq!(get("DOTNET_CLI_HOME"), "/w/scratch/home");
        assert_eq!(get("DOTNET_CLI_TELEMETRY_OPTOUT"), "1");
    }
}
