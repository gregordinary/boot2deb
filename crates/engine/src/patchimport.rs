//! `patch import` engine side. It obtains a patch from a URL or file, and slots a
//! normalized patch into a series by editing the series manifest in place. The edit
//! inserts the new label into a scope's ordered array, while preserving the file's
//! comments and layout (`toml_edit`).
//!
//! The normalization itself is pure and lives in [`boot2deb_core::mbox`]. The
//! `git am` dry-run verify reuses [`crate::patches`]. This module performs only the two
//! side effects normalization cannot do off-host: the fetch and the manifest edit.

use crate::error::EngineError;
use crate::publish;
use boot2deb_core::series::Scope;
use std::path::{Component, Path};
use std::time::Duration;

/// Overall timeout for one patch HTTP fetch.
const FETCH_TIMEOUT: Duration = Duration::from_secs(120);

/// Body-size cap for one fetched patch. A patch/mbox is text; 64 MiB is
/// far above any real series, so a larger body is refused rather than buffered.
const MAX_PATCH_BYTES: u64 = 64 * 1024 * 1024;

/// Obtain the raw bytes of a patch from `source`. That is an `http(s)://` URL
/// fetched over pure-Rust TLS (rustls), or any other value read as a local file
/// path.
///
/// A `patchwork.kernel.org` mbox URL and a saved `.patch` file both flow through
/// here. The caller handles stdin (`-`). A transport or HTTP failure, and an
/// unreadable file, are [`EngineError::PatchImportFetch`].
pub fn fetch(source: &str) -> Result<Vec<u8>, EngineError> {
    if source.starts_with("http://") || source.starts_with("https://") {
        fetch_url(source)
    } else {
        std::fs::read(source).map_err(|e| EngineError::PatchImportFetch {
            source_ref: source.to_string(),
            detail: e.to_string(),
        })
    }
}

/// HTTP(S) GET the full body of `url` under the shared bounded-fetch policy (size
/// cap, no TLS downgrade, bounded redirects).
fn fetch_url(url: &str) -> Result<Vec<u8>, EngineError> {
    crate::netfetch::fetch_bounded(url, MAX_PATCH_BYTES, FETCH_TIMEOUT).map_err(|e| {
        EngineError::PatchImportFetch {
            source_ref: url.to_string(),
            detail: e.0,
        }
    })
}

/// Reject a repo-relative destination label that escapes the patches repo — an
/// absolute path or one with a `..` component. A well-formed label joins
/// safely under the repo root.
pub fn safe_label(label: &str) -> Result<(), EngineError> {
    let path = Path::new(label);
    let escapes = path.is_absolute()
        || path.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        });
    if escapes {
        Err(EngineError::PatchImportUnsafeLabel {
            label: label.to_string(),
        })
    } else {
        Ok(())
    }
}

/// Check that `labels`, in order, apply to the checkout at `tree` when `label` reads as
/// `mbox`. Nothing in `patches_root` is written. The series is put together in a
/// temporary directory, so a patch that does not apply leaves the repo as it was.
/// Returns how many patches applied.
///
/// # Errors
///
/// [`EngineError::PatchDoesNotApply`] for the first patch that does not apply, and
/// whatever else [`verify_tree`](crate::patches::verify_tree) refuses.
pub fn verify_candidate(
    patches_root: &Path,
    labels: &[&str],
    label: &str,
    mbox: &str,
    tree: &Path,
    scope: Scope,
    target: &str,
) -> Result<usize, EngineError> {
    let temp_dir = std::env::temp_dir();
    let staged = tempfile::Builder::new()
        .prefix("boot2deb-import-")
        .tempdir()
        .map_err(|e| EngineError::io(&temp_dir, e))?;
    let root = std::fs::canonicalize(patches_root).map_err(|e| EngineError::io(patches_root, e))?;
    for each in labels {
        let path = staged.path().join(each);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| EngineError::io(parent, e))?;
        }
        if *each == label {
            std::fs::write(&path, mbox).map_err(|e| EngineError::io(&path, e))?;
        } else {
            let from = root.join(each);
            std::fs::copy(&from, &path).map_err(|e| EngineError::io(&from, e))?;
        }
    }
    crate::patches::verify_tree(
        staged.path(),
        labels,
        tree,
        scope.as_str(),
        target,
        crate::patches::OnFailure::Stop,
    )
    .map(|(applied, _)| applied)
}

