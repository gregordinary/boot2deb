//! Each job that has one implementation keeps one.
//!
//! A table of rules, each a construct that belongs to one file and the helper every other
//! file calls. A second implementation of the same job starts as a copy and then disagrees
//! with the first, and no compiler or clippy lint sees that. These rules do.
//!
//! When a rule fails, call the helper it gives. Add a file to `homes` only when the use
//! there is a different job, and say which in the comment beside it. A home that no longer
//! contains the construct fails as well, so the table stays true.

use std::path::{Path, PathBuf};

/// One construct and the files it may appear in.
struct Rule {
    /// The job the construct does.
    job: &'static str,
    /// The spellings of the construct. A line with any of them matches.
    construct: &'static [&'static str],
    /// The files that may contain it, relative to the root.
    homes: &'static [&'static str],
    /// What every other file calls.
    call: &'static str,
    /// Whether the rule also covers test code.
    in_tests: bool,
}

/// The rules over the Rust sources. The constructs are read with comments removed.
const RUST: &[Rule] = &[
    Rule {
        job: "construct a git command",
        construct: &["Command::new(\"git\")"],
        homes: &["crates/engine/src/git/command.rs"],
        call: "`git::command`, which clears the inherited git environment, or `testrepo` in a test",
        in_tests: true,
    },
    Rule {
        job: "ask a git remote for refs or objects",
        construct: &["\"ls-remote\"", "\"clone\""],
        homes: &["crates/engine/src/sources.rs"],
        call: "`sources::RemoteRefs` for refs, `srcfetch::ensure_tree` for a tree",
        in_tests: false,
    },
    Rule {
        job: "render bytes as hex",
        construct: &[":02x}"],
        homes: &[
            "crates/core/src/hex.rs",
            // An MBR PARTUUID's partition number, which is not a digest.
            "crates/engine/src/image/table.rs",
        ],
        call: "`boot2deb_core::hex::encode`",
        in_tests: true,
    },
    Rule {
        job: "shorten a commit or digest",
        construct: &["[..12]", ".min(12)", ".get(..12)", ".nth(12)", ".take(12)"],
        homes: &[],
        call: "`boot2deb_core::hex::short`, which cannot panic on a malformed value",
        in_tests: false,
    },
    Rule {
        job: "hash bytes, a stream or a file",
        construct: &["Sha256::", "Sha512::"],
        homes: &[
            "crates/engine/src/blobs.rs",
            // The digest of an account hash's text, in a crate the engine depends on.
            "crates/core/src/crypthash.rs",
            // A digest over framed fields rather than one stream.
            "crates/engine/src/dotnet.rs",
            // Binary digests inside an on-disk format.
            "crates/cros-kpart/src/kernel.rs",
            "crates/engine/src/build/rkboot.rs",
            // Identifiers derived from a seed.
            "crates/engine/src/image/ext4.rs",
            "crates/engine/src/image/mod.rs",
        ],
        call: "`blobs::{sha256_hex, sha256_file, hash_reader, HashWriter}`",
        in_tests: false,
    },
    Rule {
        job: "publish a file or directory by renaming it",
        construct: &["fs::rename("],
        homes: &["crates/engine/src/publish.rs"],
        call: "`publish::{write, write_with, copy, publish_dir}`, which also sync",
        in_tests: false,
    },
    Rule {
        job: "sync a file to disk",
        construct: &["sync_all("],
        homes: &[
            "crates/engine/src/publish.rs",
            // A write to a disk that already exists, in place.
            "crates/engine/src/press/output.rs",
            "crates/engine/src/press/seed.rs",
            // Scratch directories with their own creation modes.
            "crates/engine/src/secret.rs",
            "crates/engine/src/tryboot.rs",
        ],
        call: "`publish`",
        in_tests: false,
    },
    Rule {
        job: "unpack or copy with a host tool",
        construct: &[
            "Command::new(\"tar\")",
            "Command::new(\"cp\")",
            "Command::new(\"xz\")",
        ],
        homes: &["crates/engine/src/dotnet.rs"],
        call: "the in-process readers (`image::ext4::read_tree`, `debfile`, `press::write`)",
        in_tests: false,
    },
    Rule {
        job: "configure an archive provisioner",
        construct: &["ArchiveFetch::new("],
        homes: &[
            "crates/engine/src/bootstrap.rs",
            // Its own constructor.
            "crates/engine/src/archfetch.rs",
        ],
        call: "`bootstrap::Archive::configure`, which every provisioner goes through",
        in_tests: false,
    },
    Rule {
        job: "provision a compile root",
        construct: &[".build_root("],
        homes: &["crates/engine/src/build/mod.rs"],
        call: "`build::stage_root`",
        in_tests: false,
    },
    Rule {
        job: "set the cross toolchain's prefix",
        construct: &["\"CROSS_COMPILE\""],
        homes: &[
            "crates/engine/src/build/mod.rs",
            // The name of the row in a printed comparison.
            "crates/cli/src/commands/diff.rs",
        ],
        call: "`BuildEnv::cross_env`",
        in_tests: false,
    },
    Rule {
        job: "archive a package",
        construct: &["\"dpkg-deb\""],
        homes: &["crates/engine/src/build/mod.rs"],
        call: "`build::write_deb`",
        in_tests: false,
    },
    Rule {
        job: "set dpkg-buildpackage's options",
        construct: &["DEB_BUILD_OPTIONS"],
        homes: &["crates/engine/src/build/mod.rs"],
        call: "`build::dpkg_buildpackage_env`",
        in_tests: false,
    },
    Rule {
        job: "split a blob pin",
        construct: &["split_once(\"@sha256:\")"],
        homes: &["crates/core/src/lock.rs"],
        call: "`lock::{split_blob_pin, blob_pin_file}`",
        in_tests: false,
    },
    Rule {
        job: "write the name of a lock's pin",
        construct: &[
            "\"tf-a\"",
            "\"u-boot-patches\"",
            "\"dotnet-sdk:",
            "!(\"kmod:",
            "!(\"app:",
        ],
        homes: &[
            "crates/core/src/pins.rs",
            // The name of the source tree's directory.
            "crates/engine/src/build/tfa.rs",
        ],
        call: "`pins::PinKind::label`",
        in_tests: false,
    },
    Rule {
        job: "wrap a config file's read or parse error",
        construct: &[
            "ConfigError::Io {",
            "ConfigError::Parse {",
            "ConfigError::Serialize {",
        ],
        homes: &["crates/core/src/error.rs"],
        call: "`ConfigError::io`, `error::{parse_toml, render_toml}`",
        in_tests: false,
    },
    Rule {
        job: "check that a path or name stays in its directory",
        construct: &["\".\" | \"..\"", "Component::ParentDir"],
        homes: &[
            "crates/core/src/names.rs",
            // Resolves `..` rather than refusing it.
            "crates/cli/src/fsutil.rs",
        ],
        call: "`names::{plain_relative, bare_token, bare_file_name}`",
        in_tests: false,
    },
    Rule {
        job: "find a config root's keyrings",
        construct: &["\"blobs/keyrings"],
        homes: &["crates/core/src/assets.rs"],
        call: "`assets::KEYRING_DIR`",
        in_tests: false,
    },
    Rule {
        job: "name a published document",
        construct: &["\".provenance.toml\"", "\".plan\""],
        homes: &["crates/core/src/published.rs"],
        call: "`published::{PROVENANCE_SUFFIX, PLAN_SUFFIX}` and the functions beside them",
        in_tests: false,
    },
    Rule {
        job: "lay out the cache and work directories",
        construct: &["\"provisioner-debs\"", "join(\"artifacts\")"],
        homes: &["crates/cli/src/config.rs", "crates/cli/src/workdir.rs"],
        call: "`WorkDir`, or the cache functions of the CLI's config.rs",
        in_tests: false,
    },
    Rule {
        job: "read the time in Unix seconds",
        construct: &[
            "duration_since(UNIX_EPOCH",
            "duration_since(std::time::UNIX_EPOCH",
        ],
        homes: &[
            "crates/cli/src/clock.rs",
            // Compares a file's change time, in nanoseconds.
            "crates/cli/src/inventory.rs",
        ],
        call: "`clock::now_secs`, and pass the time down",
        in_tests: false,
    },
    Rule {
        job: "print a JSON document or an advisory line",
        construct: &[
            "eprintln!(\"warning",
            "\"note: ",
            "\\nnote: ",
            "{ \"pass\" }",
        ],
        homes: &["crates/cli/src/render.rs"],
        call: "`render::{print_json, warn, advise, verdict}`",
        in_tests: false,
    },
    Rule {
        job: "accept a config key in two shapes",
        construct: &["deserialize_any"],
        homes: &["crates/core/src/shorthand.rs"],
        call: "`shorthand::deserialize`, whose errors keep the inner one",
        in_tests: false,
    },
    Rule {
        job: "choose the part of a series that a pin applies",
        construct: &["patch_scopes("],
        homes: &[
            "crates/core/src/pins.rs",
            "crates/engine/src/build/mod.rs",
            "crates/engine/src/pins.rs",
            // Counts the patches of each pin for a message.
            "crates/cli/src/config.rs",
        ],
        call: "`build::SourceTree` to apply it, `pins::applied_series` to record it",
        in_tests: false,
    },
    Rule {
        job: "report a provisioner's failure",
        construct: &["EngineError::Bootstrap {"],
        homes: &[
            "crates/engine/src/error.rs",
            // Failures with no provisioner error under them.
            "crates/engine/src/rootfs/provisioner.rs",
            "crates/engine/src/sandbox.rs",
            "crates/engine/src/sandbox/base.rs",
        ],
        call: "`EngineError::bootstrap`, which keeps the error's causes",
        in_tests: false,
    },
    Rule {
        job: "serve files over HTTP in a test",
        construct: &["TcpListener::bind("],
        homes: &[
            "crates/engine/src/lib.rs",
            // Servers that stall, refuse or repeat.
            "crates/engine/src/archfetch.rs",
            "crates/engine/src/git/fetch.rs",
            "crates/engine/src/sources.rs",
        ],
        call: "`test_support` in the engine's lib.rs",
        in_tests: true,
    },
    Rule {
        job: "find the shipped config tree in a test",
        construct: &["\"CARGO_MANIFEST_DIR\""],
        homes: &[
            "crates/core/src/testsupport.rs",
            // Cargo sets it for a build script, where it is read at run time.
            "crates/cli/build.rs",
            // A test about the working directory cargo starts it in.
            "crates/engine/src/kconfig.rs",
            // Not the tree but `target/`, which a test run shares between its crates.
            "crates/engine/src/sandbox.rs",
        ],
        call: "`boot2deb_core::testsupport::{repo_dir, repo_root}`",
        in_tests: true,
    },
    Rule {
        job: "build a record fixture",
        construct: &["fn named_pin(", "fn image_of(", "fn pair_of("],
        homes: &["crates/core/src/testsupport.rs"],
        call: "`boot2deb_core::testsupport`",
        in_tests: true,
    },
];

