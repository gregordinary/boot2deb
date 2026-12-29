//! Materialize pre-built `extra_debs` — obtain each pinned deb into the
//! content store, verify its sha256, and return the stored paths for the local apt
//! repo.
//!
//! Shared by `update` and `build`. `update` fills the store, verifying every pin up
//! front so a dead URL or a wrong hash fails before the lock is written. `build`
//! materializes from the store, re-fetching only a miss.
//!
//! The build reads only the lock's pins. A locator that 404s, or a hash that
//! mismatches, is a hard error rather than a silently dropped package. Fetched debs
//! reach the image only through the local apt repo the engine assembles
//! ([`crate::repo`]). Their integrity comes from the pin and their trust boundary
//! from that repo, never from a `dpkg -i`.

use crate::blobs::for_each_chunk;
use crate::contentstore::{ContentKey, ContentStore, Entry, Filling};
use crate::error::EngineError;
use crate::event::Step;
use boot2deb_core::hex::short;
use boot2deb_core::model::{ExtraDeb, ExtraDebLocator};
use boot2deb_core::ConfigRoot;
use sha2::Sha256;
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

/// The content store of `extra_debs`, keyed by the sha256 each is pinned by.
pub type DebStore = ContentStore<Sha256>;

/// What the store has the deb pinned by `sha256` under.
fn key(sha256: &str) -> ContentKey<'_> {
    ContentKey {
        digest: sha256,
        extension: "deb",
    }
}

/// Overall timeout for one `extra_debs` HTTP fetch.
const FETCH_TIMEOUT: Duration = Duration::from_secs(300);

/// Body-size cap for one fetched `extra_deb`. A pre-built `.deb` is a
/// package, not a disk image; 512 MiB is far above any real one, so a body over the
/// cap is a hostile/misconfigured server, refused rather than stored.
const MAX_DEB_BYTES: u64 = 512 * 1024 * 1024;

/// Materialize every pinned deb in `pins` into `store`, returning their stored
/// paths in `pins` order.
///
/// A store hit is a file whose bytes hash to the pin, checked here every time
/// ([`ContentStore::lookup`]). Nothing later in a build compares a deb with its pin, so a
/// damaged entry is obtained again rather than used.
///
/// Otherwise the deb is obtained from its locator. A `url` is fetched over HTTP(S),
/// and a `path` is read along the config search path (`root`, so an overlay can
/// ship it). It is stored only if it hashes to the pin ([`ContentStore::put`]). A fetch or read failure is [`EngineError::Fetch`]. A hash
/// mismatch is [`EngineError::HashMismatch`].
pub fn materialize(
    root: &ConfigRoot,
    pins: &[ExtraDeb],
    store: &DebStore,
    step: &Step,
) -> Result<Vec<PathBuf>, EngineError> {
    let mut paths = Vec::with_capacity(pins.len());
    for pin in pins {
        // Resolve rejects a malformed pin, but a lock is hand-editable, so re-check
        // the locator/hash shape before trusting them.
        pin.validate()?;
        let locator = pin.locator_label();
        match store.lookup(key(&pin.sha256)) {
            Entry::Verified(path) => {
                step.log(format!(
                    "extra_deb {locator} — cached ({})",
                    short(&pin.sha256)
                ));
                paths.push(path);
                continue;
            }
            Entry::Damaged => step.log(format!(
                "extra_deb {locator} — the cached copy does not hash to its pin ({}), \
                 obtaining it again",
                short(&pin.sha256)
            )),
            Entry::Absent => {}
        }
        let source = pin.locator()?;
        step.log(match source {
            ExtraDebLocator::Url(_) => format!("extra_deb {locator} — fetching"),
            ExtraDebLocator::Path(_) => format!("extra_deb {locator} — reading"),
        });
        let path = store.put(
            key(&pin.sha256),
            |out| match source {
                ExtraDebLocator::Url(url) => fetch_url(url, out),
                ExtraDebLocator::Path(rel) => read_path(root, rel, out),
            },
            |actual| EngineError::HashMismatch {
                what: format!("extra_deb {locator}"),
                expected: pin.sha256.clone(),
                actual,
            },
        )?;
        step.log(format!(
            "extra_deb {locator} — stored ({})",
            short(&pin.sha256)
        ));
        paths.push(path);
    }
    Ok(paths)
}

