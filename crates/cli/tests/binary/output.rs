//! What the binary writes to stdout, run as a user runs it.
//!
//! The commands run on a config root of their own: the shipped layers, and one recipe
//! whose lock pins small local repositories in place of its upstreams. Nothing here
//! reaches the network.

use crate::support::{boot2deb, config_root, edit_lock};
use boot2deb_core::testsupport::repo_dir;
use boot2deb_engine::testrepo::{git, TestRepo};
use std::path::Path;
use std::process::Output;

/// A repository at `dir` with one commit of `file`; returns the commit.
fn repository(dir: &Path, file: &str, text: &str) -> String {
    let repo = TestRepo::init(dir);
    repo.write(file, text);
    repo.commit("base")
}

/// A config root in which the lock of one recipe has a `source` table and patch series that pin local
/// repositories. The patches checkout has moved past its pin, which every gate that reads
/// it warns about.
struct Fixture {
    tmp: tempfile::TempDir,
    recipe: &'static str,
}

impl Fixture {
    fn new(recipe: &'static str, source: &str, patches: &str, scope: &str) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = config_root(tmp.path());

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
        edit_lock(&root, recipe, source, &[("commit", &quoted(&base))]);
        edit_lock(
            &root,
            recipe,
            patches,
            &[("commit", &quoted(&pinned)), ("series", "[\"fixture\"]")],
        );
        Fixture { tmp, recipe }
    }

    fn path(&self, name: &str) -> String {
        self.tmp.path().join(name).display().to_string()
    }

    fn run(&self, command: &str, args: &[&str]) -> Output {
        boot2deb()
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

/// The search path is made absolute before any command sees it, so a path a command joins
/// onto it is one that a sandbox can bind and an operator can open from anywhere.
#[test]
fn a_relative_root_and_overlay_are_shown_absolute() {
    let tmp = tempfile::tempdir().unwrap();
    let here = tmp.path().canonicalize().unwrap();
    std::os::unix::fs::symlink(repo_dir(), here.join("root")).unwrap();
    std::fs::create_dir_all(here.join("over/devices")).unwrap();
    std::fs::write(here.join("over/devices/broken.toml"), "not toml").unwrap();
    let run = |args: &[&str]| {
        let out = boot2deb().current_dir(&here).args(args).output().unwrap();
        assert!(!out.status.success(), "{args:?}");
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    let missing = run(&["--root", "./root", "resolve", "no-such-board/forky"]);
    let shown = here.join("root/recipes/no-such-board/forky.toml");
    assert!(missing.contains(shown.to_str().unwrap()), "{missing}");
    let args = ["--root", "root", "--overlay", "over", "resolve", "broken"];
    let broken = run(&args);
    let shown = here.join("over/devices/broken.toml");
    assert!(broken.contains(shown.to_str().unwrap()), "{broken}");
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
        let status = boot2deb()
            .arg("--root")
            .arg(repo_dir())
            .args(args)
            .stdout(writer.try_clone().unwrap())
            .stderr(writer)
            .status()
            .unwrap();
        let expected = i32::from(args[0] == "resolve");
        assert_eq!(status.code(), Some(expected), "{args:?}");
    }
}
