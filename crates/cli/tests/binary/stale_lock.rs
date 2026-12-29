//! What each command does about a lock that the config has moved away from.
//!
//! The commands run as a user runs them, on a config root whose recipes are the test's own.
//! None of them gets as far as the network: a command that refuses the lock ends there, and
//! one that warns is given a patches checkout that does not exist.

use crate::support::{boot2deb, config_root, edit_lock};
use boot2deb_engine::testrepo::git;

const RECIPE: &str = "turing-rk1/forky";

/// A digest that no configuration has.
const OTHER: &str = "\"0000000000000000000000000000000000000000000000000000000000000000\"";

/// Run `args` in `root` and return whether it succeeded, with everything it printed.
fn run(root: &std::path::Path, args: &[&str]) -> (bool, String) {
    let out = boot2deb().arg("--root").arg(root).args(args).output();
    let out = out.unwrap();
    let said = [out.stdout, out.stderr].map(|s| String::from_utf8_lossy(&s).into_owned());
    (out.status.success(), said.concat())
}

/// A command that says what a build of the lock does, judges what one made, or provisions
/// from it refuses a lock that a build refuses, and says why.
#[test]
fn a_command_that_speaks_for_a_build_refuses_a_stale_lock() {
    let tmp = tempfile::tempdir().unwrap();
    let root = config_root(tmp.path());
    edit_lock(&root, RECIPE, "kernel", &[("config_sha256", OTHER)]);
    let image = tmp.path().join("out.img");
    for args in [
        &["build", RECIPE][..],
        &["why-rebuild", RECIPE],
        &["shell", RECIPE, "--stage", "kernel"],
        &["press", RECIPE, image.to_str().unwrap()],
        &["try", RECIPE],
        &["verify-image", RECIPE],
        &["verify-packages", RECIPE],
        &["verify-sources", RECIPE],
        &["support-matrix"],
        &["clean", "--artifacts", "--dry-run"],
    ] {
        let (passed, said) = run(&root, args);
        assert!(!passed, "{args:?} accepted a stale lock: {said}");
        assert!(said.contains("kernel configuration"), "{args:?}: {said}");
    }
}

/// The three kinds of input a lock records beside its pins each make it stale.
#[test]
fn each_recorded_input_makes_a_lock_stale() {
    for (table, value, axis) in [
        ("kernel", ("config_sha256", OTHER), "kernel configuration"),
        ("uboot", ("config_sha256", OTHER), "u-boot configuration"),
        ("kernel.patches", ("series", "[\"other\"]"), "kernel series"),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let root = config_root(tmp.path());
        let (passed, said) = run(&root, &["why-rebuild", RECIPE]);
        assert!(passed, "{said}");
        edit_lock(&root, RECIPE, table, &[value]);
        let (passed, said) = run(&root, &["why-rebuild", RECIPE]);
        assert!(!passed && said.contains(axis), "{axis}: {said}");
    }
}

/// The gates of a change in progress read the edit that makes the lock stale, so they say
/// it and go on. Here they go on to a patches checkout that is not there.
#[test]
fn a_gate_of_a_change_in_progress_warns_and_goes_on() {
    let tmp = tempfile::tempdir().unwrap();
    let root = config_root(tmp.path());
    edit_lock(&root, RECIPE, "kernel", &[("config_sha256", OTHER)]);
    let absent = tmp.path().join("absent");
    for gate in ["verify-config", "verify-patches"] {
        let args = [gate, RECIPE, "--patches-path", absent.to_str().unwrap()];
        let (passed, said) = run(&root, &args);
        assert!(!passed, "{gate}: {said}");
        let warned = said
            .lines()
            .any(|line| line.starts_with("warning: ") && line.contains("kernel configuration"));
        assert!(warned, "{gate}: {said}");
        assert!(said.contains(absent.to_str().unwrap()), "{gate}: {said}");
    }
}

/// The device tree is one of the inputs of the kernel configuration, and `--stage dtb` is for
/// editing it. That build goes on to a patches checkout that is not there.
#[test]
fn a_device_tree_build_accepts_an_edited_device_tree() {
    let tmp = tempfile::tempdir().unwrap();
    let root = config_root(tmp.path());
    edit_lock(&root, RECIPE, "kernel", &[("config_sha256", OTHER)]);
    let absent = tmp.path().join("absent");
    let source = ["--patches-path", absent.to_str().unwrap()];
    let build = |stage: &str| {
        let args = ["build", RECIPE, "--allow-stale-builder", "--stage", stage];
        run(&root, &[&args[..], &source[..]].concat())
    };
    let (passed, said) = build("dtb");
    assert!(!passed && said.contains(source[1]), "{said}");
    assert!(!said.contains("kernel configuration"), "{said}");
    let (passed, said) = build("kernel");
    assert!(!passed && said.contains("kernel configuration"), "{said}");
}

/// A command whose subject is the lock reads it as it is.
#[test]
fn a_command_about_the_lock_itself_reads_a_stale_one() {
    let tmp = tempfile::tempdir().unwrap();
    let root = config_root(tmp.path());
    git(&root, &["init", "-q"]);
    git(&root, &["add", "recipes"]);
    git(&root, &["commit", "-qm", "base"]);
    edit_lock(&root, RECIPE, "kernel", &[("config_sha256", OTHER)]);
    for args in [
        &["diff", RECIPE, RECIPE][..],
        &["affected", "HEAD"],
        &["clean", "--sources", "--sandbox", "--dry-run"],
    ] {
        let (passed, said) = run(&root, args);
        assert!(passed, "{args:?}: {said}");
    }
}