/// Copy a `path`-locator deb into `out`, resolved along the config search path (an overlay may
/// ship it). A missing/unreadable file is [`EngineError::Fetch`].
///
/// The `rel` string was already checked for absolute/`..` escapes by
/// [`ExtraDeb::validate`](boot2deb_core::model::ExtraDeb::validate) (re-run in
/// [`materialize`]). This adds the symlink half of containment: the resolved file is
/// canonicalized and must still lie within a config root, so a symlink planted in
/// the tree cannot redirect the read to an arbitrary host location.
fn read_path(
    root: &ConfigRoot,
    rel: &str,
    out: &mut Filling<'_, Sha256>,
) -> Result<(), EngineError> {
    let path = root
        .find_asset(rel)
        .unwrap_or_else(|| root.path().join(rel));
    if let Ok(canon) = path.canonicalize() {
        let contained = root.search_paths().iter().any(|base| {
            base.canonicalize()
                .map(|b| canon.starts_with(b))
                .unwrap_or(false)
        });
        if !contained {
            return Err(EngineError::Fetch {
                what: "extra_deb".into(),
                from: rel.to_string(),
                detail: format!("{} resolves outside the config root", path.display()),
            });
        }
    }
    let unreadable = |detail: String| EngineError::Fetch {
        what: "extra_deb".into(),
        from: rel.to_string(),
        detail,
    };
    let from = File::open(&path).map_err(|e| unreadable(format!("{}: {e}", path.display())))?;
    for_each_chunk(from, |chunk| out.write_all(chunk))
        .map_err(|e| unreadable(format!("copying {} into the store: {e}", path.display())))?;
    Ok(())
}

