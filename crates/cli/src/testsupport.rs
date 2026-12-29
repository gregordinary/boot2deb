//! Shared fixtures for the CLI's unit tests.

use boot2deb_core::ConfigRoot;

pub(crate) use boot2deb_core::testsupport::{repo_dir as repo_root_path, repo_root};

/// A config root whose recipes a test can edit
/// ([`link_config_tree`](boot2deb_core::testsupport::link_config_tree)). Keep the `TempDir`
/// for as long as the root is used.
pub(crate) fn editable_recipes() -> (tempfile::TempDir, ConfigRoot) {
    let tmp = tempfile::tempdir().unwrap();
    let root = boot2deb_core::testsupport::link_config_tree(tmp.path());
    (tmp, root)
}