/// The rules over the shell scripts. Comments are removed here too.
const SHELL: &[Rule] = &[
    Rule {
        job: "list the installed kernels",
        construct: &["linux-version "],
        homes: &[
            "base/overlay/usr/lib/boot2deb/kernel-hook.sh",
            // Runs at build time in a rootfs whose one kernel the build chose.
            "crates/engine/src/rootfs/customize/initrd-report.sh",
        ],
        call: "`find_kernels` of kernel-hook.sh",
        in_tests: false,
    },
    Rule {
        job: "read the board's boot parameters",
        construct: &[". /etc/boot2deb/board.conf"],
        homes: &["base/overlay/usr/lib/boot2deb/kernel-hook.sh"],
        call: "`load_board_conf` of kernel-hook.sh",
        in_tests: false,
    },
    Rule {
        job: "find the disk under the root filesystem",
        construct: &[
            "SOURCE /",
            "source '/'",
            "source /",
            "lsblk -s",
            "lsblk -rnso",
            "lsblk -lnso",
            "lsblk -lnspo",
        ],
        homes: &[
            "base/overlay/usr/lib/boot2deb/rootdev.sh",
            // Wants the spelling of the root in fstab, not its disk.
            "loaders/extlinux/overlay/boot/mk_extlinux",
        ],
        call: "`find_root` of rootdev.sh",
        in_tests: false,
    },
];

