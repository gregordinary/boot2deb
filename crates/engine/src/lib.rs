//! boot2deb engine — executes on Linux, performs build side effects, and emits the
//! structured event stream.
//!
//! # Lock, patches, and config
//!
//! Lock resolution is [`pins`], the patch verify-applies gate is [`patches`], and
//! kernel-config generation plus the parity check is [`kconfig`].
//!
//! Curating the series is [`patchimport`] (`patch import`). It fetches a patch,
//! normalizes it to canonical mbox (via [`boot2deb_core::mbox`]), and slots it into a
//! series' ordered scope list.
//!
//! # Compiling
//!
//! The compile steps run as subprocess stages: the [`build`] graph nodes
//! ([`build::kernel`], [`build::uboot`], [`build::userspace`], [`build::ffmpeg`]).
//! They read the resolved lock and emit the structured [`event`] stream.
//!
//! Reuse of a cloned and patched kernel or u-boot tree is gated by a Tier-1
//! [`signature`] stamp rather than by bare directory existence. A lock bump therefore
//! rebuilds instead of silently building on a stale checkout. The same stamps let
//! [`plan`] (`why-rebuild`) explain, offline, why each compile node will reuse or
//! rebuild its tree.
//!
//! The userspace and ffmpeg `.deb`s cross-build inside a [`sandbox`]: an arm64
//! userland bootstrapped and entered without root. All of this is built on the shared
//! [`git`] shell-outs, `make`/`merge_config.sh`, and blob verification ([`blobs`]).
//!
//! # Assembling an image
//!
//! The [`image`] node assembles the bootable disk image without root. GPT and `.xz`
//! are pure Rust, and the ext4 rootfs is formatted in-process by the pure-Rust
//! `ferrosys` formatter.
//!
//! The [`repo`] module assembles the build's `.deb`s into a local apt repo. That
//! includes the pre-built `extra_debs` a layer or feature pulls from outside the
//! mirror. [`extradebs`] materializes those into a content-addressed [`contentstore`] and
//! verifies them against their sha256 pins.
//!
//! The [`rootfs`] node bootstraps the device userland from that repo into the tarball
//! the image node formats, with a unique per-image first-boot password ([`secret`]).
//! Resolving the plan up front lets [`rootcache`] skip that bootstrap on an unchanged
//! *solved* package set (early cutoff), without ever reusing a stale solve.
//!
//! Every bootstrap fetches from one [`Archive`]: each pocket of the build's suite, at
//! the mirrors [`snapshot`] resolves for it. That is the live mirror, plus the
//! distribution's point-in-time copy when a captured snapshot is activated.
//! Its solved package manifest is verified against the committed reproducibility pin
//! by [`manifest`].
//!
//! # Diagnosis
//!
//! When reading a failed stage's captured output is not enough, [`shell`] stands that
//! stage's root up again. It hands the operator an interactive session in it.
//!
//! Host preflight for `doctor` is also here, over the one probe contract in
//! [`hosttool`]. It covers identity and cross status ([`preflight`]) plus
//! tool-presence checks with remediation ([`checks`]).
#![warn(missing_docs)]

pub mod archfetch;
pub mod archive;
pub mod artstore;
pub mod blobrepo;
pub mod blobs;
pub mod bootstrap;
pub mod build;
pub mod checks;
pub mod contentstore;
pub mod debfile;
pub mod dotnet;
pub mod error;
pub mod event;
pub mod extradebs;
pub mod gc;
pub mod git;
pub mod hosttool;
pub mod image;
pub mod kconfig;
pub mod keyring;
pub mod lockfile;
pub mod manifest;
pub mod netfetch;
pub mod package_inputs;
pub mod patchdelta;
pub mod patches;
pub mod patchfetch;
pub mod patchimport;
pub mod pins;
pub mod plan;
pub mod press;
pub mod publish;
pub mod repo;
pub mod rootcache;
pub mod rootfs;
pub mod sandbox;
pub mod secret;
pub mod selftest;
pub mod shell;
pub mod signature;
pub mod snapshot;
pub mod sources;
pub mod srcfetch;
pub mod toolchain;
pub mod tryboot;

use boot2deb_core::host::HostInfo;
use boot2deb_core::model::Arch;

