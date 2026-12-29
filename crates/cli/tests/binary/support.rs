//! What the tests that run the binary share.

use boot2deb_core::testsupport::link_config_tree;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The binary under test.
pub fn boot2deb() -> Command {
    Command::new(env!("CARGO_BIN_EXE_boot2deb"))
}

/// A config root in `dir` whose recipes, `build/` and `cache/` are the test's own.
pub fn config_root(dir: &Path) -> PathBuf {
    let root = dir.join("root");
    std::fs::create_dir(&root).unwrap();
    link_config_tree(&root);
    root
}

/// Edit the lock of `recipe` in `root`: the value of each of `values`' keys in the table
/// `[table]` is replaced.
pub fn edit_lock(root: &Path, recipe: &str, table: &str, values: &[(&str, &str)]) {
    let path = root.join(format!("recipes/{recipe}.lock"));
    let lock = std::fs::read_to_string(&path).unwrap();
    let mut current = "";
    let mut replaced = 0;
    let edited: String = lock
        .lines()
        .map(|line| {
            if line.starts_with('[') {
                current = line;
            }
            let key = line.split(" = ").next().unwrap_or_default();
            match values.iter().find(|(k, _)| *k == key) {
                Some((_, value)) if current == format!("[{table}]") => {
                    replaced += 1;
                    format!("{key} = {value}\n")
                }
                _ => format!("{line}\n"),
            }
        })
        .collect();
    assert_eq!(replaced, values.len(), "[{table}] of {}", path.display());
    std::fs::write(path, edited).unwrap();
}