/// Crates that a job already done by a linked crate or a host tool does not need.
const BANNED_CRATES: &[(&str, &str)] = &[
    ("gix", "the git binary, through `git::fetch`"),
    ("reqwest", "ureq, through `netfetch`"),
    ("tokio", "std threads; nothing here is asynchronous"),
    ("hyper", "ureq, through `netfetch`"),
    ("gpt", "the writer in `image::gpt`"),
    ("chrono", "`boot2deb_core::datetime`"),
    ("regex", "the parsers in `boot2deb_core`"),
];

/// The repository root.
fn root() -> PathBuf {
    boot2deb_core::testsupport::repo_dir()
}

/// Every regular file under `dir`, relative to `root`.
fn files(root: &Path, dir: &str, out: &mut Vec<String>) {
    for entry in std::fs::read_dir(root.join(dir)).expect("read the tree") {
        let entry = entry.expect("read an entry");
        let path = format!("{dir}/{}", entry.file_name().to_string_lossy());
        let kind = entry.file_type().expect("read a file type");
        if kind.is_dir() {
            files(root, &path, out);
        } else if kind.is_file() {
            out.push(path);
        }
    }
}

/// Whether the file at `path` is test code as a whole.
fn is_test_file(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    path.contains("/tests/")
        || name == "tests.rs"
        || name.ends_with("_tests.rs")
        || name.starts_with("test-")
        || matches!(name, "testsupport.rs" | "testrepo.rs")
}

