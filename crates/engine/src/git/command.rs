//! The one constructor of a `git` command, and the two reads the builder's identity
//! comes from.
//!
//! The engine compiles this file as `git::command`, and the CLI's build script compiles
//! the same file. The build script stamps the state of the source tree into the binary.
//! `boot2deb` compares that stamp with the tree at run time. Both sides therefore have
//! to ask git the same thing in the same environment. A build script cannot link the
//! engine. This file therefore uses the standard library alone.

use std::path::Path;
use std::process::Command;

/// The variables that point git at a repository, or change what it reads from one.
///
/// Every name `git rev-parse --local-env-vars` prints is here, which a test holds against
/// the host's own git. The last five are not on that list: `GIT_TEMPLATE_DIR` puts hooks
/// into a repository `init` or `clone` creates, `GIT_NAMESPACE` renames a remote's refs,
/// `GIT_ATTR_SOURCE` supplies attributes from another tree, and the other two change
/// what `diff` prints.
const REPOSITORY_ENV: [&str; 20] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
    "GIT_TEMPLATE_DIR",
    "GIT_NAMESPACE",
    "GIT_ATTR_SOURCE",
    "GIT_EXTERNAL_DIFF",
    "GIT_DIFF_OPTS",
];

/// The variables that name a commit's author, its committer and their dates.
const IDENTITY_ENV: [&str; 6] = [
    "GIT_AUTHOR_NAME",
    "GIT_AUTHOR_EMAIL",
    "GIT_AUTHOR_DATE",
    "GIT_COMMITTER_NAME",
    "GIT_COMMITTER_EMAIL",
    "GIT_COMMITTER_DATE",
];

/// A `git` command with the build host's git configuration neutralized: no
/// `/etc/gitconfig`, no `~/.gitconfig`, no `$XDG_CONFIG_HOME/git/config`, no
/// `/etc/gitattributes`, and no config injected through the environment.
///
/// **Every** `git` boot2deb runs comes from here, because host config is build
/// input. The one that decides it is `url.<base>.insteadOf`: it silently rewrites a
/// remote URL, so a host with one would fetch the pinned commit from a *different
/// remote than the lock records* — the precise input the lock exists to fix, redirected
/// with nothing in the build to report it. `core.hooksPath` (arbitrary code on
/// `clone`/`checkout`), `am.threeWay` and `apply.whitespace` (which decide whether a
/// patch applies and how), `core.attributesFile` and a system `gitattributes` (which
/// can rewrite line endings in a checked-out kernel tree), and `safe.directory` are the
/// same class. This mirrors the build sandbox's `base_env(false)` posture: the
/// environment a build runs in is declared here, not inherited.
///
/// **The files are not the whole of it.** `GIT_CONFIG_COUNT` with its
/// `GIT_CONFIG_KEY_<n>`/`GIT_CONFIG_VALUE_<n>` pairs, and `GIT_CONFIG_PARAMETERS`, are
/// honored regardless of `GIT_CONFIG_NOSYSTEM` and `GIT_CONFIG_GLOBAL` — so a host or a
/// CI wrapper setting either can inject the very `insteadOf` the paragraph above says
/// cannot reach a fetch. Both are removed. Dropping the count is sufficient for the
/// numbered form: git reads the pairs only up to it.
///
/// **Nor is configuration.** Git sets `GIT_DIR` and its companions for a hook and for
/// `rebase --exec` in a linked worktree, and they win over `-C`. A command that inherited
/// them would run in the operator's own repository, and a cache tree's `reset --hard`
/// would discard work there. Every variable in `REPOSITORY_ENV` is removed for that
/// reason, and every one in `IDENTITY_ENV` because it wins over the `user.*` settings
/// a patched tree's commit takes its identity from.
///
/// `LC_ALL=C` because the engine reads git's output. Whether a fetch is worth another
/// attempt is decided from English markers in its stderr, and on a localized host every
/// transient network failure would otherwise become a hard one. Nothing that parses git
/// output wants a translated string.
///
/// Transport settings are the deliberate cost. A host whose `~/.gitconfig` contains
/// `http.proxy` must express it as `http_proxy`/`https_proxy` in the environment,
/// which git still reads; credentials for a private source likewise. Config that
/// changes *what is fetched* cannot be honored without giving up the guarantee.
///
/// `repo` roots the command in a checkout via `-C`.
pub(crate) fn command(repo: Option<&Path>) -> Command {
    let mut cmd = Command::new("git");
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("LC_ALL", "C");
    for name in REPOSITORY_ENV.iter().chain(&IDENTITY_ENV) {
        cmd.env_remove(name);
    }
    if let Some(r) = repo {
        cmd.arg("-C").arg(r);
    }
    cmd
}

