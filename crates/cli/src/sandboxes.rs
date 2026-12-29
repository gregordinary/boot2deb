//! The provisioned roots a run stands up, and the trust anchor they bootstrap under.
//!
//! `build` compiles in these roots, and `shell` opens a session in one. `verify-config`
//! and `update` run a gate and a restore in the cross root. They must all use the *same
//! trees*. A root's directory is keyed by its role, architecture, suite, mirror list and
//! package set. Every recipe uses the ones under the config root's cache.
//!
//! So a second site that composed the key from the image suite, where this one
//! composes it from the packaging suite, would not fail. It would quietly bootstrap a
//! second tree and open a session in a root the build never used.
//!
//! One route to the three, [`prepare`], is what makes that impossible.
//!
//! The two host-arch roots provision from the build's host distribution
//! ([`ResolvedBuild::host_distro`]). It is the build's own distribution unless that one
//! publishes only the board's architecture, as Raspbian does. For every other build the
//! three roots therefore share one archive.

use crate::args::KeyringArgs;
use crate::config::{base_roots_dir, package_cache};
use crate::workdir::WorkDir;
use boot2deb_core::assets;
use boot2deb_core::distro::ResolvedDistro;
use boot2deb_core::lock::{Lock, SnapshotMode};
use boot2deb_core::model::ResolvedBuild;
use boot2deb_core::ConfigRoot;
use boot2deb_engine::build::BuildEnv;
use boot2deb_engine::sandbox::{
    base_root_name, build_root_uppers, packaging_root_name, BuildSandbox, MovedBase,
    PackagingSandbox, RootlessSandbox, SandboxRole, SandboxSpec,
};
use boot2deb_engine::Archive;
use std::path::{Path, PathBuf};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// The three roots a run can provision, standing by. None is bootstrapped here:
/// constructing one costs nothing, and each provisions its tree the first time a stage
/// uses it.
pub(crate) struct Roots {
    /// The **target-arch** root the userspace and ffmpeg stages compile in — never the
    /// host, even where the architectures match. Those `.deb`s are packaged for the
    /// target suite and `dpkg-shlibdeps` derives each one's runtime `Depends` from the
    /// libraries present at build time, so compiling on the host would stamp the host's
    /// package names and versions into a `.deb` that then does not install on the board.
    ///
    /// `None` for a build that resolves no image suite and so has no suite to bootstrap
    /// one for — a `deliverable = uboot` build, whose stages never ask for it.
    pub(crate) target: Option<Box<dyn BuildSandbox>>,
    /// The **host-arch** root the kernel, u-boot and kmod stages compile in, containing a
    /// cross toolchain that emits the target's objects — so a multi-minute kernel build
    /// runs natively and never passes through `qemu-user`.
    ///
    /// Unconditional: every deliverable compiles something. It reads `packaging_suite`
    /// rather than the image suite, so a bootloader-only build shares that board's tree
    /// with its image builds instead of standing up a second one.
    pub(crate) cross: RootlessSandbox,
    /// The **host-arch** root a staged tree becomes a `.deb` in. Unconditional for the
    /// same reason, and host-arch for a different one: `dpkg-deb` does not care what
    /// architecture the payload targets, so archiving runs natively.
    pub(crate) packaging: PackagingSandbox,
}

/// What the three roots are provisioned from — the values that key their trees, plus
/// where they and their layers are.
///
/// Passed as one value because they are read together and must be the same values at
/// every site: the archive above all, which is in each tree's key precisely because
/// `--snapshot pin` must move the *compiler* and not only the image's userland.
struct RootInputs<'a> {
    /// The config root, whose cache the base roots and the downloaded packages are in.
    root: &'a ConfigRoot,
    /// The build's scratch tree, which the layers over the roots are in.
    work_dir: &'a Path,
    /// The **host's** Debian architecture, which the cross and packaging roots are
    /// provisioned at so their commands run natively.
    host_deb_arch: &'a str,
    /// The build's own archive: every pocket of its suite, at its resolved mirrors. The
    /// target root provisions from it.
    archive: &'a Archive,
    /// The distribution's archive keyring verifying each target bootstrap's `Release`
    /// signature, from [`keyring`].
    keyring: &'a Path,
    /// The archive the cross and packaging roots provision from, from [`host_archive`].
    host_archive: &'a Archive,
    /// The keyring verifying it, from [`host_keyring`].
    host_keyring: &'a Path,
}