pub use bootstrap::Archive;
pub use error::EngineError;
pub use event::{Event, EventSink, Step, Stream};

/// Version of `ferroday-cage`, the library that sandboxes every build command
/// ([`sandbox`]) and provisions the Debian roots they run in ([`rootfs`]).
///
/// Surfaced here because nothing else states it. The library versions on its own
/// schedule, so boot2deb's version does not imply it. A defect in containment or
/// provisioning belongs to the library rather than to the binary that linked it.
/// Deriving the number from boot2deb's own sends the report to the wrong project.
///
/// Re-exported rather than read at each use site, because this is the only crate in
/// the workspace that links the library. The pure core defines the provenance field
/// and the CLI fills it in. Neither can see the value without this.
pub const CAGE_VERSION: &str = ferroday_cage::VERSION;

/// Host identity + the two cross-arch facts for a given target arch.
///
/// This is the coarse "can this host build this target at all" summary. The concrete
/// tool/capability checks (`git`, user namespaces, an overlay, `qemu-user` binfmt,
/// with remediation) are [`checks::tool_checks`].
///
/// Only one of the two booleans is a host *requirement*. `cross_toolchain` decides what a
/// provisioned root is given, not what the host must have — the compiler is a package
/// either way. They are kept apart because they come apart: see
/// [`HostInfo::needs_cross_toolchain`] and [`HostInfo::needs_interpreter`].
#[derive(Debug, Clone)]
pub struct Preflight {
    /// Detected build host.
    pub host: HostInfo,
    /// Producing target binaries needs a cross toolchain → the cross root is
    /// bootstrapped with `crossbuild-essential-<target>` and the compile is passed
    /// `CROSS_COMPILE`. Not a host requirement: the toolchain is a package of that root.
    pub cross_toolchain: bool,
    /// Running target binaries needs a `qemu-user` interpreter and a registered binfmt
    /// handler → the target-arch sandbox's compiles and the rootfs's maintainer scripts
    /// are emulated. This one *is* a host requirement, since the interpreter runs on the
    /// host kernel's binfmt handler and no root can provide it.
    pub interpreter: bool,
}

/// Detect the host and answer both cross questions for `target_arch`.
pub fn preflight(target_arch: Arch) -> Preflight {
    let host = HostInfo::detect();
    Preflight {
        cross_toolchain: host.needs_cross_toolchain(target_arch),
        interpreter: host.needs_interpreter(target_arch),
        host,
    }
}

impl Preflight {
    /// Refuse a host that cannot run a build at all.
    ///
    /// Every stage past resolution assumes Linux — user namespaces for the sandbox,
    /// binfmt for the interpreter, the loop-free image assembly. Answering here rather
    /// than letting the pipeline discover it means a macOS client fails on the first
    /// thing it does. The alternative is failing minutes in, on whichever syscall
    /// happened to be first.
    pub fn ensure_can_build(&self) -> Result<(), EngineError> {
        if self.host.is_linux() {
            return Ok(());
        }
        Err(EngineError::HostNotLinux {
            os: self.host.os.to_string(),
        })
    }
}

/// Shared fixtures for the stage tests, so the resolved-RK1 build is defined once
/// rather than copied into each stage module.
#[cfg(test)]
pub(crate) mod test_support {
    use crate::error::EngineError;
    use crate::event::Step;
    use crate::sandbox::{BuildRoot, BuildRootSpec, BuildSandbox};
    use boot2deb_core::model::ResolvedBuild;
    use boot2deb_core::press::{SEED_PARTITION_BYTES, SEED_PARTLABEL};
    use boot2deb_core::{resolve_recipe, Overrides};
    use std::io::Cursor;
    use std::path::PathBuf;
    use std::sync::LazyLock;
    use uuid::Uuid;

    /// A [`BuildSandbox`] for the stage options of tests that never compile.
    ///
    /// Several stage tests exercise a step that runs no command — staging the produced
    /// `.deb`s, computing a signature — but must still fill in the options struct the
    /// stage takes. This stands in for the root those tests never reach, and panics if
    /// one ever does: a unit test must not provision a Debian userland, and a change
    /// that made it try should say so loudly rather than start downloading.
    pub(crate) struct UnusedSandbox;

    impl BuildSandbox for UnusedSandbox {
        fn describe(&self) -> String {
            "unused (test)".into()
        }

