//! Build script: stamp the boot2deb git commit and the state of its sources into the
//! binary as compile-time env vars (`BOOT2DEB_GIT_COMMIT`, `BOOT2DEB_GIT_DIRTY`), so a
//! built image's provenance manifest records which boot2deb checkout produced it. Absent
//! a git checkout of its own (a source tarball, even one unpacked inside another
//! repository) the commit is emitted empty and the crate version alone identifies the
//! builder.

use git_command::{command, tracked_changes, untracked_files};
use std::path::{Path, PathBuf};

// The engine's own `git` command and tree reads. A build script cannot link the engine,
// so it compiles the one file. The engine uses more of it than this script does.
#[allow(dead_code)]
#[path = "../engine/src/git/command.rs"]
mod git_command;

include!("source_paths.rs");

fn main() {
    let root = workspace_root();
    // Only this checkout's own repository names this source. `git` walks upward to the
    // nearest `.git`, so a source tree unpacked inside some other checkout would
    // otherwise be stamped with that checkout's commit and dirty state. `.git` is a
    // directory in a clone and a file in a linked worktree, and both are this tree's own.
    let own_repository = root.join(".git").exists();

    // Re-stamp whenever HEAD moves, so an incremental rebuild reflects the current
    // checkout. The reflog is the essential file: `HEAD`'s *contents* change only on a
    // branch switch — an ordinary commit moves `refs/heads/<branch>` and leaves HEAD
    // naming the same ref — while `logs/HEAD` gains a line on every commit, amend,
    // checkout and reset.
    //
    // Git says where the two are, since a linked worktree has its own outside the tree.
    // Cargo reads a watched path that does not exist as changed and re-runs this script on
    // every build. That is right for a repository that keeps no reflog, where nothing else
    // shows a commit. A source tarball has neither file, and watches neither.
    //
    // The index is not watched, since staging changes no answer below: a new file that is
    // staged stops being untracked and starts to differ from `HEAD`.
    let markers = own_repository
        .then(|| {
            git(
                &root,
                &["rev-parse", "--git-path", "logs/HEAD", "--git-path", "HEAD"],
            )
        })
        .flatten()
        .unwrap_or_default();
    // Relative to `root` in a clone and absolute in a worktree. `join` handles both.
    for marker in markers.lines().map(|path| root.join(path)) {
        println!("cargo:rerun-if-changed={}", marker.display());
    }
    // Re-stamp on every edit to the sources as well. Cargo scans a directory
    // recursively, so a change anywhere under crates/, a new file included, re-runs
    // this script. Without it the rebuild that compiles an edit keeps the dirty answer
    // from the last HEAD move, and the binary claims a clean tree it was not built from.
    for path in SOURCE_PATHS {
        println!("cargo:rerun-if-changed=../../{path}");
    }

    let commit = if own_repository {
        git(&root, &["rev-parse", "--short=12", "HEAD"]).unwrap_or_default()
    } else {
        String::new()
    };
    // The state of SOURCE_PATHS against that commit, by the rule `SourceState::of`
    // states: a tracked change, or any file git does not track, ignored or not, makes the
    // tree dirty. A git read that fails stamps `unknown`, never `false`. Unknown without
    // a commit, where there is nothing to stand against. An edit outside SOURCE_PATHS,
    // such as a recipe or a doc page, is build input, which the config stamp records.
    let state = if commit.is_empty() {
        SourceState::Unknown
    } else {
        SourceState::of(
            tracked_changes(&root, &SOURCE_PATHS),
            untracked_files(&root, &SOURCE_PATHS).as_deref(),
        )
    };

    println!("cargo:rustc-env=BOOT2DEB_GIT_COMMIT={commit}");
    println!("cargo:rustc-env=BOOT2DEB_GIT_DIRTY={}", state.stamp());
}

/// The workspace root, two levels above this crate. `SOURCE_PATHS` are relative to it,
/// and `git diff` resolves a pathspec against its working directory, so the diff runs
/// from here rather than from the crate directory Cargo starts the script in.
///
/// Read when the script runs, not when it compiles: two checkouts that share a target
/// directory share the compiled script.
fn workspace_root() -> PathBuf {
    let crate_dir = std::env::var_os("CARGO_MANIFEST_DIR").expect("Cargo sets it for a script");
    Path::new(&crate_dir).join("../..")
}

/// Run `git <args>` in `dir` and return trimmed stdout, or `None` if git is absent,
/// errors, or prints nothing (e.g. the build tree is not a git checkout).
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = command(Some(dir)).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (!s.is_empty()).then_some(s)
}