/// A build's roots, with the host and archive facts they were constructed from.
pub(crate) struct Prepared {
    /// The host preflight, which allows a build.
    pub(crate) preflight: boot2deb_engine::Preflight,
    /// The host's Debian architecture.
    pub(crate) host_deb_arch: &'static str,
    /// The archive the target root and the image provision from.
    pub(crate) archive: Archive,
    /// The keyring that verifies it.
    pub(crate) keyring: PathBuf,
    /// The archive the host-arch roots provision from ([`host_archive`]).
    pub(crate) host_archive: Archive,
    /// The roots. Nothing is bootstrapped yet.
    pub(crate) roots: Roots,
}

/// Prepare the roots of a build of `build`, whose layers are in `work_dir`: check that the
/// host can build, find the keyrings, and construct the three roots.
///
/// The one route to a root. `build`, `shell`, `update` with a .NET app and
/// `verify-config` all take it, so they all name the same trees for the same inputs.
/// `archive` is from [`archive_for`]. `when_moved` is as [`roots`] describes it.
///
/// # Errors
///
/// A host that cannot build or that Debian has no architecture name for, and a keyring
/// that is missing, is an overlay's, or does not match its fingerprints.
pub(crate) fn prepare(
    root: &ConfigRoot,
    build: &ResolvedBuild,
    work_dir: &WorkDir,
    archive: Archive,
    keyrings: &KeyringArgs,
    when_moved: MovedBase,
) -> Result<Prepared> {
    let preflight = boot2deb_engine::preflight(build.arch);
    // Every root is provisioned and entered with Linux namespaces.
    preflight.ensure_can_build()?;
    let host_deb_arch = host_deb_arch(&preflight)?;
    let host_archive = host_archive(build, &archive)?;
    let keyring = keyring(root, &build.distro, keyrings)?;
    let host_keyring = host_keyring(root, build, &keyring, keyrings.unsafe_overlay_keyring)?;
    let inputs = RootInputs {
        root,
        work_dir,
        host_deb_arch,
        archive: &archive,
        keyring: &keyring,
        host_archive: &host_archive,
        host_keyring: &host_keyring,
    };
    let roots = roots(build, &inputs, when_moved);
    Ok(Prepared {
        preflight,
        host_deb_arch,
        archive,
        keyring,
        host_archive,
        roots,
    })
}

/// The archive a build of `lock` provisions from: `flag` decides the snapshot's part in it
/// (`--snapshot`), else the mode the lock captured, else the live mirror alone.
///
/// `None` for a point with no lock is the live archive.
///
/// # Errors
///
/// A mode that needs a snapshot, for a lock that captured none.
pub(crate) fn archive_for(
    build: &ResolvedBuild,
    lock: Option<&Lock>,
    flag: Option<SnapshotMode>,
) -> Result<Archive> {
    let captured = lock.and_then(|l| l.snapshot.as_ref());
    let mode = flag
        .or(captured.map(|s| s.mode))
        .unwrap_or(SnapshotMode::Off);
    Ok(Archive::resolve(&build.distro, captured, mode)?)
}

/// What one root at `arch` is provisioned from: `distro`'s archive and all its
/// components, verified with `keyring`, into the directories every recipe shares.
fn sandbox_spec(
    root: &ConfigRoot,
    arch: &str,
    archive: &Archive,
    distro: &ResolvedDistro,
    keyring: &Path,
) -> SandboxSpec {
    SandboxSpec {
        bases: base_roots_dir(root),
        packages: package_cache(root),
        arch: arch.to_string(),
        archive: archive.clone(),
        components: distro.components.clone(),
        keyring: keyring.to_path_buf(),
    }
}

/// Construct the three roots for `build`. `when_moved` decides what happens where the
/// archive has moved past a root that another run is using: a build sets up another one,
/// and a session uses the one that is there.
fn roots(build: &ResolvedBuild, inputs: &RootInputs, when_moved: MovedBase) -> Roots {
    // The same directory `doctor`'s overlay check probes, so a build root is established
    // where the host was cleared to establish one.
    let uppers = build_root_uppers(inputs.work_dir);
    // The image's suite and the packaging suite are one suite on every build that has
    // an image, so the one archive serves all three roots.
    let target = build.image.as_ref().map(|_| {
        let spec = sandbox_spec(
            inputs.root,
            build.arch.debian_arch(),
            inputs.archive,
            &build.distro,
            inputs.keyring,
        );
        let sandbox = RootlessSandbox::new(SandboxRole::Target, spec, uppers.clone());
        Box::new(sandbox.when_moved(when_moved)) as Box<dyn BuildSandbox>
    });
    let host = sandbox_spec(
        inputs.root,
        inputs.host_deb_arch,
        inputs.host_archive,
        &build.host_distro,
        inputs.host_keyring,
    );
    let cross = RootlessSandbox::new(cross_role(build), host.clone(), uppers);
    Roots {
        target,
        cross: cross.when_moved(when_moved),
        packaging: PackagingSandbox::new(host).when_moved(when_moved),
    }
}

