//! What the binary writes to stdout, run as a user runs it.
//!
//! The commands run on a config root of their own: the shipped layers, and one recipe
//! whose lock pins small local repositories in place of its upstreams. Nothing here
//! reaches the network.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// The shipped config tree.
fn shipped() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@boot2deb"])
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A repository at `dir` with one commit of `file`; returns the commit.
fn repository(dir: &Path, file: &str, text: &str) -> String {
    std::fs::create_dir_all(dir.join(file).parent().unwrap()).unwrap();
    std::fs::write(dir.join(file), text).unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "base"]);
    git(dir, &["rev-parse", "HEAD"])
}

/// `lock` with the value of each `key` in table `[table]` replaced.
fn with_values(lock: &str, table: &str, values: &[(&str, &str)]) -> String {
    let mut current = "";
    lock.lines()
        .map(|line| {
            if line.starts_with('[') {
                current = line;
            }
            let key = line.split(" = ").next().unwrap_or_default();
            match values.iter().find(|(k, _)| *k == key) {
                Some((_, value)) if current == format!("[{table}]") => {
                    format!("{key} = {value}\n")
                }
                _ => format!("{line}\n"),
            }
        })
        .collect()
}

/// A config root with one recipe, whose `source` table and patch series pin local
/// repositories. The patches checkout has moved past its pin, which every gate that reads
/// it warns about.
struct Fixture {
    tmp: tempfile::TempDir,
    recipe: &'static str,
}

impl Fixture {
    fn new(recipe: &'static str, source: &str, patches: &str, scope: &str) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        for entry in std::fs::read_dir(shipped()).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().unwrap();
            let own = ["recipes", "cache", "build", "target"];
            if !name.starts_with('.') && !own.contains(&name.as_str()) {
                std::os::unix::fs::symlink(entry.path(), root.join(&name)).unwrap();
            }
        }

        let tree = tmp.path().join("tree");
        let base = repository(&tree, "Makefile", "all:\n");
        std::fs::write(tree.join("Makefile"), "all: changed\n").unwrap();
        git(&tree, &["commit", "-qam", "change"]);
        let patch = git(&tree, &["format-patch", "-1", "--stdout"]);
        git(&tree, &["reset", "-q", "--hard", &base]);

        let checkout = tmp.path().join("patches");
        let manifest = format!("{scope} = [\"k/0001-change.patch\"]\n");
        let pinned = repository(&checkout, "series/fixture.toml", &manifest);
        std::fs::create_dir(checkout.join("k")).unwrap();
        std::fs::write(checkout.join("k/0001-change.patch"), patch + "\n").unwrap();
        git(&checkout, &["add", "-A"]);
        git(&checkout, &["commit", "-q", "-m", "patch"]);

        let quoted = |s: &str| format!("\"{s}\"");
        for extension in ["toml", "lock"] {
            let name = format!("recipes/{recipe}.{extension}");
            let mut text = std::fs::read_to_string(shipped().join(&name)).unwrap();
            if extension == "lock" {
                text = with_values(&text, source, &[("commit", &quoted(&base))]);
                text = with_values(
                    &text,
                    patches,
                    &[("commit", &quoted(&pinned)), ("series", "[\"fixture\"]")],
                );
            }
            let path = root.join(&name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        Fixture { tmp, recipe }
    }

    fn path(&self, name: &str) -> String {
        self.tmp.path().join(name).display().to_string()
    }

    fn run(&self, command: &str, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_boot2deb"))
            .args(["--root", &self.path("root"), "--json", command, self.recipe])
            .args(["--patches-path", &self.path("patches")])
            .args(args)
            .output()
            .unwrap()
    }
}

#[test]
fn verify_patches_json_is_the_whole_of_stdout() {
    let fixture = Fixture::new("rk3576-generic/loader", "uboot", "uboot_patches", "uboot");
    // No `--uboot-path`: the tree is fetched into the cache, which streams its steps.
    let out = fixture.run("verify-patches", &["--uboot-src", &fixture.path("tree")]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let verdict: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(verdict["result"], "pass");
    assert_eq!(verdict["axes"][0]["applied"], 1);
    assert!(stderr.contains("[fetch-source] started"), "{stderr}");
    assert!(stderr.contains("warning: "), "{stderr}");
}

#[test]
fn verify_config_json_keeps_its_progress_and_warnings_off_stdout() {
    let fixture = Fixture::new("turing-rk1/forky", "kernel", "patches", "kernel");
    // The run ends where it creates its work dir, once the kernel is fetched and patched
    // and before it provisions a compiler. A directory cannot be made under a file.
    let blocked = fixture.path("tree/Makefile") + "/work";
    let tree = fixture.path("tree");
    let out = fixture.run(
        "verify-config",
        &["--kernel-src", &tree, "--work-dir", &blocked],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(stderr.contains("failed to create"), "{stderr}");
    assert!(stderr.contains("applied 1 kernel patch(es)"), "{stderr}");
    assert!(stderr.contains("warning: "), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
}

/// `boot2deb ... | head -0`, on both streams: the reader is gone before the first line.
#[test]
fn a_closed_pipe_is_not_an_error() {
    for args in [
        &["list-recipes"][..],
        &["support-matrix"],
        &["cli-reference", "--markdown"],
        &["completions", "bash"],
        &["man"],
        &["--help"],
        // Fails on a missing recipe, with a line on stderr.
        &["resolve", "no-such-board/forky"],
    ] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let status = Command::new(env!("CARGO_BIN_EXE_boot2deb"))
            .arg("--root")
            .arg(shipped())
            .args(args)
            .stdout(writer.try_clone().unwrap())
            .stderr(writer)
            .status()
            .unwrap();
        let expected = i32::from(args[0] == "resolve");
        assert_eq!(status.code(), Some(expected), "{args:?}");
    }
}
