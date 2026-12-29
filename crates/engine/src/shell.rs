//! An interactive shell in the root a build stage compiles in — the `shell` command.
//!
//! A failed compile is ordinarily diagnosed from captured output. This is the other
//! way: stand the stage's root up again, enter it, and look at it. The session gets
//! what the compile had:
//!
//! - The same base tree
//! - The same layered build-dependencies
//! - The same mounts
//! - The same declared environment
//! - The same identity map
//!
//! Linux side effects, like the rest of the engine. It provisions the root
//! ([`crate::sandbox`]). It then relays the operator's terminal to the sandbox's own
//! through the sandbox library's [`Relay`], for as long as the session lasts.
//!
//! # What "the same root" means, and what it does not
//!
//! The root is **re-staged, not attached to**. A [`BuildRoot`](crate::sandbox::BuildRoot) is disposable by
//! construction. Its overlay upper is discarded when the stage that declared it ends,
//! including when it ends in a failure.
//!
//! So what a session enters is the root that stage's declaration produces, rather than
//! the dead run's writable layer. That is the same immutable base tree, resolved from
//! the same mirrors, plus the same declared build-dependency set. What the compile
//! *wrote* into its upper is gone. What it wrote into the work dir is bound, at its
//! host path, and is what a diagnosis is usually after.
//!
//! The session's layer is staged into a directory of its own, the stage's name with a
//! prefix. Opening one while a build of the same recipe runs therefore cannot reclaim
//! that build's upper out from under it.
//!
//! # The one deviation from the build profile
//!
//! Every command boot2deb runs in a sandbox launches under the one profile
//! [`crate::sandbox`] defines. A session launches under that profile with **standard
//! input reset to [`Stdio::Inherit`]**. Two reasons, and they are the same reason:
//!
//! - A terminal launch is *refused* against a stream disposition that has a
//!   destination of its own, since the pseudoterminal's replica is already all three
//!   streams. `Stdio::Null` has one.
//! - The hazard `Stdio::Null` exists to close is not reintroduced. It keeps a build out
//!   of the operator's session, where a maintainer script could read `/dev/tty` and push
//!   characters into the operator's input queue. A terminal launch has a session *and
//!   a controlling terminal* of its own, so `/dev/tty` inside resolves to the sandbox's
//!   own pseudoterminal. The operator is not sharing that with anything.
//!
//! `stop_with_caller` stays as the profile sets it, which is what an interactive session
//! wants anyway: kill boot2deb and the session goes with it.
//!
//! # The terminal inside
//!
//! The pseudoterminal is allocated inside the sandbox, from the `/dev/ptmx` of the
//! profile's managed `/dev`. It therefore has a device node in the sandbox's own
//! `/dev/pts`, which `tty(1)`, `who` and `GPG_TTY` (and so `pinentry`) name. `isatty`, `tcsetattr`, the
//! line discipline, the window size, job control, `/dev/tty`, and a nested allocation
//! for `tmux` or `script` all work as on a console.
//!
//! # Signals and the caller's terminal
//!
//! A resize of the operator's window is passed to the sandbox's terminal. `SIGINT`,
//! `SIGTERM`, `SIGHUP` and `SIGQUIT` sent to boot2deb from outside are forwarded to the
//! session, and a second one kills it. A `SIGTSTP` from outside suspends boot2deb with
//! the caller's terminal restored, and `fg` re-enters raw mode. A typed `^C` or `^Z` is a
//! byte like any other, which the sandbox's own line discipline turns into the sandbox's
//! own signal.
//!
//! The user-facing description of the command is the CLI reference page,
//! `docs/src/reference/cli.md`.

use crate::build::{self, ffmpeg, kernel, kmod, tfa, uboot, userspace};
use crate::error::{cage_message, EngineError};
use crate::event::{EventSink, Step};
use crate::lockfile::LockFile;
use crate::sandbox::{
    BuildRootSpec, BuildSandbox, CompileRoot, PackagingSandbox, PackagingSession, SandboxRun,
};
use boot2deb_core::lock::Lock;
use boot2deb_core::ResolvedBuild;
use ferroday_cage::relay::{install_panic_restore, Relay, RelayError, Signals};
use ferroday_cage::{Stdio, Terminal};
use std::io::IsTerminal;
use std::os::fd::BorrowedFd;
use std::path::{Path, PathBuf};

/// The command a session runs when the caller gives none.
///
/// `bash` rather than `sh`: it is Essential in Debian, so every root here contains it,
/// and an interactive session is the one place its line editing and history are worth
/// having. Resolved against `PATH` inside the root like every other bare tool name the
/// stages pass, so it is the root's own `bash` and never the host's.
const DEFAULT_COMMAND: &str = "bash";