/// The role of the root that emits `build`'s objects on the host.
fn cross_role(build: &ResolvedBuild) -> SandboxRole {
    SandboxRole::Cross {
        target: build.arch.debian_arch(),
    }
}

/// The names of the base roots that [`roots`] provisions for `build`, which is what
/// `clean --sandbox` keeps. A host with no Debian name has only the target's.
pub(crate) fn root_names(
    build: &ResolvedBuild,
    host_deb_arch: Option<&str>,
    archive: &Archive,
    host_archive: &Archive,
) -> Vec<String> {
    let target = build
        .image
        .as_ref()
        .map(|_| base_root_name(SandboxRole::Target, build.arch.debian_arch(), archive));
    let host = host_deb_arch.into_iter().flat_map(|arch| {
        [
            base_root_name(cross_role(build), arch, host_archive),
            packaging_root_name(arch, host_archive),
        ]
    });
    target.into_iter().chain(host).collect()
}

/// The one host binary that still shapes a compiled byte: the `qemu-user` interpreter
/// that executes the *target-arch* sandbox's compiler.
///
/// It runs on the host's binfmt handler, not inside any root, so it is probed rather
/// than resolved. The compilers themselves are packages of their roots and are identified
/// by the roots' names. The question is about the interpreter and not the toolchain: an
/// arm64 host that builds armhf compiles through a cross gcc and runs the result
/// natively, so its key must not contain a `qemu-arm-static` that nothing executes.
pub(crate) fn host_toolchain(
    build: &ResolvedBuild,
    preflight: &boot2deb_engine::Preflight,
) -> boot2deb_engine::toolchain::HostToolchain {
    boot2deb_engine::toolchain::HostToolchain::probe(
        preflight.interpreter.then(|| build.arch.debian_arch()),
    )
}

/// The [`BuildEnv`] of a build in the roots [`roots`] constructs: what compiles and
/// archives each node, as the output signatures fold it.
///
/// `build` compiles under it, and `why-rebuild` and `clean --artifacts` predict from it.
/// One constructor is what makes the key a build stores under the key a prediction asks
/// for. Each identity is derived by the function that names its root, from the archive
/// that root provisions from, so a key and a tree cannot disagree:
///
/// - The cross and packaging roots are host-arch and provision from `host_archive`
///   ([`host_archive`]).
/// - The target root provisions from `archive`, the build's own.
///
/// `host_deb_arch` is `None` on a host with no Debian name. A build refuses such a host,
/// and a prediction then has no identity for the two host-arch roots.
pub(crate) fn build_env(
    build: &ResolvedBuild,
    host_deb_arch: Option<&str>,
    archive: &Archive,
    host_archive: &Archive,
    toolchain: &boot2deb_engine::toolchain::HostToolchain,
    jobs: Option<usize>,
) -> BuildEnv {
    let target = build.arch.debian_arch();
    BuildEnv {
        toolchain_id: host_deb_arch
            .map(|arch| boot2deb_engine::build::cross_identity(arch, target, host_archive))
            .unwrap_or_default(),
        // Empty where the build resolves no suite and so stands up no such root. The
        // nodes that read this never run on such a build.
        sandbox_id: build.image.as_ref().map_or_else(String::new, |_| {
            boot2deb_engine::build::sandbox_identity(target, archive, toolchain)
        }),
        packaging_id: host_deb_arch
            .map(|arch| boot2deb_engine::build::packaging_identity(arch, host_archive))
            .unwrap_or_default(),
        // A cross root that emits another architecture's objects needs the prefix. One
        // that is the target's architecture has a native compiler and no prefix.
        cross_compile: (host_deb_arch != Some(target)).then(|| build.cross_compile.clone()),
        jobs,
        source_cache: None,
    }
}

/// The archive keyring every bootstrap verifies its `Release` signatures against: the
/// explicit `--keyring`, else the one `distro`'s layer sets under `blobs/keyrings/`.
///
/// A vendored keyring is also checked against its fingerprint manifest. It decides whose
/// signatures a bootstrap accepts, and as a binary blob it is the one vendored file a
/// reviewer cannot read. An explicit `--keyring` is the operator's own anchor, chosen
/// deliberately, and is used as given.
///
/// A distro layer naming a keyring the tree does not contain is an error rather than a
/// fallback. No other anchor would verify that distribution's archive.
///
/// `--unsafe-overlay-keyring` allows an overlay to supply it; without that the anchor is
/// resolved from the primary root only, since an overlay copy would be a fail-closed swap.
pub(crate) fn keyring(
    root: &ConfigRoot,
    distro: &ResolvedDistro,
    args: &KeyringArgs,
) -> Result<PathBuf> {
    match &args.keyring {
        Some(explicit) => Ok(explicit.clone()),
        None => vendored_keyring(root, distro, args.unsafe_overlay_keyring),
    }
}

