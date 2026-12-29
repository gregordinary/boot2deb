//! One contract for "is this host tool here, and which version?".
//!
//! Two questions, with one rule for each:
//!
//! - **Presence** ([`find`], [`have`]) is whether `PATH` has an executable file of that
//!   name. Nothing is run, so a tool that has no version flag is present like any other.
//! - **Version** ([`version`]) is the first line the tool prints, from stdout *or*
//!   stderr, since which stream contains it is per-tool (`e2fsck -V` writes to stderr).
//!   Only for a caller that must gate on a minimum version. Presence never needs it.
//!
//! Side-effecting (it reads `PATH` and spawns processes), so it lives in the engine rather than `core`.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The file that this host executes for `tool`. It is the first executable file of that
/// name on `PATH`, or `tool` itself where it is a path.
pub fn find(tool: &str) -> Option<PathBuf> {
    if tool.contains('/') {
        let path = PathBuf::from(tool);
        return is_executable(&path).then_some(path);
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(tool))
        .find(|candidate| is_executable(candidate))
}

/// Whether this host has `tool` ([`find`]).
pub fn have(tool: &str) -> bool {
    find(tool).is_some()
}

/// Whether `path` is a regular file with an execute bit set.
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// The first non-empty line `tool <flag>` prints, from stdout or stderr, or `None`
/// when the tool could not be spawned or printed nothing.
///
/// `flag` is per-tool because the conventional spelling is not universal: GNU tools
/// take `--version`, `e2fsck` takes `-V`. The exit status is ignored, because a tool can
/// print its version and exit non-zero.
pub fn version(tool: &str, flag: &str) -> Option<String> {
    let out = Command::new(tool).arg(flag).output().ok()?;
    // stdout first: a tool that writes to both (a banner plus a warning) should be
    // read by the stream containing the banner.
    [out.stdout, out.stderr].iter().find_map(|stream| {
        String::from_utf8_lossy(stream)
            .lines()
            .find(|l| !l.trim().is_empty())
            .map(str::to_string)
    })
}

/// Parse a `MAJOR.MINOR` pair out of a version line, from the first token that looks
/// like a dotted number (`"e2fsck 1.47.0 (5-Feb-2023)"` → `(1, 47)`).
///
/// Pure, so a minimum-version gate is unit-testable against real banner text rather than
/// against whatever the test host happens to have.
pub fn major_minor(line: &str) -> Option<(u32, u32)> {
    line.split_whitespace().find_map(|token| {
        // Trim the punctuation a banner wraps a version in, then require the first two
        // dot-separated components to be numeric. A token like `(5-Feb-2023)` has no
        // second numeric component and is skipped.
        let token = token.trim_matches(|c: char| !c.is_ascii_digit() && c != '.');
        let mut parts = token.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        Some((major, minor))
    })
}

/// Every self-skipping test's one gate: `true` when all of `tools` are present.
///
/// When something is missing the behavior depends on `BOOT2DEB_REQUIRE_HOST_TOOLS`:
/// a CI job that guarantees the tools sets it, and a miss then **panics**, so the
/// assertions those tests contain cannot silently drop out of the run. Unset (a
/// tool-minimal dev host), the caller skips with a printed note.
///
/// One implementation, because a test that skips quietly is a coverage regression that
/// looks exactly like a pass — and it has happened here before.
#[cfg(test)]
pub(crate) fn require(tools: &[&str]) -> bool {
    let missing: Vec<&str> = tools.iter().copied().filter(|t| !have(t)).collect();
    if missing.is_empty() {
        return true;
    }
    assert!(
        std::env::var_os("BOOT2DEB_REQUIRE_HOST_TOOLS").is_none(),
        "BOOT2DEB_REQUIRE_HOST_TOOLS is set but required host tools are missing: \
         {missing:?} — this CI job must provide them so these assertions do not skip"
    );
    eprintln!("skipping: required host tools unavailable: {missing:?}");
    false
}

/// The same gate as [`require`], for a *capability* a test needs rather than a binary
/// it invokes: `Some(value)` when `outcome` succeeded, `None` (with a printed note)
/// when it failed on a host that is allowed to lack it, and a panic when
/// `BOOT2DEB_REQUIRE_HOST_TOOLS` says this host is not.
///
/// Some prerequisites are not answerable by a `--version` probe. Provisioning a
/// packaging root needs unprivileged namespaces *and* a reachable mirror, and the only
/// way to ask is to try — so the attempt itself becomes the gate, and this keeps its
/// failure under the same rule: a dev host may skip, a CI job that claims the
/// capability may not. `what` is the prerequisite in both messages.
#[cfg(test)]
pub(crate) fn require_ok<T, E: std::fmt::Display>(what: &str, outcome: Result<T, E>) -> Option<T> {
    match outcome {
        Ok(value) => Some(value),
        Err(err) => {
            assert!(
                std::env::var_os("BOOT2DEB_REQUIRE_HOST_TOOLS").is_none(),
                "BOOT2DEB_REQUIRE_HOST_TOOLS is set but {what} failed: {err} — this CI job \
                 must be able to do this so these assertions do not skip"
            );
            eprintln!("skipping: {what} failed: {err}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tool_is_present_when_path_has_an_executable_file_of_its_name() {
        use std::os::unix::fs::PermissionsExt;
        let sh = find("sh").expect("every unix host has a shell");
        assert!(sh.is_absolute(), "{}", sh.display());
        assert!(!have("boot2deb-definitely-not-a-real-binary"));
        // A path names one file, and a file nothing may execute is not a tool.
        let tmp = tempfile::tempdir().unwrap();
        let tool = tmp.path().join("tool");
        std::fs::write(&tool, "#!/bin/sh\nexit 16\n").unwrap();
        let set = |mode| {
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        set(0o644);
        assert!(!have(tool.to_str().unwrap()));
        set(0o755);
        assert_eq!(find(tool.to_str().unwrap()), Some(tool.clone()));
    }

    #[test]
    fn major_minor_reads_real_version_banners() {
        assert_eq!(major_minor("e2fsck 1.47.0 (5-Feb-2023)"), Some((1, 47)));
        assert_eq!(major_minor("tar (GNU tar) 1.35"), Some((1, 35)));
        assert_eq!(
            major_minor("Debian 'dpkg-deb' package archive backend version 1.22.6 (amd64)."),
            Some((1, 22))
        );
        // A two-component version is enough; a bare word or a date-shaped token is not.
        assert_eq!(major_minor("something 2.5"), Some((2, 5)));
        assert_eq!(major_minor("no version here"), None);
        assert_eq!(major_minor("built (5-Feb-2023)"), None);
    }

    #[test]
    fn version_reads_the_line_whichever_stream_contains_it() {
        // `tar --version` writes to stdout...
        if have("tar") {
            let line = version("tar", "--version").expect("tar prints a version");
            assert!(line.contains("tar"), "{line}");
        }
        // ...and `e2fsck -V` writes to stderr. One helper has to read both.
        if have("e2fsck") {
            let line = version("e2fsck", "-V").expect("e2fsck prints a version");
            assert!(line.starts_with("e2fsck "), "{line}");
            assert!(major_minor(&line).is_some(), "{line}");
        }
        assert_eq!(
            version("boot2deb-definitely-not-a-real-binary", "--version"),
            None
        );
    }
}