/// Which of a build's roots a session enters, and which stage's build-dependencies it
/// layers over it.
///
/// One variant per root a build command can fail in. The rootfs is deliberately not
/// among them. That tree is a per-run temporary: bootstrapped, customized, exported to
/// a tarball and removed within one stage. There is no tree for a later session to
/// enter.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ShellStage {
    /// The cross root the kernel compiles in, layered with the kernel stage's
    /// build-dependencies.
    Kernel,
    /// The cross root u-boot compiles in, layered with the u-boot stage's
    /// build-dependencies.
    Uboot,
    /// The cross root Trusted Firmware-A compiles in. The TF-A stage layers nothing
    /// over the base, so a session enters it with the toolchain alone, as the build
    /// does.
    Tfa,
    /// The cross root an out-of-tree module compiles in. An out-of-tree module build
    /// *is* a kbuild invocation, so it declares the kernel stage's set, exactly as the
    /// kmod stage does.
    Kmod,
    /// The target-arch root the MPP/RGA/Mali packages compile in.
    Userspace,
    /// The target-arch root ffmpeg compiles in, layered with the suite's codec
    /// libraries *and* this build's own userspace `.deb`s from a local pool.
    Ffmpeg,
    /// The host-arch packaging root a staged tree becomes a `.deb` in. Never layered,
    /// so a session enters the base itself.
    Packaging,
}

/// Which root a [`ShellStage`] uses — the discriminator [`open`] resolves against the
/// three roots it is given.
///
/// Separate from the stage because several stages share a root: naming the root is what
/// decides which sandbox to enter, and naming the stage is what decides what to layer
/// over it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RootKind {
    /// The host-arch cross root ([`SandboxRole::Cross`](crate::sandbox::SandboxRole)).
    Cross,
    /// The target-arch build root ([`SandboxRole::Target`](crate::sandbox::SandboxRole)).
    Target,
    /// The host-arch packaging root ([`PackagingSandbox`]).
    Packaging,
}

impl ShellStage {
    /// The stage's name as the CLI writes it.
    pub fn as_str(self) -> &'static str {
        match self {
            ShellStage::Kernel => "kernel",
            ShellStage::Uboot => "uboot",
            ShellStage::Tfa => "tfa",
            ShellStage::Kmod => "kmod",
            ShellStage::Userspace => "userspace",
            ShellStage::Ffmpeg => "ffmpeg",
            ShellStage::Packaging => "packaging",
        }
    }

    /// Which root this stage compiles or packages in.
    fn root(self) -> RootKind {
        match self {
            ShellStage::Kernel | ShellStage::Uboot | ShellStage::Tfa | ShellStage::Kmod => {
                RootKind::Cross
            }
            ShellStage::Userspace | ShellStage::Ffmpeg => RootKind::Target,
            ShellStage::Packaging => RootKind::Packaging,
        }
    }

    /// The name the session's overlay upper is staged under
    /// ([`BuildRootSpec::stage`]) — the stage's own, prefixed.
    ///
    /// Deliberately not the stage's own directory. Staging a layer first reclaims the
    /// directory it stages into, so sharing the name with the stage would let a session
    /// pull the ground out from under a build of the same recipe running beside it. The
    /// resolved layer is identical either way: the name affects nothing but the
    /// directory and a log line.
    fn layer_stage(self) -> &'static str {
        match self {
            ShellStage::Kernel => "shell-kernel",
            ShellStage::Uboot => "shell-uboot",
            ShellStage::Tfa => "shell-tfa",
            ShellStage::Kmod => "shell-kmod",
            ShellStage::Userspace => "shell-userspace",
            ShellStage::Ffmpeg => "shell-ffmpeg",
            ShellStage::Packaging => "shell-packaging",
        }
    }

    /// The stage's own tree under `work_dir` — where a session starts when the tree is
    /// there.
    ///
    /// Read from each stage module's own accessor rather than composed here, so the
    /// session and the compile cannot disagree about where a stage's tree lives.
    /// [`ShellStage::Packaging`] has none: it archives trees the other stages staged
    /// and has no tree of its own.
    fn tree_dir(self, work_dir: &Path) -> Option<PathBuf> {
        match self {
            ShellStage::Kernel => Some(kernel::tree_dir(work_dir)),
            ShellStage::Uboot => Some(uboot::tree_dir(work_dir)),
            ShellStage::Tfa => Some(tfa::tree_dir(work_dir)),
            ShellStage::Kmod => Some(kmod::stage_dir(work_dir)),
            ShellStage::Userspace => Some(userspace::stage_dir(work_dir)),
            ShellStage::Ffmpeg => Some(ffmpeg::tree_dir(work_dir)),
            ShellStage::Packaging => None,
        }
    }
}

/// The three roots a build stands up, for [`open`] to choose between.
///
/// All three, rather than the one the stage needs. The caller then cannot hand over a
/// root that does not match the stage it asked for. That would be a session in the
/// wrong architecture, reported as nothing at all.
pub struct ShellRoots<'a> {
    /// The target-arch build sandbox, or `None` for a build that resolves no image
    /// suite and so stands one up nowhere. Asking for a stage that needs it is then an
    /// error naming why.
    pub target: Option<&'a dyn BuildSandbox>,
    /// The host-arch cross build sandbox. Unconditional: every deliverable compiles.
    pub cross: &'a dyn BuildSandbox,
    /// The host-arch packaging root. Unconditional, for the same reason.
    pub packaging: &'a PackagingSandbox,
}