/// The keyring `distro`'s layer sets, checked against its fingerprint manifest.
fn vendored_keyring(
    root: &ConfigRoot,
    distro: &ResolvedDistro,
    unsafe_overlay: bool,
) -> Result<PathBuf> {
    let vendored =
        assets::archive_keyring(root, &distro.keyring, unsafe_overlay)?.ok_or_else(|| {
            format!(
                "distro '{}' names the archive keyring {}/{}, which the config tree does not \
             contain",
                distro.name,
                assets::KEYRING_DIR,
                distro.keyring
            )
        })?;
    boot2deb_engine::keyring::verify(&vendored)?;
    Ok(vendored)
}

/// The archive the host-arch roots provision from: `archive`, the build's own, when the
/// build's distribution is its own host distribution
/// ([`ResolvedBuild::host_distro`]), and otherwise the host distribution's live archive.
///
/// A snapshot the lock captured is of the build's distribution, so it does not reach a
/// host distribution's archive: those roots then provision from its live mirror.
pub(crate) fn host_archive(build: &ResolvedBuild, archive: &Archive) -> Result<Archive> {
    if build.host_distro == build.distro {
        return Ok(archive.clone());
    }
    Ok(Archive::resolve(
        &build.host_distro,
        None,
        SnapshotMode::Off,
    )?)
}

/// The keyring verifying [`host_archive`]'s: `keyring`, the build's own, when the
/// build's distribution is its own host distribution, and otherwise the host
/// distribution's vendored keyring, checked against its fingerprint manifest
/// ([`vendored_keyring`]). An explicit `--keyring` anchors the build's own archive alone.
fn host_keyring(
    root: &ConfigRoot,
    build: &ResolvedBuild,
    keyring: &Path,
    unsafe_overlay: bool,
) -> Result<PathBuf> {
    if build.host_distro == build.distro {
        return Ok(keyring.to_path_buf());
    }
    vendored_keyring(root, &build.host_distro, unsafe_overlay)
}

/// The host's Debian architecture, or a refusal naming why a build needs one.
///
/// Every root that is not the target's is provisioned for the host's architecture so
/// its commands run natively. A host this cannot name has no architecture to provision
/// one at, and every deliverable both compiles and packages — so the answer is owed up
/// front rather than at the first stage that needs a root.
fn host_deb_arch(preflight: &boot2deb_engine::Preflight) -> Result<&'static str> {
    preflight.host.debian_arch().ok_or_else(|| {
        format!(
            "cannot name a Debian architecture for this host ({}) — boot2deb \
             provisions host-arch roots to compile and archive in, and has no name \
             to provision one under",
            preflight.host.arch
        )
        .into()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use boot2deb_core::{resolve_recipe, Overrides};

    /// The keys contain the names of the roots the build compiles and archives in. A
    /// distribution that publishes only the board's architecture takes its host-arch
    /// roots from another one, so that is where the two diverge if either side reads the
    /// wrong archive.
    #[test]
    fn the_identities_are_the_roots_a_build_provisions() {
        let root = crate::testsupport::repo_root();
        for (recipe, own_host_distro) in [
            ("raspberrypi-zero-w/forky", false),
            ("turing-rk1/forky", true),
        ] {
            let build = resolve_recipe(&root, recipe, &Overrides::default()).unwrap();
            assert_eq!(build.host_distro == build.distro, own_host_distro);
            let archive = Archive::resolve(&build.distro, None, SnapshotMode::Off).unwrap();
            let host_archive = host_archive(&build, &archive).unwrap();
            let env = build_env(
                &build,
                Some("amd64"),
                &archive,
                &host_archive,
                &boot2deb_engine::toolchain::HostToolchain::probe(None),
                None,
            );

            let [sandbox, cross, packaging] =
                root_names(&build, Some("amd64"), &archive, &host_archive)
                    .try_into()
                    .unwrap();
            assert_eq!(env.toolchain_id, cross);
            assert_eq!(env.packaging_id, packaging);
            assert!(env.sandbox_id.starts_with(&sandbox), "{}", env.sandbox_id);
            // The build's own archive gives the host-arch roots another name, so a key
            // written from it would not match.
            let from_own = base_root_name(cross_role(&build), "amd64", &archive);
            assert_eq!(env.toolchain_id == from_own, own_host_distro);
        }
    }
}
