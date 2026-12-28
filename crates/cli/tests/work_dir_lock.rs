//! Every command that uses a recipe's work directory waits for the command that is writing
//! there, and says so.
//!
//! The commands run as processes, since a lock is between processes. Each one stops on its
//! own error as soon as it has the lock: the work directory contains no build.

use boot2deb_engine::lockfile::LockFile;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const RECIPE: &str = "turing-rk1/forky";

/// A config root of links into the shipped tree, so its `build/` is the test's own.
fn config_root(dir: &Path) -> PathBuf {
    let shipped = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let shipped = shipped.canonicalize().unwrap();
    let root = dir.join("root");
    std::fs::create_dir(&root).unwrap();
    for entry in std::fs::read_dir(&shipped).unwrap() {
        let name = entry.unwrap().file_name();
        if !["build", "cache", "target", ".git"]
            .iter()
            .any(|n| name == *n)
        {
            std::os::unix::fs::symlink(shipped.join(&name), root.join(&name)).unwrap();
        }
    }
    root
}

/// Run `args` while another run is writing the work directory, and return what the command
/// printed on its `json` or plain-text stream up to the wait. The lock is released after
/// that, and the command has to end by itself.
fn first_line_while_locked(root: &Path, args: &[&str], json: bool) -> String {
    let work = root.join("build").join(RECIPE);
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(work.join(".boot2deb-work"), "").unwrap();
    let held = LockFile::exclusive(&work.join(".boot2deb-lock"), || {}).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_boot2deb"))
        .arg("--root")
        .arg(root)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout: Box<dyn Read> = Box::new(child.stdout.take().unwrap());
    let stderr: Box<dyn Read> = Box::new(child.stderr.take().unwrap());
    let mut told = BufReader::new(if json { stdout } else { stderr });
    let mut line = String::new();
    told.read_line(&mut line).unwrap();
    // It waits: it has not ended, and it cannot have gone further.
    std::thread::sleep(std::time::Duration::from_millis(100));
    let ended = child.try_wait().unwrap();
    drop(held);
    let _ = std::io::copy(&mut told, &mut std::io::sink());
    child.wait().unwrap();
    assert!(ended.is_none(), "{args:?} did not wait: {line}");
    line
}

#[test]
fn a_command_on_a_recipe_waits_for_the_one_that_is_writing_it() {
    let tmp = tempfile::tempdir().unwrap();
    let root = config_root(tmp.path());
    let image = tmp.path().join("out.img");
    for args in [
        &["build", RECIPE, "--stage", "image"][..],
        &["reproduce", RECIPE],
        &["press", RECIPE, image.to_str().unwrap()],
        &["verify-image", RECIPE],
        &["sbom", RECIPE],
        &["try", RECIPE],
        &["clean", RECIPE],
    ] {
        let line = first_line_while_locked(&root, args, false);
        assert!(line.starts_with("waiting for "), "{args:?}: {line}");
        assert!(
            line.contains(&format!("build/{RECIPE}")),
            "{args:?}: {line}"
        );
    }
}

#[test]
fn a_wait_is_an_event_on_a_json_stream() {
    let tmp = tempfile::tempdir().unwrap();
    let root = config_root(tmp.path());
    let args = ["build", RECIPE, "--stage", "image", "--json"];
    let line = first_line_while_locked(&root, &args, true);
    let event: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(event["event"], "log");
    assert_eq!(event["stream"], "stderr");
    assert!(
        event["line"].as_str().unwrap().starts_with("waiting for "),
        "{line}"
    );
}