/// What a session runs, where, and with what visible to it.
pub struct ShellOptions<'a> {
    /// Which root to enter and what to layer over it.
    pub stage: ShellStage,
    /// The build's scratch tree, bound read-write at its host path. Every stage's
    /// tree, scratch and output live under it, so one bind covers all of them.
    pub work_dir: &'a Path,
    /// The `.deb`s the userspace stage published for this lock, checked against their
    /// recorded digests by the caller. Read only by [`ShellStage::Ffmpeg`], whose layer
    /// resolves this build's own userspace packages out of a pool assembled from them.
    /// That is the same dependency and the same set the ffmpeg stage has. Empty for
    /// every other stage.
    pub userspace_debs: &'a [PathBuf],
    /// The prebuilt `.deb`s the build adds to that pool for the libraries the suite's
    /// archive lacks, materialized by the caller as `build` materializes them. Read only
    /// by [`ShellStage::Ffmpeg`]. Empty for every other stage.
    pub extra_debs: &'a [PathBuf],
    /// Further host paths to bind at their host path, for inputs that live outside the
    /// work dir. Those are the config root's kernel fragments and board device trees,
    /// which a compile in this root reads by absolute path.
    ///
    /// Read-write, like every bind a stage makes, because the point is the mounts the
    /// compile had. The kernel stage binds those same fragment files read-write. A
    /// session that could not re-run `merge_config.sh` the way the stage runs it would
    /// be a different environment wearing the same name.
    pub binds: &'a [PathBuf],
    /// The command and its arguments, or empty for an interactive `bash`.
    pub argv: &'a [String],
    /// Environment entries applied over the stage's own. `TERM` matters above all,
    /// and the declared sandbox environment does not contain it because a build has no
    /// terminal to describe.
    pub env: &'a [(String, String)],
    /// The userspace trees the build being reproduced compiles — the SoC's set narrowed
    /// by its `--userspace` flags. It decides what the layer contains: a tree's own
    /// `build_deps` are layered for the whole stage. Read only by
    /// [`ShellStage::Userspace`] and [`ShellStage::Ffmpeg`].
    pub userspace: &'a [boot2deb_core::model::UserspaceTree],
    /// The `CROSS_COMPILE` prefix the kernel, u-boot and kmod stages compile with. It
    /// is `None` where the cross root is already the target's architecture and the
    /// compile is native.
    pub cross_compile: Option<&'a str>,
}