/// HTTP(S) GET `url` into `out` under the shared bounded-fetch policy (size
/// cap, no TLS downgrade, bounded redirects). A cap overrun, disallowed
/// redirect, non-2xx status, or transport failure is [`EngineError::Fetch`].
fn fetch_url(url: &str, out: &mut Filling<'_, Sha256>) -> Result<(), EngineError> {
    crate::netfetch::fetch_to(url, out, MAX_DEB_BYTES, FETCH_TIMEOUT).map_err(|e| {
        EngineError::Fetch {
            what: "extra_deb".into(),
            from: url.to_string(),
            detail: e.0,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::Event;
    use crate::test_support::serve_once;

    fn silent_step() -> (impl Fn(Event), &'static str) {
        (|_: Event| {}, "extra-debs")
    }

    #[test]
    fn materialize_from_url_stores_verifies_and_caches() {
        let body = b"an-arm64-vendor-deb".to_vec();
        let sha = crate::blobs::sha256_hex(&body);
        let (url, handle) = serve_once("200 OK", "", body.clone());

        let tmp = tempfile::tempdir().unwrap();
        let root = ConfigRoot::new(tmp.path().join("root"));
        std::fs::create_dir_all(root.path()).unwrap();
        let store = DebStore::open(&tmp.path().join("store")).unwrap();
        let (sink, name) = silent_step();
        let step = Step::start(&sink, name);

        let pins = vec![ExtraDeb {
            url: Some(url),
            path: None,
            sha256: sha.clone(),
            targets: vec![boot2deb_core::model::ExtraDebTarget::Image],
        }];
        let out = materialize(&root, &pins, &store, &step).unwrap();
        handle.join().unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(std::fs::read(&out[0]).unwrap(), body);
        assert!(matches!(store.lookup(key(&sha)), Entry::Verified(_)));

        // Second call is a store hit — no server is listening now, so a re-fetch
        // would fail; it must not attempt one.
        let out2 = materialize(&root, &pins, &store, &step).unwrap();
        assert_eq!(out2, out);
    }

    #[test]
    fn materialize_from_path_resolves_and_stores() {
        let tmp = tempfile::tempdir().unwrap();
        let root_dir = tmp.path().join("root");
        std::fs::create_dir_all(root_dir.join("vendor")).unwrap();
        let bytes = b"a-file-on-disk-deb";
        std::fs::write(root_dir.join("vendor/a.deb"), bytes).unwrap();
        let sha = crate::blobs::sha256_hex(bytes);
        let root = ConfigRoot::new(root_dir);
        let store = DebStore::open(&tmp.path().join("store")).unwrap();
        let (sink, name) = silent_step();
        let step = Step::start(&sink, name);

        let pins = vec![ExtraDeb {
            url: None,
            path: Some("vendor/a.deb".into()),
            sha256: sha.clone(),
            targets: vec![boot2deb_core::model::ExtraDebTarget::Image],
        }];
        let out = materialize(&root, &pins, &store, &step).unwrap();
        assert_eq!(std::fs::read(&out[0]).unwrap(), bytes);
        assert!(matches!(store.lookup(key(&sha)), Entry::Verified(_)));

        // A stored file whose bytes changed is obtained again, not handed to the build.
        std::fs::write(&out[0], b"TAMPERED").unwrap();
        let out = materialize(&root, &pins, &store, &step).unwrap();
        assert_eq!(std::fs::read(&out[0]).unwrap(), bytes);
    }

    #[test]
    fn materialize_rejects_wrong_pin_and_missing_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root_dir = tmp.path().join("root");
        std::fs::create_dir_all(root_dir.join("vendor")).unwrap();
        std::fs::write(root_dir.join("vendor/a.deb"), b"actual-bytes").unwrap();
        let root = ConfigRoot::new(root_dir);
        let store = DebStore::open(&tmp.path().join("store")).unwrap();
        let (sink, name) = silent_step();
        let step = Step::start(&sink, name);

        // File exists but hashes to something else → hash mismatch.
        let wrong = crate::blobs::sha256_hex(b"different-bytes");
        let bad_pin = vec![ExtraDeb {
            url: None,
            path: Some("vendor/a.deb".into()),
            sha256: wrong,
            targets: vec![boot2deb_core::model::ExtraDebTarget::Image],
        }];
        assert!(matches!(
            materialize(&root, &bad_pin, &store, &step).unwrap_err(),
            EngineError::HashMismatch { .. }
        ));

        // A path that does not exist → fetch/read error.
        let missing = vec![ExtraDeb {
            url: None,
            path: Some("vendor/nope.deb".into()),
            sha256: crate::blobs::sha256_hex(b"x"),
            targets: vec![boot2deb_core::model::ExtraDebTarget::Image],
        }];
        assert!(matches!(
            materialize(&root, &missing, &store, &step).unwrap_err(),
            EngineError::Fetch { .. }
        ));
    }

    #[test]
    fn materialize_rejects_out_of_root_path() {
        // A traversal/absolute path is refused by validation before any read, so a
        // crafted lock cannot pull a host file into the deb store.
        let tmp = tempfile::tempdir().unwrap();
        let root_dir = tmp.path().join("root");
        std::fs::create_dir_all(&root_dir).unwrap();
        // A real file outside the root the traversal would target, to prove the
        // refusal is by policy, not because the file is absent.
        std::fs::write(tmp.path().join("secret.deb"), b"host-secret").unwrap();
        let root = ConfigRoot::new(root_dir);
        let store = DebStore::open(&tmp.path().join("store")).unwrap();
        let (sink, name) = silent_step();
        let step = Step::start(&sink, name);

        let escaping = vec![ExtraDeb {
            url: None,
            path: Some("../secret.deb".into()),
            sha256: crate::blobs::sha256_hex(b"host-secret"),
            targets: vec![boot2deb_core::model::ExtraDebTarget::Image],
        }];
        assert!(matches!(
            materialize(&root, &escaping, &store, &step).unwrap_err(),
            EngineError::Config(boot2deb_core::ConfigError::InvalidExtraDeb { .. })
        ));
        assert_eq!(
            store.lookup(key(&crate::blobs::sha256_hex(b"host-secret"))),
            Entry::Absent
        );
    }
}