/// `text` with its line comments blank, and its inline test module too unless `in_tests`.
///
/// A test module is the last item of a file here, so everything after its attribute goes.
fn code(text: &str, comment: &str, in_tests: bool) -> Vec<String> {
    let mut out = Vec::new();
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        let opens = |next: &&str| next.contains("mod ") && next.ends_with('{');
        if !in_tests && line == "#[cfg(test)]" && lines.peek().is_some_and(opens) {
            break;
        }
        let whole = line.trim_start().starts_with(comment);
        out.push(if whole {
            String::new()
        } else {
            line.to_string()
        });
    }
    out
}

/// The breaches of `rules` over `sources`, each file with its text.
fn breaches(rules: &[Rule], sources: &[(String, String)], comment: &str) -> Vec<String> {
    let mut out = Vec::new();
    for rule in rules {
        let mut unused: Vec<&str> = rule.homes.to_vec();
        for (path, text) in sources {
            if is_test_file(path) && !rule.in_tests {
                continue;
            }
            let home = rule.homes.contains(&path.as_str());
            for (n, line) in code(text, comment, rule.in_tests).iter().enumerate() {
                if !rule.construct.iter().any(|c| line.contains(c)) {
                    continue;
                }
                if home {
                    unused.retain(|h| h != path);
                } else {
                    out.push(format!(
                        "{path}:{}: to {}, use {}",
                        n + 1,
                        rule.job,
                        rule.call
                    ));
                }
            }
        }
        for home in unused {
            out.push(format!(
                "{home} no longer contains what the rule to {} allows there: remove it from the rule",
                rule.job
            ));
        }
    }
    out
}

/// Fail with every breach, one to a line.
fn assert_none(found: &[String]) {
    assert!(found.is_empty(), "\n{}\n", found.join("\n"));
}

#[test]
fn each_rust_job_has_one_home() {
    let root = root();
    let mut paths = Vec::new();
    files(&root, "crates", &mut paths);
    let this = "crates/engine/tests/single_home.rs";
    let sources: Vec<_> = paths
        .into_iter()
        .filter(|p| p.ends_with(".rs") && p != this)
        .map(|p| (p.clone(), std::fs::read_to_string(root.join(&p)).unwrap()))
        .collect();
    assert_none(&breaches(RUST, &sources, "//"));
}