/// Stand up `opts.stage`'s root and hold an interactive session in it, returning the
/// process exit code a caller adopts as its own. That is the command's code where it
/// exited, and the shell convention `128 + signal` where it was signalled. It is the
/// number a script wrapping `boot2deb shell` would read from the command run any other
/// way, and the convention is [`ferroday_cage::ExitStatus::shell_code`]'s documented
/// promise.
///
/// Provisions the root the stage compiles in, bootstrapping the base if this work dir
/// has none, then staging the stage's declared build-dependencies over it. It relays
/// the caller's terminal to a pseudoterminal inside it until the command exits.
///
/// The `step` is finished before the session starts, so the provisioning it reports and
/// the session's own output never interleave on one terminal.
///
/// Fails with [`ShellNeedsTerminal`](EngineError::ShellNeedsTerminal) when standard
/// input is not a terminal, before any provisioning. Standing a root up can take
/// minutes on a cold cache, and there is nothing to relay at either end.
pub fn open(
    build: &ResolvedBuild,
    lock: &Lock,
    opts: &ShellOptions,
    roots: &ShellRoots,
    sink: &dyn EventSink,
) -> Result<u8, EngineError> {
    require_terminal()?;
    let step = Step::start(sink, "shell");

    let argv = argv(opts);
    let env = session_env(build, lock, opts)?;
    let work = start_dir(opts);
    let mut binds = vec![opts.work_dir.to_path_buf()];
    binds.extend(opts.binds.iter().cloned());

    let sandbox: Option<&dyn BuildSandbox> = match opts.stage.root() {
        RootKind::Packaging => None,
        RootKind::Cross => Some(roots.cross),
        RootKind::Target => Some(roots.target.ok_or(EngineError::StageNotApplicable {
            stage: opts.stage.as_str(),
            why: "this build resolves no image suite, so it stands up no target-arch \
                  build sandbox — the stages that compile in one do not run for it",
        })?),
    };

    // One session per stage: its layer and its pool are at fixed paths, and a session
    // first removes what the one before it left there.
    let _session = LockFile::exclusive(&session_lock_path(opts.work_dir, opts.stage), || {
        step.log(format!(
            "waiting for another {} session in this work directory to end",
            opts.stage.as_str()
        ));
    })?;

    // Held for the whole session: dropping a build root discards the overlay upper the
    // session is running in, which would pull the filesystem out from under it.
    let held: Option<CompileRoot>;
    let packaging: Option<PackagingSession>;
    let profile = match sandbox {
        None => {
            held = None;
            step.log(format!("root: {}", roots.packaging.describe()));
            let session = roots.packaging.session(
                &opts.work_dir.join("shell").join(opts.stage.layer_stage()),
                &step,
            )?;
            let profile = session.profile();
            packaging = Some(session);
            profile
        }
        Some(sandbox) => {
            step.log(format!("root: {}", sandbox.describe()));
            // Assembled before the layer, as the ffmpeg stage assembles it: the layer
            // resolves this build's own `.deb`s out of it like any other package.
            let pool = match opts.stage {
                ShellStage::Ffmpeg => ffmpeg_pool(build, opts)?.assemble(
                    &opts.work_dir.join("shell").join("ffmpeg-pool"),
                    build::image_suite(lock, ffmpeg::NODE)?,
                    build.arch.debian_arch(),
                    // A session is not an artifact anything reproduces.
                    None,
                    &step,
                )?,
                _ => None,
            };
            let packages = layer_packages(build, lock, opts)?;
            let packages: Vec<&str> = packages.iter().map(String::as_str).collect();
            let root = build::stage_root(
                sandbox,
                &BuildRootSpec {
                    packages: &packages,
                    pool: pool.as_ref().map(|pool| pool.file_url()),
                    stage: opts.stage.layer_stage(),
                },
                &binds,
                &step,
            )?;
            let profile = root.root.profile();
            held = Some(root);
            packaging = None;
            profile
        }
    };

    let context = format!("open a shell in the {} root", opts.stage.as_str());
    let spec = SandboxRun {
        work: &work,
        binds: held.as_ref().map_or(&binds, |root| &root.binds),
        env: &env,
        argv: &argv,
        context: &context,
        probe: None,
    };
    // The one deviation from the build profile — see the [module docs](self).
    let cage = crate::sandbox::build_cage(profile.stdin(Stdio::Inherit), &spec)?;
    step.log(format!(
        "entering {} in {} — exit the shell to leave",
        argv.join(" "),
        work.display()
    ));
    // Before the relay, so the step's rendering and the session's output do not share
    // the terminal.
    step.finish();

    let end = relay(&cage, &context)?;
    // Explicit, and after the session rather than at the end of the function: the upper
    // is reclaimed when the session ends, not when the process does.
    drop(held);
    drop(packaging);
    Ok(end)
}

/// The lock one session of `stage` has for as long as it is open.
fn session_lock_path(work_dir: &Path, stage: ShellStage) -> PathBuf {
    work_dir
        .join("shell")
        .join(format!("{}.lock", stage.as_str()))
}

/// The command to run: the caller's, or [`DEFAULT_COMMAND`] where it gave none.
fn argv(opts: &ShellOptions) -> Vec<String> {
    if opts.argv.is_empty() {
        vec![DEFAULT_COMMAND.to_string()]
    } else {
        opts.argv.to_vec()
    }
}

/// Where the session starts: the stage's own tree when this work dir has one, else
/// the work dir.
///
/// A session opened to diagnose a failed compile wants to start where the compile was,
/// and a session opened before any build has one honest answer left — the work dir,
/// which is bound and exists.
fn start_dir(opts: &ShellOptions) -> PathBuf {
    opts.stage
        .tree_dir(opts.work_dir)
        .filter(|tree| tree.is_dir())
        .unwrap_or_else(|| opts.work_dir.to_path_buf())
}

/// The session's environment: the stage's own build variables, then the caller's
/// entries over them.
///
/// The caller's last, so a `TERM` it passes is the one the shell sees. Both are applied
/// over the profile's declared [`SANDBOX_ENV`](crate::sandbox), which is what a compile
/// in this root sees.
///
/// # Errors
///
/// A kernel tree in the work dir whose locked commit or version cannot be read.
fn session_env(
    build: &ResolvedBuild,
    lock: &Lock,
    opts: &ShellOptions,
) -> Result<Vec<(String, String)>, EngineError> {
    let mut env = stage_env(
        build,
        opts,
        kernel::source_date_epoch(opts.work_dir, lock)?,
        lock.kernel.as_ref().map(|k| k.revision),
        opts.cross_compile,
    );
    let tree = kernel::tree_dir(opts.work_dir);
    if let (ShellStage::Kernel, Some(pin), true) = (opts.stage, &lock.kernel, tree.is_dir()) {
        env.push(kernel::package_version_var(&tree, pin.revision)?);
    }
    env.extend(opts.env.iter().cloned());
    Ok(env)
}