/// Write `mbox` as `label` in the patches repo and, when `insert` gives a series manifest,
/// a scope and an index, list the label there (see [`series_with`]).
///
/// The two are one change. If the manifest cannot be written, the patch file gets its
/// former content back, or is removed with the directories made for it.
pub fn publish_patch(
    patches_root: &Path,
    label: &str,
    mbox: &str,
    insert: Option<(&Path, Scope, usize)>,
) -> Result<(), EngineError> {
    let dest = patches_root.join(label);
    // Worked out first, so a manifest that cannot be edited changes nothing.
    let manifest = insert
        .map(|(path, scope, index)| series_with(path, scope, index, label).map(|new| (path, new)))
        .transpose()?;
    let original = match std::fs::read(&dest) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(EngineError::io(&dest, e)),
    };
    let new_dirs: Vec<&Path> = dest
        .ancestors()
        .skip(1)
        .take_while(|dir| !dir.exists())
        .collect();
    let written = (|| {
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| EngineError::io(parent, e))?;
        }
        publish::write(&dest, mbox.as_bytes())?;
        match &manifest {
            Some((path, text)) => publish::write(path, text.as_bytes()),
            None => Ok(()),
        }
    })();
    if written.is_err() {
        // Best effort: the write that failed is the error worth reporting.
        let _ = match original {
            Some(bytes) => publish::write(&dest, &bytes),
            None => std::fs::remove_file(&dest).map_err(|e| EngineError::io(&dest, e)),
        };
        for dir in new_dirs {
            let _ = std::fs::remove_dir(dir);
        }
    }
    written
}

/// The text of the series manifest at `series_path` with `label` inserted into `scope`'s
/// ordered array at position `index`, its comments and layout preserved.
///
/// The manifest is parsed with `toml_edit`, so every comment and blank line outside
/// the edited array is kept byte-for-byte. Only the one array grows. A scope key
/// that is absent is created. `index` is clamped to the array length (append). The
/// array is rendered one-label-per-line with a trailing comma, matching the series
/// convention. A parse failure or a non-array scope value is
/// [`EngineError::PatchImportSeries`].
pub fn series_with(
    series_path: &Path,
    scope: Scope,
    index: usize,
    label: &str,
) -> Result<String, EngineError> {
    let text = std::fs::read_to_string(series_path).map_err(|e| EngineError::io(series_path, e))?;
    let mut doc =
        text.parse::<toml_edit::DocumentMut>()
            .map_err(|e| EngineError::PatchImportSeries {
                path: series_path.display().to_string(),
                detail: e.to_string(),
            })?;

    let key = scope.as_str();
    // Create the scope array if the manifest omits it (a valid partial series).
    if doc.get(key).is_none() {
        doc[key] = toml_edit::value(toml_edit::Array::new());
    }
    let arr = doc[key]
        .as_array_mut()
        .ok_or_else(|| EngineError::PatchImportSeries {
            path: series_path.display().to_string(),
            detail: format!("scope key `{key}` is not an array"),
        })?;

    let at = index.min(arr.len());
    let was_empty = arr.is_empty();
    // Decorate only the inserted element (one label per line, four-space indent),
    // leaving every existing element's formatting — including any inline comment —
    // untouched. A trailing comma matches the series.toml convention. The array's
    // trailing decor is only rewritten when the array was empty (a formerly-inline
    // `[]` has no comment to lose); on a non-empty array it is preserved, so a
    // trailing inline comment survives.
    let mut value = toml_edit::Value::from(label);
    let decor = value.decor_mut();
    decor.set_prefix("\n    ");
    decor.set_suffix("");
    arr.insert_formatted(at, value);
    arr.set_trailing_comma(true);
    if was_empty {
        arr.set_trailing("\n");
    }

    Ok(doc.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [`series_with`], written back to the file it read.
    fn insert_into_series(
        path: &Path,
        scope: Scope,
        index: usize,
        label: &str,
    ) -> Result<(), EngineError> {
        let text = series_with(path, scope, index, label)?;
        std::fs::write(path, text).map_err(|e| EngineError::io(path, e))
    }

    #[test]
    fn a_failed_import_leaves_the_patches_repo_as_it_was() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("patches");
        std::fs::create_dir_all(repo.join("k")).unwrap();
        std::fs::write(repo.join("k/001-a.patch"), "original").unwrap();
        let tree = tmp.path().join("linux");
        std::fs::create_dir_all(&tree).unwrap();
        for args in [
            &["init", "-q"][..],
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-mx",
            ],
        ] {
            assert!(crate::git::command(Some(&tree))
                .args(args)
                .status()
                .unwrap()
                .success());
        }
        let label = "k/001-a.patch";
        verify_candidate(
            &repo,
            &[label],
            label,
            "not a patch",
            &tree,
            Scope::Kernel,
            "t",
        )
        .unwrap_err();
        let read = |rel: &str| std::fs::read_to_string(repo.join(rel));
        assert_eq!(read(label).unwrap(), "original");

        // The manifest cannot be replaced, because a directory has its name.
        let series = repo.join("series.toml");
        std::fs::write(&series, "kernel = [1").unwrap();
        for label in [label, "new/dir/002-b.patch"] {
            publish_patch(&repo, label, "new", Some((&series, Scope::Kernel, 0))).unwrap_err();
        }
        assert_eq!(read(label).unwrap(), "original");
        assert!(!repo.join("new").exists());

        std::fs::write(&series, "kernel = []\n").unwrap();
        publish_patch(
            &repo,
            "new/dir/002-b.patch",
            "new",
            Some((&series, Scope::Kernel, 0)),
        )
        .unwrap();
        assert_eq!(read("new/dir/002-b.patch").unwrap(), "new");
        assert!(read("series.toml").unwrap().contains("new/dir/002-b.patch"));
        // Listed already: the content is replaced and the manifest is not.
        publish_patch(&repo, label, "replaced", None).unwrap();
        assert_eq!(read(label).unwrap(), "replaced");
    }

    #[test]
    fn safe_label_accepts_repo_relative_and_rejects_escapes() {
        assert!(safe_label("media-accel/kernel/045-x.patch").is_ok());
        assert!(safe_label("rocket/090-y.patch").is_ok());
        assert!(matches!(
            safe_label("../outside.patch"),
            Err(EngineError::PatchImportUnsafeLabel { .. })
        ));
        assert!(matches!(
            safe_label("/etc/passwd"),
            Err(EngineError::PatchImportUnsafeLabel { .. })
        ));
        assert!(matches!(
            safe_label("a/../../b.patch"),
            Err(EngineError::PatchImportUnsafeLabel { .. })
        ));
    }

    #[test]
    fn insert_into_series_preserves_comments_and_orders() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("series.toml");
        let original = "\
applies_to_kernel = \">=7.0, <7.2\"