        fn base_manifest(&self) -> Option<PathBuf> {
            None
        }

        fn build_root(
            &self,
            _spec: &BuildRootSpec,
            _step: &Step,
        ) -> Result<BuildRoot, EngineError> {
            unreachable!("this test reaches no command, so it stages no build root")
        }
    }

    /// A step whose events go nowhere, for a test that asserts on what a function did
    /// rather than on what it reported.
    pub(crate) fn null_step() -> Step<'static> {
        fn ignore(_: crate::event::Event) {}
        Step::start(&ignore, "test")
    }

    pub(crate) use boot2deb_core::testsupport::repo_root;

    /// The recipe both fixtures below are the two halves of: the resolved build and
    /// its committed pins have to describe one build point, or a test pairing them
    /// asserts against a combination no build has.
    pub(crate) const RK1_MEDIA_ACCEL: &str = "turing-rk1/media-accel-forky";

    /// A shipped recipe, resolved as `build` resolves it.
    pub(crate) fn build_of(recipe: &str) -> ResolvedBuild {
        resolve_with(recipe, &Overrides::default())
    }

    /// The same under `overrides`, as command-line flags give them.
    pub(crate) fn resolve_with(recipe: &str, overrides: &Overrides) -> ResolvedBuild {
        resolve_recipe(&repo_root(), recipe, overrides).unwrap_or_else(|e| panic!("{recipe}: {e}"))
    }

    /// The resolved `turing-rk1/media-accel-forky` build, for stage tests that need
    /// real device / offset / soc values *and* the media userspace + ffmpeg pins.
    ///
    /// Resolved once for the whole test binary, since most stage tests ask for it.
    pub(crate) fn rk1_build() -> ResolvedBuild {
        static BUILD: LazyLock<ResolvedBuild> = LazyLock::new(|| build_of(RK1_MEDIA_ACCEL));
        BUILD.clone()
    }

    /// The resolved `asus-c201/forky` build: a depthcharge board with Debian's kernel.
    pub(crate) fn c201_build() -> ResolvedBuild {
        static BUILD: LazyLock<ResolvedBuild> = LazyLock::new(|| build_of("asus-c201/forky"));
        BUILD.clone()
    }

    /// The kconfig fragments and the device-tree sources a build of the shipped tree
    /// configures its kernel from, in the order the configuration names them.
    pub(crate) fn kernel_files(build: &ResolvedBuild) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let find = |rel: &str| {
            repo_root()
                .find_asset(rel)
                .unwrap_or_else(|| panic!("{rel}"))
        };
        let kernel = build.image.as_ref().and_then(|i| i.kernel.compiled());
        (
            kernel
                .iter()
                .flat_map(|k| &k.config_fragments)
                .map(|name| find(&format!("fragments/{name}.config")))
                .collect(),
            build.device_dts.iter().map(|rel| find(rel)).collect(),
        )
    }

    /// The [`BuildEnv`](crate::build::BuildEnv) of a cross build in roots that no test
    /// provisions, for the tests that compute cache keys.
    pub(crate) fn cross_build_env() -> crate::build::BuildEnv {
        crate::build::BuildEnv {
            cross_compile: Some("aarch64-linux-gnu-".into()),
            jobs: None,
            toolchain_id: "cross-a".into(),
            sandbox_id: "target-a".into(),
            packaging_id: "packaging-a".into(),
        }
    }

    /// The **committed** lock of a shipped recipe.
    ///
    /// The shipped file rather than a fixture assembled here: a synthetic lock is a
    /// second statement of what a lock looks like, and it drifts by staying valid while
    /// the real ones change.
    pub(crate) fn lock_of(recipe: &str) -> boot2deb_core::lock::Lock {
        let point = boot2deb_core::BuildPoint::parse(recipe).unwrap();
        repo_root()
            .lock(&point)
            .unwrap_or_else(|e| panic!("{recipe}: {e}"))
    }

    /// The lock [`rk1_build`] builds from, for tests that need every pin table a
    /// media-accel build has: the kernel and patches pins, the userspace sources,
    /// ffmpeg's base, and the rootfs suite.
    pub(crate) fn rk1_lock() -> boot2deb_core::lock::Lock {
        lock_of(RK1_MEDIA_ACCEL)
    }

    /// Where [`seeded_disk`] puts the seed partition: at 1 MiB.
    pub(crate) const SEED_FIRST_LBA: u64 = 2048;

    /// A disk image `len` bytes long, all zeros but for a GPT with `parts`, each a label, a
    /// first LBA and a length in sectors. The table is the one the image node writes. The
    /// `rootfs` entry is the bootable one, and the seed's has the seed's type.
    pub(crate) fn gpt_disk(len: u64, parts: &[(&str, u64, u64)]) -> Vec<u8> {
        use crate::image::{gpt, table};
        let specs: Vec<_> = parts
            .iter()
            .zip(0xb0..)
            .map(|(&(name, first_lba, length_lba), n)| gpt::PartitionSpec {
                name,
                first_lba,
                length_lba,
                part_type: if name == SEED_PARTLABEL {
                    table::BASIC_DATA_TYPE
                } else {
                    table::LINUX_FS_TYPE
                },
                flags: if name == "rootfs" {
                    table::LEGACY_BIOS_BOOTABLE
                } else {
                    0
                },
                guid: Uuid::from_bytes([n; 16]),
            })
            .collect();
        let mut disk = Cursor::new(vec![0u8; len as usize]);
        gpt::write_parts(&mut disk, len, Uuid::from_bytes([0xa1; 16]), &specs).unwrap();
        disk.into_inner()
    }

    /// A [`gpt_disk`] with the two partitions every image has: an unformatted seed, and a
    /// rootfs over everything behind it.
    pub(crate) fn seeded_disk(len: u64) -> Vec<u8> {
        let seed = SEED_PARTITION_BYTES / 512;
        let rootfs = SEED_FIRST_LBA + seed;
        gpt_disk(
            len,
            &[
                (SEED_PARTLABEL, SEED_FIRST_LBA, seed),
                ("rootfs", rootfs, len / 512 - rootfs - 33),
            ],
        )
    }

    /// One canned HTTP response: the status line after `HTTP/1.1`, extra header lines, each
    /// ending in CRLF, and the body.
    pub(crate) type Response<'a> = (&'a str, &'a str, Vec<u8>);

    /// Serve `responses` in order on an ephemeral localhost port, one connection each, and
    /// return the URL and the server, which ends with the requests it was sent. Hermetic:
    /// no external network.
    pub(crate) fn serve(
        responses: Vec<Response<'_>>,
    ) -> (String, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/thing", listener.local_addr().unwrap());
        let replies: Vec<Vec<u8>> = responses
            .into_iter()
            .map(|(status, headers, body)| {
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\
                     {headers}\r\n",
                    body.len()
                );
                [head.into_bytes(), body].concat()
            })
            .collect();
        let server = std::thread::spawn(move || {
            replies
                .iter()
                .map(|reply| {
                    let (mut connection, _) = listener.accept().unwrap();
                    let mut request = [0u8; 4096];
                    let read = connection.read(&mut request).unwrap_or(0);
                    // The client may give up on a reply it has seen enough of.
                    let _ = connection.write_all(reply);
                    String::from_utf8_lossy(&request[..read]).into_owned()
                })
                .collect()
        });
        (url, server)
    }

    /// [`serve`] of one response, ending with the one request.
    pub(crate) fn serve_once(
        status: &str,
        headers: &str,
        body: Vec<u8>,
    ) -> (String, std::thread::JoinHandle<String>) {
        let (url, server) = serve(vec![(status, headers, body)]);
        let one = std::thread::spawn(move || server.join().unwrap().remove(0));
        (url, one)
    }

    /// Make `dir` a git repository with one commit of everything in it, dated
    /// `epoch`, and return that commit.
    pub(crate) fn git_repo(dir: &std::path::Path, epoch: u64) -> String {
        let date = format!("{epoch} +0000");
        let git = |args: &[&str]| {
            let out = crate::git::command(Some(dir))
                .args(["-c", "user.name=t", "-c", "user.email=t@t.invalid"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .env("GIT_COMMITTER_DATE", &date)
                .env("GIT_AUTHOR_DATE", &date)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        git(&["commit", "-q", "--allow-empty", "-m", "base"]);
        git(&["rev-parse", "HEAD"])
    }
}