/// The build variables the stage's own `make` invocations pass, so a command re-run by
/// hand in here is the command the stage ran.
///
/// Split from [`session_env`] around the values that need a lock and a work dir, so
/// the mapping itself is testable from a resolved build alone. `kernel_revision` is the
/// lock's, and a lock that compiles no kernel has none. A kernel or kmod session then
/// sets no kbuild variables, as there is no kernel build for it to repeat.
fn stage_env(
    build: &ResolvedBuild,
    opts: &ShellOptions,
    source_date_epoch: Option<u64>,
    kernel_revision: Option<u32>,
    cross_compile: Option<&str>,
) -> Vec<(String, String)> {
    let mut env = match (opts.stage, kernel_revision) {
        // A kbuild invocation either way: the kmod stage compiles its modules against
        // the kernel tree with the kernel's own variables.
        (ShellStage::Kernel, Some(revision)) => kernel::kbuild_env(
            build,
            source_date_epoch,
            revision,
            &[&kernel::tree_dir(opts.work_dir)],
        ),
        // The session is not told which module a command will build, so it maps the
        // directory holding every driver tree. A module compiled by hand here therefore
        // records its sources one directory deeper than the stage's own compile does.
        (ShellStage::Kmod, Some(revision)) => kernel::kbuild_env(
            build,
            source_date_epoch,
            revision,
            &[
                &kernel::tree_dir(opts.work_dir),
                &kmod::stage_dir(opts.work_dir),
            ],
        ),
        _ => Vec::new(),
    };
    // The stages that compile in the cross root, which is where a toolchain prefix
    // means anything. `None` is a cross root that is already the target's architecture.
    if matches!(
        opts.stage,
        ShellStage::Kernel | ShellStage::Kmod | ShellStage::Uboot | ShellStage::Tfa
    ) {
        env.extend(build::cross_env(cross_compile));
    }
    env
}

/// The build-dependency set the stage layers over its base — each stage's own
/// declaration, read from the stage module rather than restated.
///
/// `build` supplies the axes a set depends on that the lock does not contain — the ffmpeg
/// stage's license flavor, whose two forms layer different `-dev` packages. Taken from
/// the resolution rather than repeated as a session option, so the session cannot be
/// told a flavor the build was not.
fn layer_packages(
    build: &ResolvedBuild,
    lock: &Lock,
    opts: &ShellOptions,
) -> Result<Vec<String>, EngineError> {
    let owned = |v: &[&str]| v.iter().map(|s| (*s).to_string()).collect();
    let trees = opts.userspace;
    Ok(match opts.stage {
        ShellStage::Kernel | ShellStage::Kmod => owned(kernel::BUILD_DEPS),
        ShellStage::Uboot => owned(uboot::UBOOT_BUILD_DEPS),
        // The TF-A stage layers nothing: the toolchain and `make` are the base's.
        ShellStage::Tfa => Vec::new(),
        ShellStage::Userspace => userspace::layer_packages(trees),
        ShellStage::Ffmpeg => {
            // Read for its error, not its value: a session in the ffmpeg root is only
            // meaningful over a lock that pins the userspace `.deb`s it layers.
            ffmpeg::pins(lock)?;
            let suite = build::image_suite(lock, ffmpeg::NODE)?;
            ffmpeg::layer_packages(&ffmpeg_selection(build, opts)?, suite)
        }
        // Nothing is added: the packaging root's contents are fixed at bootstrap.
        ShellStage::Packaging => Vec::new(),
    })
}

/// What the ffmpeg a session diagnoses links: the image's libraries and license flavor,
/// and the userspace trees the build compiles.
fn ffmpeg_selection<'a>(
    build: &'a ResolvedBuild,
    opts: &ShellOptions<'a>,
) -> Result<ffmpeg::Selection<'a>, EngineError> {
    let image = build::nodes::media_accel(build)
        .map_err(|why| build::NodeKind::Ffmpeg.not_applicable(why))?;
    Ok(ffmpeg::Selection::of(image, opts.userspace))
}

/// The pool [`ShellStage::Ffmpeg`]'s layer resolves this build's own packages from, which
/// is the ffmpeg stage's.
///
/// It is written to the session's own directory rather than over the stage's, for the
/// reason the session stages its layer under its own name: a build running beside it is
/// using that one.
fn ffmpeg_pool<'a>(
    build: &'a ResolvedBuild,
    opts: &ShellOptions<'a>,
) -> Result<ffmpeg::BuildPool<'a>, EngineError> {
    Ok(ffmpeg::BuildPool {
        selection: ffmpeg_selection(build, opts)?,
        userspace_debs: opts.userspace_debs,
        extra_debs: opts.extra_debs,
    })
}

/// Refuse a session with no terminal on the caller's end.
fn require_terminal() -> Result<(), EngineError> {
    if std::io::stdin().is_terminal() {
        Ok(())
    } else {
        Err(EngineError::ShellNeedsTerminal)
    }
}

