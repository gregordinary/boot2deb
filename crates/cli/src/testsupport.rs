//! Shared fixtures for the CLI's unit tests.

use boot2deb_core::ConfigRoot;

pub(crate) use boot2deb_core::testsupport::{repo_dir as repo_root_path, repo_root};

/// A config root whose recipes a test can edit: the shipped tree, with each other
/// directory a symlink to it. What a build or git writes there is left out, so a test
/// neither reads nor touches it. Keep the `TempDir` for as long as the root is used.
pub(crate) fn editable_recipes() -> (tempfile::TempDir, ConfigRoot) {
    let shipped = repo_root_path();
    let tmp = tempfile::tempdir().unwrap();
    for entry in std::fs::read_dir(&shipped).unwrap() {
        let entry = entry.unwrap();
        if ["build", "cache", "target", ".git"]
            .iter()
            .any(|d| entry.file_name() == *d)
        {
            continue;
        }
        let link = tmp.path().join(entry.file_name());
        if entry.file_name() != "recipes" {
            std::os::unix::fs::symlink(entry.path().canonicalize().unwrap(), link).unwrap();
            continue;
        }
        for device in std::fs::read_dir(entry.path()).unwrap() {
            let device = device.unwrap();
            if !device.path().is_dir() {
                continue;
            }
            let dir = link.join(device.file_name());
            std::fs::create_dir_all(&dir).unwrap();
            for file in std::fs::read_dir(device.path()).unwrap() {
                let file = file.unwrap();
                std::fs::copy(file.path(), dir.join(file.file_name())).unwrap();
            }
        }
    }
    let root = ConfigRoot::new(tmp.path());
    (tmp, root)
}