/// Whether `repo`'s tracked content under `paths` differs from `HEAD`, staged or not.
/// `None` is a read that failed.
///
/// This is the *identity* notion of dirty, asking whether a commit still describes what
/// is on disk. It is deliberately narrower than the engine's check of a tree it is about
/// to patch and reset. That one refuses untracked files and in-progress `am`/rebase state.
///
/// Untracked files are not counted. A caller whose untracked files are input asks
/// [`untracked_files`] as well, under the paths it reads. A scratch file beside a config
/// tree must not make an otherwise-identified build report itself unidentifiable.
///
/// `paths` narrows the question to the part of the tree the caller's identity depends
/// on. An empty `paths` asks about the whole checkout. Scoping matters where one repo
/// contains both a program and its data. Editing a device `.toml` does not change a
/// compiled binary. A check about the binary that returned "dirty" for it would fire on
/// ordinary work.
///
/// Three-valued because every caller records an identity, and a stamp that says "clean"
/// because git failed records a commit nobody checked against the tree. `git diff
/// --quiet` exits 1 for differences and 0 for none. Any other exit, such as 128 for
/// "not a repository" or a corrupt index, is `None`, as is a git that does not spawn.
pub fn tracked_changes(repo: &Path, paths: &[&str]) -> Option<bool> {
    let mut cmd = command(Some(repo));
    cmd.args(["diff", "--quiet", "HEAD"]);
    if !paths.is_empty() {
        cmd.arg("--").args(paths);
    }
    match cmd.output().ok()?.status.code() {
        Some(0) => Some(false),
        Some(1) => Some(true),
        _ => None,
    }
}