/// The scripts are found by their interpreter line, or by the `.sh` of a sourced library.
#[test]
fn each_shell_job_has_one_home() {
    let root = root();
    let mut paths = Vec::new();
    for dir in [
        "base",
        "boot-methods",
        "crates",
        "devices",
        "features",
        "loaders",
        "socs",
    ] {
        files(&root, dir, &mut paths);
    }
    let sources: Vec<_> = paths
        .into_iter()
        .filter_map(|p| Some((p.clone(), std::fs::read_to_string(root.join(&p)).ok()?)))
        .filter(|(p, text)| p.ends_with(".sh") || text.starts_with("#!/bin/sh"))
        .collect();
    assert!(sources.len() > 10, "the scripts were not found");
    assert_none(&breaches(SHELL, &sources, "#"));
}

/// A harness nobody runs proves nothing, and one with its own `check` drifts from the rest.
#[test]
fn every_shell_harness_uses_the_library_and_is_run() {
    let root = root();
    let runner =
        std::fs::read_to_string(root.join("crates/engine/tests/first_boot_hooks.rs")).unwrap();
    let mut paths = Vec::new();
    for dir in [
        "base",
        "boot-methods",
        "crates",
        "devices",
        "features",
        "loaders",
        "socs",
    ] {
        files(&root, dir, &mut paths);
    }
    let mut found = Vec::new();
    for path in paths {
        let name = path.rsplit('/').next().unwrap();
        if !(name.starts_with("test-") && name.ends_with(".sh")) || name == "test-lib.sh" {
            continue;
        }
        let text = std::fs::read_to_string(root.join(&path)).unwrap();
        if !text.lines().any(|l| l == ". base/test-lib.sh") {
            found.push(format!("{path}: source base/test-lib.sh"));
        }
        if !runner.contains(&path) {
            found.push(format!("{path}: run it from first_boot_hooks.rs"));
        }
    }
    assert_none(&found);
}

/// A udev rule in two overlays is one rule that can be changed in one of them.
#[test]
fn no_udev_rule_is_in_two_overlays() {
    let root = root();
    let mut paths = Vec::new();
    for dir in [
        "base",
        "boot-methods",
        "devices",
        "features",
        "loaders",
        "socs",
    ] {
        files(&root, dir, &mut paths);
    }
    let mut seen = std::collections::BTreeMap::new();
    let mut found = Vec::new();
    for path in paths.into_iter().filter(|p| p.ends_with(".rules")) {
        let text = std::fs::read_to_string(root.join(&path)).unwrap();
        for rule in code(&text, "#", true) {
            if rule.trim().is_empty() {
                continue;
            }
            if let Some(first) = seen.insert(rule.clone(), path.clone()) {
                found.push(format!("{path} repeats {first}: {rule}"));
            }
        }
    }
    assert_none(&found);
}

#[test]
fn no_banned_crate_is_linked() {
    let lock = std::fs::read_to_string(root().join("Cargo.lock")).unwrap();
    let found: Vec<_> = BANNED_CRATES
        .iter()
        .filter(|(name, _)| lock.lines().any(|l| l == format!("name = \"{name}\"")))
        .map(|(name, instead)| format!("{name} is in Cargo.lock: use {instead}"))
        .collect();
    assert_none(&found);
}

/// The checker finds a copy outside the home, a home with nothing in it, and neither a
/// comment nor a test module where the rule does not cover tests.
#[test]
fn the_checker_reports_a_copy_and_a_stale_home() {
    let rule = |homes| Rule {
        job: "do it",
        construct: &["doit("],
        homes,
        call: "`helper`",
        in_tests: false,
    };
    let sources = [
        ("a.rs".to_string(), "fn a() { doit(); }".to_string()),
        (
            "b.rs".to_string(),
            "// doit()\n#[cfg(test)]\nmod tests {\n    doit();\n}".to_string(),
        ),
    ];
    assert_eq!(breaches(&[rule(&["a.rs"])], &sources, "//"), [""; 0]);
    assert_eq!(
        breaches(&[rule(&["b.rs"])], &sources, "//"),
        [
            "a.rs:1: to do it, use `helper`",
            "b.rs no longer contains what the rule to do it allows there: remove it from the rule"
        ]
    );
}