/// Relay the caller's terminal to the sandbox's own until the command exits, through
/// the sandbox library's [`Relay`].
///
/// The caller's terminal is in raw mode for the session: the sandbox's own line
/// discipline is the one that echoes, edits lines and turns `^C` into a signal, and two
/// line disciplines in series would do all of it twice. The relay restores it on every
/// exit it can observe, and the panic hook restores it before a panic message prints.
///
/// [`Signals`] is installed here, after the root is provisioned, rather than when the
/// command starts. Blocking the relayed signals is process-wide and permanent, so
/// installed earlier it would hold an operator's `^C` through a provisioning that can
/// take minutes. Nothing boot2deb starts outlives that provisioning: its fetch workers
/// are joined before it returns. So no thread is left to take a signal the relay
/// should read.
fn relay(cage: &ferroday_cage::Cage, context: &str) -> Result<u8, EngineError> {
    let fail = |err: RelayError| relay_error(context, err);
    let signals = Signals::install().map_err(fail)?;
    install_panic_restore();
    let tty = rustix::stdio::stdin();
    // A dimension this terminal cannot report is left at the library's stated default
    // rather than propagated: zero is what a terminal reports when its size is
    // *unknown*, and passing it on leaves the sandbox with a terminal that reports "no
    // size" to everything that asks.
    let (rows, cols) = window_size(tty).unwrap_or((0, 0));
    let (mut running, pty) = cage
        .spawn_terminal(&Terminal::new().size(rows, cols))
        .map_err(|source| EngineError::Sandbox {
            context: context.to_string(),
            source,
        })?;
    let status = Relay::new(tty, rustix::stdio::stdout())
        .raw(true)
        .run(&mut running, &pty, &signals)
        .map_err(fail)?
        .expect("no deadline is set, so the relay always collects the command's exit");
    Ok(status.shell_code())
}

/// A relay failure as the engine reports it: the sandbox's own as
/// [`Sandbox`](EngineError::Sandbox), and the relay's plumbing, the caller's terminal
/// and the signal descriptor, as [`Terminal`](EngineError::Terminal).
fn relay_error(context: &str, err: RelayError) -> EngineError {
    match err {
        RelayError::Cage(source) => EngineError::Sandbox {
            context: context.to_string(),
            source,
        },
        RelayError::Io { op, source, .. } => EngineError::Terminal {
            context: op,
            source,
        },
        // `#[non_exhaustive]`: a failure this release cannot name keeps its whole
        // rendering rather than being folded into one it is not.
        other => EngineError::Terminal {
            context: "relay the session",
            source: std::io::Error::other(cage_message(&other)),
        },
    }
}

