//! The .NET half of a [`DotnetDeb`](boot2deb_core::model::AppBuild::DotnetDeb) app.
//! It keeps the SDK and NuGet content stores, and fills the offline folder feed a build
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

use crate::error::EngineError;
use crate::event::Step;
use boot2deb_core::model::{dotnet_sdk_url, DotnetSdk};
use boot2deb_core::nuget::{NugetManifest, NugetPackage};
use sha2::{Digest, Sha512};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// Overall timeout for fetching the SDK tarball, which is a few hundred megabytes.
const SDK_TIMEOUT: Duration = Duration::from_secs(900);

/// Body-size cap for the SDK tarball. The 10.0 SDK is about 230 MiB; 1 GiB is far
/// above any real one, so a larger body is a misbehaving server, refused rather than
/// buffered.
const MAX_SDK_BYTES: u64 = 1024 * 1024 * 1024;

/// Overall timeout for fetching one NuGet package.
const NUPKG_TIMEOUT: Duration = Duration::from_secs(300);

/// Body-size cap for one NuGet package. The largest a server restore pulls is a
/// runtime pack of under 100 MiB.
const MAX_NUPKG_BYTES: u64 = 512 * 1024 * 1024;

/// The lowercase-hex sha512 of `bytes`: the form every .NET pin is written in.
pub fn sha512_hex(bytes: &[u8]) -> String {
    let digest = Sha512::digest(bytes);
    let mut out = String::with_capacity(128);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// A content-addressed store of files under one directory, each named
/// `<sha512>.<extension>` and written only after its bytes hash to that name. A hit is
/// hashed again before it is used, and an entry whose bytes do not match its name is
/// fetched again. Two pins naming identical bytes share an entry.
///
/// Durable: it lives under the config root's cache and outlives any one recipe's work
/// directory, so a second build of the same pins fetches nothing.
pub struct Sha512Store {
    dir: PathBuf,
}

impl Sha512Store {
    /// Open the store rooted at `dir`, creating it if needed, and sweep the `.partial`
    /// temps an interrupted write leaves behind.
    pub fn open(dir: &Path) -> Result<Sha512Store, EngineError> {
        std::fs::create_dir_all(dir).map_err(|s| EngineError::io(dir, s))?;
        crate::gc::sweep_stale_temps(dir);
        Ok(Sha512Store {
            dir: dir.to_path_buf(),
        })
    }

    /// Where the file with hash `sha512` and `extension` lives, present or not.
    pub fn path_for(&self, sha512: &str, extension: &str) -> PathBuf {
        self.dir.join(format!("{sha512}.{extension}"))
    }

    /// Store `bytes` after verifying they hash to `expected`, returning the stored
    /// path. A mismatch stores nothing and is [`EngineError::DotnetHashMismatch`]. The
    /// write is a temp beside the destination renamed into place, so an interrupted
    /// put never leaves a truncated file at that name.
    fn put_bytes(
        &self,
        bytes: &[u8],
        expected: &str,
        extension: &str,
        what: &str,
        url: &str,
    ) -> Result<PathBuf, EngineError> {
        let actual = sha512_hex(bytes);
        if actual != expected {
            return Err(EngineError::DotnetHashMismatch {
                what: what.to_string(),
                url: url.to_string(),
                expected: expected.to_string(),
                actual,
            });
        }
        let dest = self.path_for(expected, extension);
        crate::publish::write(&dest, bytes)?;
        Ok(dest)
    }

    /// The stored file for the pin (`url`, `sha512`), and whether it had to be fetched.
    ///
    /// The stored bytes are hashed on every call. A build runs beside this store as the
    /// same user, so a file's name does not prove its contents.
    fn fetch_pinned(&self, pin: &Pinned, step: &Step) -> Result<(PathBuf, bool), EngineError> {
        let path = self.path_for(pin.sha512, pin.extension);
        if path.is_file() {
            if sha512_file(&path).is_ok_and(|actual| actual == pin.sha512) {
                return Ok((path, false));
            }
            step.log(format!(
                "{}: the cached file does not match its pin, so it is fetched again",
                pin.what
            ));
        }
        step.log(format!("fetching {} from {}", pin.what, pin.url));
        let bytes =
            crate::netfetch::fetch_bounded(pin.url, pin.max_bytes, pin.timeout).map_err(|e| {
                EngineError::DotnetFetch {
                    what: pin.what.to_string(),
                    url: pin.url.to_string(),
                    detail: e.0,
                }
            })?;
        self.put_bytes(&bytes, pin.sha512, pin.extension, pin.what, pin.url)
            .map(|stored| (stored, true))
    }
}

/// The lowercase-hex sha512 of the file at `path`, streamed.
fn sha512_file(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha512::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        match file.read(&mut buf)? {
            0 => break,
            n => hasher.update(&buf[..n]),
        }
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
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
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// One pinned download: where it comes from, what it must hash to, and the bounds the
/// fetch runs under.
struct Pinned<'a> {
    what: &'a str,
    url: &'a str,
    sha512: &'a str,
    extension: &'a str,
    max_bytes: u64,
    timeout: Duration,
}

/// The durable caches this module keeps under the config root's cache directory.
pub struct DotnetCache {
    /// Downloaded SDK tarballs and `.nupkg` files, by sha512.
    downloads: Sha512Store,
    /// Unpacked SDKs, one directory per tarball.
    sdks: PathBuf,
}

impl DotnetCache {
    /// Open the caches under `cache_root` (`<root>/cache`), creating them if needed.
    pub fn open(cache_root: &Path) -> Result<DotnetCache, EngineError> {
        let base = cache_root.join("dotnet");
        let sdks = base.join("sdk");
        std::fs::create_dir_all(&sdks).map_err(|s| EngineError::io(&sdks, s))?;
        Ok(DotnetCache {
            downloads: Sha512Store::open(&base.join("downloads"))?,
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
        let (tarball, _) = self.downloads.fetch_pinned(
            &Pinned {
                what: &what,
                url: &url,
                sha512,
                extension: "tar.gz",
                max_bytes: MAX_SDK_BYTES,
                timeout: SDK_TIMEOUT,
            },
            step,
        )?;
        let staging = self.sdks.join(format!(
            ".{}.{}.partial",
            dir.file_name().and_then(|n| n.to_str()).unwrap_or("sdk"),
            std::process::id()
        ));
        if staging.exists() {
            std::fs::remove_dir_all(&staging).map_err(|s| EngineError::io(&staging, s))?;
        }
        std::fs::create_dir_all(&staging).map_err(|s| EngineError::io(&staging, s))?;
        step.log(format!("unpacking {what}"));
        let mut tar = Command::new("tar");
        tar.arg("-xzf")
            .arg(&tarball)
            .arg("-C")
            .arg(&staging)
            .arg("--no-same-owner");
        crate::build::run(tar, "tar", &format!("unpack {what}"), step).inspect_err(|_| {
            let _ = std::fs::remove_dir_all(&staging);
        })?;
        let digest = tree_digest(&staging).map_err(|s| EngineError::io(&staging, s))?;
        if dir.exists() {
            std::fs::remove_dir_all(&dir).map_err(|s| EngineError::io(&dir, s))?;
        }
        crate::publish::write(&record, digest.as_bytes())?;
        std::fs::rename(&staging, &dir).map_err(|s| {
            let _ = std::fs::remove_dir_all(&staging);
            EngineError::io(&dir, s)
        })?;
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
            let (stored, was_fetched) = self.downloads.fetch_pinned(
                &Pinned {
                    what: &what,
                    url: &url,
                    sha512: &package.sha512,
                    extension: "nupkg",
                    max_bytes: MAX_NUPKG_BYTES,
                    timeout: NUPKG_TIMEOUT,
                },
                step,
            )?;
            fetched += usize::from(was_fetched);
            let dest = feed.join(package.file_name());
            std::fs::copy(&stored, &dest).map_err(|s| EngineError::io(&dest, s))?;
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
            let bytes = std::fs::read(&nupkg)
                .map_err(|e| unreadable(format!("{}: {e}", nupkg.display())))?;
            let sha512 = sha512_hex(&bytes);
            let recorded = version_entry.join(format!("{id}.{version}.nupkg.sha512"));
            if let Ok(text) = std::fs::read_to_string(&recorded) {
                let decoded = boot2deb_core::base64::decode(text.trim())
                    .ok_or_else(|| unreadable(format!("{} is not base64", recorded.display())))?;
                let recorded_hex: String = decoded.iter().map(|b| format!("{b:02x}")).collect();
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

/// Write `manifest` to `path` in its committed form, atomically, and return the sha256
/// of what was written — the digest a lock's [`NugetPin`](boot2deb_core::lock::NugetPin)
/// records. The directory is created if it does not exist yet, as an image's output
/// directory does not before its first artifact.
///
/// A uniquely named temp beside `path` is renamed into place. An interrupted write
/// therefore never leaves a truncated sidecar that a later build would hash, find
/// wrong, and blame on the lock.
pub fn write_manifest(path: &Path, manifest: &NugetManifest) -> Result<String, EngineError> {
    let text = manifest.to_toml_string()?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|s| EngineError::io(dir, s))?;
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("nuget.lock");
    let tmp = path.with_file_name(format!(".{name}.{}.partial", std::process::id()));
    std::fs::write(&tmp, &text).map_err(|s| EngineError::io(&tmp, s))?;
    std::fs::rename(&tmp, path).map_err(|s| {
        let _ = std::fs::remove_file(&tmp);
        EngineError::io(path, s)
    })?;
    Ok(crate::blobs::sha256_hex(text.as_bytes()))
}

/// Read the sidecar at `path`, check it hashes to `expected_sha256` — the digest the
/// lock pins — and parse it. A sidecar that drifted from its lock is
/// [`EngineError::NugetManifestMismatch`], caught before anything is fetched.
pub fn read_pinned_manifest(
    app: &str,
    path: &Path,
    expected_sha256: &str,
) -> Result<NugetManifest, EngineError> {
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

/// A path's last component as a `String`.
fn file_name(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_string()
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

    /// A store writes only bytes that hash to the name they are stored under.
    #[test]
    fn a_store_refuses_bytes_that_do_not_hash_to_the_pin() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Sha512Store::open(tmp.path()).unwrap();
        let pinned = sha512_hex(b"pinned");
        let err = store
            .put_bytes(b"other", &pinned, "nupkg", "pkg", "https://x/p.nupkg")
            .unwrap_err();
        assert!(matches!(err, EngineError::DotnetHashMismatch { .. }));
        assert!(!store.path_for(&pinned, "nupkg").exists());
        let stored = store
            .put_bytes(b"pinned", &pinned, "nupkg", "pkg", "https://x/p.nupkg")
            .unwrap();
        assert_eq!(std::fs::read(stored).unwrap(), b"pinned");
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
        cache
            .downloads
            .put_bytes(&bytes, &sha512, "tar.gz", "sdk", "https://x/sdk")
            .unwrap();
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

    /// A cached download that no longer hashes to its name is not used. The refetch
    /// here goes nowhere, which shows that the damaged file was refused.
    #[test]
    fn a_damaged_cached_download_is_not_served() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Sha512Store::open(tmp.path()).unwrap();
        let sha512 = sha512_hex(b"pinned");
        let path = store
            .put_bytes(b"pinned", &sha512, "nupkg", "pkg", "https://x/p.nupkg")
            .unwrap();
        let step = Step::start(&quiet, "test");
        let fetch = || {
            store.fetch_pinned(
                &Pinned {
                    what: "pkg",
                    url: "not-a-url",
                    sha512: &sha512,
                    extension: "nupkg",
                    max_bytes: 16,
                    timeout: Duration::from_secs(1),
                },
                &step,
            )
        };
        assert_eq!(fetch().unwrap(), (path.clone(), false));
        std::fs::write(&path, b"planted").unwrap();
        assert!(matches!(fetch(), Err(EngineError::DotnetFetch { .. })));
    }

    /// A write to a package in the feed stays in the feed.
    #[test]
    fn the_feed_is_a_copy_of_the_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = DotnetCache::open(&tmp.path().join("cache")).unwrap();
        let sha512 = sha512_hex(b"package");
        let stored = cache
            .downloads
            .put_bytes(b"package", &sha512, "nupkg", "pkg", "https://x/p.nupkg")
            .unwrap();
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