# Kernel tree comment.
kernel = [
    \"media-accel/kernel/040-a.patch\",
    \"media-accel/kernel/050-b.patch\",
]

# u-boot tree: pristine, no patches.
uboot = []
";
        std::fs::write(&path, original).unwrap();

        // Insert between the two kernel entries.
        insert_into_series(&path, Scope::Kernel, 1, "media-accel/kernel/045-mid.patch").unwrap();
        let edited = std::fs::read_to_string(&path).unwrap();

        // The comment survived and the new label sits at index 1.
        assert!(edited.contains("# Kernel tree comment."));
        assert!(edited.contains("# u-boot tree: pristine, no patches."));
        let reparsed: boot2deb_core::PatchSeries = toml::from_str(&edited).unwrap();
        assert_eq!(
            reparsed.kernel.iter().map(|e| e.path()).collect::<Vec<_>>(),
            vec![
                "media-accel/kernel/040-a.patch",
                "media-accel/kernel/045-mid.patch",
                "media-accel/kernel/050-b.patch",
            ]
        );
        // Rendered one-per-line with a trailing comma.
        assert!(edited.contains("    \"media-accel/kernel/045-mid.patch\",\n"));
    }

    #[test]
    fn insert_into_empty_and_appends_past_end() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("series.toml");
        std::fs::write(&path, "applies_to_kernel = \">=7.0\"\nuboot = []\n").unwrap();

        // Empty scope, index past the end → the first (and only) element.
        insert_into_series(&path, Scope::Uboot, 99, "uboot/001-fix.patch").unwrap();
        let reparsed: boot2deb_core::PatchSeries =
            toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            reparsed.uboot.iter().map(|e| e.path()).collect::<Vec<_>>(),
            vec!["uboot/001-fix.patch"]
        );
    }

    #[test]
    fn insert_preserves_an_existing_inline_element_comment() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("series.toml");
        // An existing element has a trailing inline comment.
        std::fs::write(
            &path,
            "applies_to_kernel = \">=7.0\"\nkernel = [\n    \"k/040-a.patch\",  # keep me\n]\n",
        )
        .unwrap();

        insert_into_series(&path, Scope::Kernel, 1, "k/050-b.patch").unwrap();
        let edited = std::fs::read_to_string(&path).unwrap();
        // The pre-existing inline comment survives the edit.
        assert!(edited.contains("# keep me"), "comment clobbered:\n{edited}");
        let reparsed: boot2deb_core::PatchSeries = toml::from_str(&edited).unwrap();
        assert_eq!(
            reparsed.kernel.iter().map(|e| e.path()).collect::<Vec<_>>(),
            vec!["k/040-a.patch", "k/050-b.patch"]
        );
    }

    #[test]
    fn insert_creates_a_missing_scope_key() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("series.toml");
        // A partial series that omits the ffmpeg scope entirely.
        std::fs::write(&path, "applies_to_kernel = \">=7.0\"\nkernel = []\n").unwrap();

        insert_into_series(&path, Scope::Ffmpeg, 0, "media-accel/ffmpeg/0001-x.patch").unwrap();
        let reparsed: boot2deb_core::PatchSeries =
            toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            reparsed.ffmpeg.iter().map(|e| e.path()).collect::<Vec<_>>(),
            vec!["media-accel/ffmpeg/0001-x.patch"]
        );
    }
}