/// Every file under `paths` that `repo` does not track, *ignored files included*, as
/// paths relative to the repository root. `None` is a read that failed.
///
/// This listing is for a caller that decides for itself which untracked files matter. An
/// ignore rule says what is not committed, never what is not read: an ignored source file
/// still compiles once a tracked module declares it. An empty `paths` lists the whole
/// checkout.
pub fn untracked_files(repo: &Path, paths: &[&str]) -> Option<Vec<String>> {
    let out = command(Some(repo))
        .args(["ls-files", "--others", "-z", "--"])
        .args(paths)
        .output()
        .ok()?;
    out.status.success().then(|| {
        out.stdout
            .split(|&b| b == 0)
            .filter(|f| !f.is_empty())
            .map(|f| String::from_utf8_lossy(f).into_owned())
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The build's `git` must not read the host's git configuration.
    ///
    /// Asserted against `url.<base>.insteadOf`, the setting that decides this: it
    /// rewrites a remote URL, so a host with one would fetch a pinned commit from a
    /// remote the lock does not name. A command without the exclusions is probed first
    /// as the positive control — without it the assertion below could pass because the
    /// fixture never took effect, not because [`command`] excluded it.
    #[test]
    fn the_host_git_config_does_not_reach_the_build() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join(".gitconfig"),
            "[url \"https://example.invalid/\"]\n\tinsteadOf = https://github.com/\n",
        )
        .unwrap();
        // A HOME with nothing else in it, and no XDG global config to confuse the
        // reading: whether the key is visible then depends only on the command.
        let probe = |mut cmd: Command| {
            cmd.env("HOME", home.path())
                .env_remove("XDG_CONFIG_HOME")
                .args(["config", "--get", "url.https://example.invalid/.insteadOf"])
                .output()
                .expect("spawn git")
        };
        let mut unprotected = command(None);
        unprotected.env_remove("GIT_CONFIG_GLOBAL");
        assert!(
            probe(unprotected).status.success(),
            "the fixture ~/.gitconfig was not read at all — the check below would be vacuous"
        );
        assert!(
            !probe(command(None)).status.success(),
            "the engine's git read the host's ~/.gitconfig; a `url.insteadOf` there would \
             redirect a locked source URL with nothing in the build to report it"
        );
    }

    #[test]
    fn the_host_environment_cannot_configure_or_translate_a_command() {
        // The posture is the whole of `command`'s guarantee, so it is asserted as the
        // child's environment rather than inferred from a run: a host that sets
        // `GIT_CONFIG_COUNT` (honored regardless of `GIT_CONFIG_NOSYSTEM` and
        // `GIT_CONFIG_GLOBAL`) or `GIT_CONFIG_PARAMETERS` can otherwise inject the very
        // `url.<base>.insteadOf` that redirects a pinned fetch away from the lock's
        // own remote — and a localized host turns every transient fetch failure into a
        // hard one, since the retry classifier matches English stderr.
        let cmd = command(None);
        let env: Vec<_> = cmd.get_envs().collect();
        let value = |k: &str| {
            env.iter()
                .find(|(key, _)| *key == std::ffi::OsStr::new(k))
                .map(|(_, v)| *v)
        };
        for removed in REPOSITORY_ENV.iter().chain(&IDENTITY_ENV).copied() {
            assert_eq!(
                value(removed),
                Some(None),
                "{removed} must be removed from the child environment"
            );
        }
        for (key, want) in [
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_ATTR_NOSYSTEM", "1"),
            ("LC_ALL", "C"),
        ] {
            assert_eq!(
                value(key),
                Some(Some(std::ffi::OsStr::new(want))),
                "{key} must be declared as {want}"
            );
        }
    }

    /// The list is git's to extend, so the host's git is asked for it.
    #[test]
    fn every_repository_variable_git_names_is_cleared() {
        let out = command(None)
            .args(["rev-parse", "--local-env-vars"])
            .output()
            .expect("spawn git");
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(text.contains("GIT_DIR"), "git listed nothing: {text}");
        let missing: Vec<&str> = text
            .lines()
            .filter(|name| !REPOSITORY_ENV.contains(name))
            .collect();
        assert!(missing.is_empty(), "not cleared: {missing:?}");
    }

    /// Host configuration and an inherited `GIT_DIR` are excluded in [`command`] alone, so
    /// a `git` constructed anywhere else would have neither exclusion. A build script and
    /// a test fixture are no exception: the first stamps the binary's identity, and the
    /// second runs `commit` and `reset --hard`.
    #[test]
    fn no_other_code_constructs_a_git_command() {
        // Split, so that this line is not itself a match.
        let constructor = concat!("Command::new(", "\"git\")");
        fn visit(path: &Path, look: &mut dyn FnMut(&Path)) {
            if path.is_dir() {
                for entry in std::fs::read_dir(path).unwrap() {
                    visit(&entry.unwrap().path(), look);
                }
            } else if path.extension().is_some_and(|e| e == "rs") {
                look(path);
            }
        }
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let mut found = Vec::new();
        visit(crates, &mut |path| {
            let allowed = usize::from(path.ends_with("engine/src/git/command.rs"));
            let text = std::fs::read_to_string(path).unwrap();
            if text.matches(constructor).count() > allowed {
                found.push(path.display().to_string());
            }
        });
        assert!(
            found.is_empty(),
            "use `git::command`, or `testrepo` in a test, in {found:?}"
        );
    }
}
