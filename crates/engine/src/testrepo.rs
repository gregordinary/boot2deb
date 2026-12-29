//! Git repositories for tests.
//!
//! Compiled for this crate's own tests, and for the CLI's through the `testsupport`
//! feature. A fixture runs `commit` and `reset --hard`, so its `git` is the one production
//! code runs. It reads no host configuration. It also ignores an inherited `GIT_DIR`,
//! which would point it at the repository `cargo test` was started from.

use crate::git::command;
use std::path::{Path, PathBuf};

/// The date of every commit a fixture makes, in Unix seconds, unless a test sets one.
const EPOCH: u64 = 1_600_000_000;

/// Run `git` in `dir`, asserting that it succeeds, and return its trimmed stdout.
///
/// The commits it makes have a fixed author, committer and date.
pub fn git(dir: &Path, args: &[&str]) -> String {
    git_at(dir, EPOCH, args)
}

fn git_at(dir: &Path, epoch: u64, args: &[&str]) -> String {
    let date = format!("{epoch} +0000");
    let out = command(Some(dir))
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A repository in a directory of the test's choosing. The test keeps the directory.
#[derive(Debug, Clone)]
pub struct TestRepo {
    dir: PathBuf,
}

impl TestRepo {
    /// Make `dir` a repository on branch `main` with no commit, creating the directory.
    /// Files already in it are left for the first [`commit`](Self::commit) to take.
    pub fn init(dir: &Path) -> Self {
        std::fs::create_dir_all(dir).expect("create the repository's directory");
        let repo = TestRepo {
            dir: dir.to_path_buf(),
        };
        repo.git(&["init", "-q", "-b", "main"]);
        repo
    }

    /// Set a server up as GitHub is: it gives out any commit it stores by its id, and
    /// serves partial clones.
    pub fn serve_any_commit(&self) {
        self.git(&["config", "uploadpack.allowAnySHA1InWant", "true"]);
        self.git(&["config", "uploadpack.allowFilter", "true"]);
    }

    /// The repository's directory.
    pub fn path(&self) -> &Path {
        &self.dir
    }

    /// The directory as text, which git reads as the URL of a local source.
    pub fn local_source(&self) -> &str {
        self.dir.to_str().expect("a test path is UTF-8")
    }

    /// The `file://` URL, which goes through git's transport as a remote one does.
    pub fn url(&self) -> String {
        format!("file://{}", self.dir.display())
    }

    /// [`git`] in this repository.
    pub fn git(&self, args: &[&str]) -> String {
        git(&self.dir, args)
    }

    /// Write `contents` at `path`, creating its directories.
    pub fn write(&self, path: &str, contents: impl AsRef<[u8]>) {
        let file = self.dir.join(path);
        std::fs::create_dir_all(file.parent().expect("a file has a parent"))
            .expect("create the file's directory");
        std::fs::write(file, contents).expect("write the file");
    }

    /// Commit everything in the tree, a tree with no change included, and return the
    /// commit.
    pub fn commit(&self, message: &str) -> String {
        self.commit_at(message, EPOCH)
    }

    /// [`commit`](Self::commit) dated `epoch`, in Unix seconds.
    pub fn commit_at(&self, message: &str, epoch: u64) -> String {
        self.git(&["add", "-A"]);
        git_at(
            &self.dir,
            epoch,
            &["commit", "-q", "--allow-empty", "-m", message],
        );
        self.head()
    }

    /// The commit `HEAD` is at.
    pub fn head(&self) -> String {
        self.git(&["rev-parse", "HEAD"])
    }

    /// `git status --porcelain`: empty for a tree that is its commit.
    pub fn status(&self) -> String {
        self.git(&["status", "--porcelain"])
    }

    /// Write the change of the commit at `HEAD` into `dir` as a `git am` patch and
    /// return the patch's file name.
    pub fn format_patch(&self, dir: &Path) -> String {
        let dir = dir.to_str().expect("a test path is UTF-8");
        let path = self.git(&["format-patch", "-1", "-o", dir]);
        path.rsplit('/').next().unwrap_or(&path).to_string()
    }
}