/// The window size `fd` reports, as (rows, columns), or `None` when it reports none —
/// which is what a terminal opened by something that was itself started without a size
/// reports.
fn window_size(fd: BorrowedFd<'_>) -> Option<(u16, u16)> {
    rustix::termios::tcgetwinsize(fd)
        .ok()
        .map(|size| (size.ws_row, size.ws_col))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{rk1_build, rk1_lock};

    /// Options for the pure helpers: everything a session needs that is not a root.
    fn opts<'a>(
        stage: ShellStage,
        work_dir: &'a Path,
        argv: &'a [String],
        userspace: &'a [boot2deb_core::model::UserspaceTree],
    ) -> ShellOptions<'a> {
        ShellOptions {
            stage,
            work_dir,
            userspace_debs: &[],
            extra_debs: &[],
            binds: &[],
            argv,
            env: &[],
            userspace,
            cross_compile: None,
        }
    }

    /// The trees the RK1 fixture's SoC declares, less the optional ones — the set a
    /// plain `build` would compile.
    fn rk1_trees(build: &ResolvedBuild) -> Vec<boot2deb_core::model::UserspaceTree> {
        build
            .image
            .iter()
            .flat_map(|i| &i.userspace)
            .filter(|t| !t.optional)
            .cloned()
            .collect()
    }

    /// Each stage layers the set its own stage module declares, so a session's root is
    /// the compile's root and not one that resembles it. Asserted against the stage
    /// modules' own constants rather than literals — a package added to a stage's
    /// build-dependencies must reach the session without anyone editing this module.
    #[test]
    fn every_stage_layers_what_its_stage_declares() {
        let dir = PathBuf::from("/nonexistent");
        let lock = rk1_lock();
        let build = rk1_build();
        let trees = rk1_trees(&build);
        let layer = |stage| layer_packages(&build, &lock, &opts(stage, &dir, &[], &trees)).unwrap();
        let owned = |v: &[&str]| -> Vec<String> { v.iter().map(|s| (*s).to_string()).collect() };

        assert_eq!(layer(ShellStage::Kernel), owned(kernel::BUILD_DEPS));
        // An out-of-tree module build is a kbuild invocation: the same set, deliberately.
        assert_eq!(layer(ShellStage::Kmod), owned(kernel::BUILD_DEPS));
        assert_eq!(layer(ShellStage::Uboot), owned(uboot::UBOOT_BUILD_DEPS));
        assert_eq!(
            layer(ShellStage::Userspace),
            userspace::layer_packages(&trees)
        );
        assert_eq!(
            layer(ShellStage::Ffmpeg),
            ffmpeg::layer_packages(
                &ffmpeg::Selection::of(build.image.as_ref().unwrap(), &trees),
                &lock.rootfs.as_ref().unwrap().suite
            )
        );
        // The packaging root is never layered.
        assert!(layer(ShellStage::Packaging).is_empty());
    }

    /// An optional tree's development packages reach the session exactly when the
    /// userspace stage would have built that tree — the set is an input to the layer,
    /// not only to the compile.
    #[test]
    fn an_optional_trees_build_deps_reach_the_userspace_layer() {
        let dir = PathBuf::from("/nonexistent");
        let lock = rk1_lock();
        let build = rk1_build();
        // Every tree, including the optional ones — what `--userspace libmali` asks for.
        let all: Vec<_> = build
            .image
            .iter()
            .flat_map(|i| &i.userspace)
            .cloned()
            .collect();
        let with = opts(ShellStage::Userspace, &dir, &[], &all);
        assert_eq!(
            layer_packages(&build, &lock, &with).unwrap(),
            userspace::layer_packages(&all)
        );
        assert!(layer_packages(&build, &lock, &with)
            .unwrap()
            .contains(&"libwayland-dev".to_string()));
    }

    /// No two stages share an overlay upper, and none shares one with the build stage of
    /// the same name — a session must not reclaim the directory a build beside it is
    /// compiling in.
    #[test]
    fn every_stage_stages_its_layer_under_its_own_name() {
        let stages = [
            ShellStage::Kernel,
            ShellStage::Uboot,
            ShellStage::Kmod,
            ShellStage::Userspace,
            ShellStage::Ffmpeg,
            ShellStage::Packaging,
        ];
        let mut names: Vec<&str> = stages.iter().map(|s| s.layer_stage()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), stages.len(), "two stages share an upper");
        for stage in stages {
            assert_ne!(
                stage.layer_stage(),
                stage.as_str(),
                "the session shares the build stage's upper"
            );
        }
    }

    /// A session starts in the stage's own tree when the work dir has one, and in the
    /// work dir when it does not — which is every session opened before that stage has
    /// ever run.
    #[test]
    fn a_session_starts_in_the_stages_tree_when_there_is_one() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path();
        assert_eq!(start_dir(&opts(ShellStage::Kernel, work, &[], &[])), work);

        std::fs::create_dir_all(kernel::tree_dir(work)).unwrap();
        assert_eq!(
            start_dir(&opts(ShellStage::Kernel, work, &[], &[])),
            kernel::tree_dir(work)
        );
        // The packaging root has no tree, so it always starts in the work dir.
        assert_eq!(
            start_dir(&opts(ShellStage::Packaging, work, &[], &[])),
            work
        );
    }

    /// The kernel and kmod sessions include the kbuild variables their stage compiles
    /// with, so a `make` re-run by hand in there is the `make` the stage ran; the
    /// stages that are not kbuild invocations include none.
    #[test]
    fn a_kbuild_session_contains_the_kbuild_variables() {
        let build = rk1_build();
        let dir = PathBuf::from("/nonexistent");
        let env = |stage| {
            stage_env(
                &build,
                &opts(stage, &dir, &[], &[]),
                Some(1700),
                Some(1),
                Some("aarch64-"),
            )
        };
        let has = |env: &[(String, String)], key: &str, value: &str| {
            env.iter().any(|(k, v)| k == key && v == value)
        };

        let kernel = env(ShellStage::Kernel);
        assert!(has(&kernel, "ARCH", "arm64"));
        assert!(has(&kernel, "SOURCE_DATE_EPOCH", "1700"));
        assert!(has(&kernel, "CROSS_COMPILE", "aarch64-"));
        assert!(has(
            &kernel,
            "KCFLAGS",
            "-fdebug-prefix-map=/nonexistent/linux=."
        ));
        // A kmod session is the kernel's, plus the directory its driver trees live in
        // mapped out of the debug information as well.
        let kmod = env(ShellStage::Kmod);
        assert!(has(
            &kmod,
            "KCFLAGS",
            "-fdebug-prefix-map=/nonexistent/linux=. -fdebug-prefix-map=/nonexistent/kmod=."
        ));
        let without_maps = |env: Vec<(String, String)>| {
            env.into_iter()
                .filter(|(k, _)| k != "KCFLAGS" && k != "KAFLAGS")
                .collect::<Vec<_>>()
        };
        assert_eq!(without_maps(kmod), without_maps(kernel));

        // u-boot cross-compiles but is not kbuild: the toolchain prefix, nothing else.
        let uboot = env(ShellStage::Uboot);
        assert_eq!(uboot.len(), 1);
        assert!(has(&uboot, "CROSS_COMPILE", "aarch64-"));

        // The target-arch roots compile natively for the target; a prefix there would
        // name a toolchain nothing in the root has.
        assert!(env(ShellStage::Userspace).is_empty());
        assert!(env(ShellStage::Ffmpeg).is_empty());
        assert!(env(ShellStage::Packaging).is_empty());
    }

    /// A native cross root — one already at the target's architecture — has no
    /// prefix, since there is no cross toolchain in it to name.
    #[test]
    fn a_native_root_has_no_toolchain_prefix() {
        let build = rk1_build();
        let dir = PathBuf::from("/nonexistent");
        let env = stage_env(
            &build,
            &opts(ShellStage::Uboot, &dir, &[], &[]),
            None,
            None,
            None,
        );
        assert!(env.is_empty());
    }

    /// The session's own entries win over the stage's, which is what lets a caller pass
    /// the `TERM` the declared build environment has no reason to contain.
    #[test]
    fn the_callers_environment_is_applied_last() {
        let build = rk1_build();
        let tmp = tempfile::tempdir().unwrap();
        let lock = rk1_lock();
        let env = vec![
            ("TERM".to_string(), "xterm-256color".to_string()),
            ("ARCH".to_string(), "mine".to_string()),
        ];
        let mut o = opts(ShellStage::Kernel, tmp.path(), &[], &[]);
        o.env = &env;
        let resolved = session_env(&build, &lock, &o).unwrap();
        // Applied over the stage's, so the last entry for a key is the caller's — which
        // is the entry `SandboxRun` applies last too.
        assert_eq!(
            resolved.iter().rev().find(|(k, _)| k == "ARCH"),
            Some(&("ARCH".to_string(), "mine".to_string()))
        );
        assert!(resolved.contains(&("TERM".to_string(), "xterm-256color".to_string())));
    }

    /// With no command given, a session runs a shell; with one, it runs exactly that.
    #[test]
    fn the_default_command_is_a_shell() {
        let dir = PathBuf::from("/nonexistent");
        assert_eq!(
            argv(&opts(ShellStage::Kernel, &dir, &[], &[])),
            [DEFAULT_COMMAND]
        );
        let named = vec!["make".to_string(), "olddefconfig".to_string()];
        assert_eq!(argv(&opts(ShellStage::Kernel, &dir, &named, &[])), named);
    }

    /// Every package the session layers that no suite has is in its pool. The libraries the
    /// `avs-decode` feature links are prebuilt packages, so they are there only when the
    /// session is given the build's `extra_debs`.
    #[test]
    fn every_local_package_the_ffmpeg_session_layers_is_in_its_pool() {
        const RECIPE: &str = "turing-rk1/forky+media-accel-rockchip+jellyfin+\
                              jellyfin-v4l2request+vulkan+avs-decode";
        let build = crate::test_support::build_of(RECIPE);
        let lock = crate::test_support::lock_of(RECIPE);
        let trees = rk1_trees(&build);
        let image = build.image.as_ref().unwrap();
        assert!(!image.ffmpeg_libs.is_empty(), "the recipe links a library");

        // One published `.deb` for each userspace package, and the lock's own prebuilt
        // ones for this stage.
        let userspace_debs: Vec<PathBuf> = trees
            .iter()
            .flat_map(|t| &t.debs)
            .map(|deb| PathBuf::from(format!("/out/{deb}_1_arm64.deb")))
            .collect();
        let extra_debs: Vec<PathBuf> = lock
            .extra_debs
            .iter()
            .filter(|d| d.wanted_at(boot2deb_core::model::ExtraDebTarget::Ffmpeg))
            .map(|d| PathBuf::from(d.path.as_ref().or(d.url.as_ref()).unwrap()))
            .collect();
        let dir = PathBuf::from("/nonexistent");
        let mut o = opts(ShellStage::Ffmpeg, &dir, &[], &trees);
        o.userspace_debs = &userspace_debs;
        o.extra_debs = &extra_debs;

        let pool = ffmpeg_pool(&build, &o).unwrap().debs().unwrap();
        let in_pool = |package: &str| {
            pool.iter().any(|deb| {
                let name = deb.file_name().unwrap().to_str().unwrap();
                name.split_once('_').is_some_and(|(p, _)| p == package)
            })
        };
        let layered = layer_packages(&build, &lock, &o).unwrap();
        let local = ffmpeg::linked_userspace(&trees)
            .into_iter()
            .flat_map(|t| &t.links)
            .chain(image.ffmpeg_libs.iter().flat_map(|l| &l.links));
        for package in local {
            assert!(layered.contains(package), "{package} is not layered");
            assert!(in_pool(package), "{package} is not in the pool: {pool:?}");
        }
    }

    /// A session with no built userspace `.deb`s to resolve says which stage to run first
    /// rather than assembling an empty pool.
    #[test]
    fn an_ffmpeg_session_needs_the_userspace_packages_built() {
        let build = rk1_build();
        let dir = PathBuf::from("/nonexistent");
        let trees = rk1_trees(&build);
        let o = opts(ShellStage::Ffmpeg, &dir, &[], &trees);
        assert!(matches!(
            ffmpeg_pool(&build, &o).unwrap().debs(),
            Err(EngineError::ArtifactMissing { .. })
        ));
    }
}
