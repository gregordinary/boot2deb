//! `shell`: open an interactive session in the root a build stage compiles in.
//!
//! A thin client over [`boot2deb_engine::shell`], like every other command here. What
//! it handles is the part that is config:
//!
//! - Which build point's roots these are.
//! - Which of them the requested stage has.
//! - What outside the work dir the session sees.
//! - The one host value the sandbox environment deliberately does not contain, `TERM`.
//!
//! The roots come from [`crate::sandboxes`], the same construction `build` uses. A
//! session therefore enters the tree a build made, rather than a second one keyed
//! slightly differently.

use crate::args::ShellArgs;
use crate::artifacts::published_packages;
use crate::config::{PinnedBuild, Staleness};
use crate::render::{print_event_at, warn, Verbosity};
use crate::sandboxes;
use crate::sourceflags::stage_absent;
use crate::workdir::{open_session, WorkDir};
use boot2deb_core::assets::BuildAssets;
use boot2deb_core::inventory::Stage;
use boot2deb_core::model::{ExtraDebTarget, Overrides, ResolvedBuild};
use boot2deb_core::{BuildPoint, ConfigRoot};
use boot2deb_engine::build::{node, NodeKind};
use boot2deb_engine::event::Event;
use boot2deb_engine::sandbox::MovedBase;
use boot2deb_engine::shell::{ShellOptions, ShellRoots, ShellStage};
use std::path::PathBuf;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// A session that ended non-zero, passed out of `main` as the process's own status.
///
/// `shell` is the one command whose result is a *command's* exit status rather than a
/// verdict of its own, and a script that wraps it reads that status. Passed as an
/// error so it travels the ordinary `Result` path, and recognized in
/// [`main`](crate::main) so it does not print as one: a shell exiting non-zero is what
/// the last command in it did, not a boot2deb failure.
#[derive(Debug)]
pub(crate) struct SessionExit(pub(crate) u8);

impl std::fmt::Display for SessionExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the shell exited with status {}", self.0)
    }
}

impl std::error::Error for SessionExit {}

/// Run `shell <recipe> --stage <stage> [-- command...]`.
pub(crate) fn run(
    root: &ConfigRoot,
    point: BuildPoint,
    args: ShellArgs,
    verbosity: Verbosity,
) -> Result<()> {
    // A session stamps nothing, so a builder that predates the checkout is worth saying
    // and not worth refusing over — unlike a build, which would write that commit into
    // an image's provenance.
    if let Some(line) = crate::builder::freshness(root).note() {
        warn(line);
    }

    // The session is in the root and the trees of the lock's build, so a lock no build
    // accepts has neither.
    let pinned = PinnedBuild::load(root, point, &Overrides::default(), Staleness::Enforce)?;
    let resolved = &pinned.build;
    let stage = ShellStage::from(args.stage);
    ensure_build_has(resolved, stage, &pinned.reference)?;

    let archive = sandboxes::archive_for(resolved, Some(&pinned.lock), args.snapshot.snapshot)?;
    let work_dir = WorkDir::of(root, &pinned.reference, args.dirs.work.work_dir);
    // The session's working directory and its bind, so it exists and is stamped before
    // anything enters it — a session opened before this recipe's first build is a valid
    // thing to want, and it starts in an empty work dir rather than failing. The session
    // keeps `clean` out, and nothing else: it can run beside a build of the same recipe.
    let _session = open_session(&work_dir)?;
    let out_dir = work_dir.out_dir(args.dirs.out_dir);

    // A session opened beside a build looks at what that build compiles in, also when the
    // archive has moved since it started.
    let prepared = sandboxes::prepare(
        root,
        resolved,
        &work_dir,
        archive,
        &args.keyring,
        MovedBase::UseRunning,
    )?;

    // What lives outside the work dir and a compile in this root still reads by absolute
    // path: the kernel's config fragments and the board's own device-tree sources, both
    // in the config root. Bound exactly as the kernel stage binds them — see
    // `ShellOptions::binds`.
    let assets = BuildAssets::resolve(root, resolved)?;
    let mut binds = assets.fragments;
    binds.extend(assets.device_dts);

    // The one host value the declared sandbox environment has no reason to contain: a
    // build has no terminal to describe, and a session does. Passed here rather than in
    // the shared profile, so the environment a compile runs in — and that the image's
    // provenance records — does not move.
    let env: Vec<(String, String)> = std::env::var("TERM")
        .ok()
        .filter(|term| !term.is_empty())
        .map(|term| vec![("TERM".to_string(), term)])
        .into_iter()
        .flatten()
        .collect();

    // The same narrowing `build` applies, so a session enters the root that build
    // compiled in rather than one that resembles it.
    let userspace = pinned.userspace(&args.userspace.userspace)?;
    // An ffmpeg session's layer resolves the userspace packages the ffmpeg stage
    // compiles against, so it takes the same set: the ones the userspace stage
    // published for this lock, each checked against its recorded digest.
    let userspace_debs: Vec<PathBuf> = if stage == ShellStage::Ffmpeg {
        published_packages(
            &out_dir,
            &pinned.stem,
            &pinned.reference,
            &pinned.lock_sha256,
            &[Stage::Userspace],
        )?
        .into_iter()
        .map(|p| p.path)
        .collect()
    } else {
        Vec::new()
    };
    let sink = move |e: Event| print_event_at(verbosity, &e);
    // The prebuilt libraries the build adds to the same pool.
    let extra_debs: Vec<PathBuf> = if stage == ShellStage::Ffmpeg {
        super::build::materialize_extra_debs(&pinned.lock, root, ExtraDebTarget::Ffmpeg, &sink)?
            .into_iter()
            .map(|deb| deb.path)
            .collect()
    } else {
        Vec::new()
    };
    let code = boot2deb_engine::shell::open(
        resolved,
        &pinned.lock,
        &ShellOptions {
            stage,
            work_dir: &work_dir,
            userspace_debs: &userspace_debs,
            extra_debs: &extra_debs,
            binds: &binds,
            argv: &args.command,
            env: &env,
            userspace: &userspace,
            // The cross root emits the target's objects → the compile is passed a
            // prefix; it *is* the target's architecture → there is none to pass. The
            // same decision `build` makes, made the same way.
            cross_compile: (prepared.host_deb_arch != resolved.arch.debian_arch())
                .then_some(resolved.cross_compile.as_str()),
        },
        &ShellRoots {
            target: prepared.roots.target.as_deref(),
            cross: &prepared.roots.cross,
            packaging: &prepared.roots.packaging,
        },
        &sink,
    )?;

    if code == 0 {
        Ok(())
    } else {
        Err(Box::new(SessionExit(code)))
    }
}

/// Refuse a stage this build does not have, with the reason `build` gives for the same
/// `--stage`. A session in a root whose stage never runs would provision a tree to look at
/// nothing.
///
/// The packaging root is not checked: every build makes a package.
fn ensure_build_has(build: &ResolvedBuild, stage: ShellStage, recipe: &str) -> Result<()> {
    let kind = match stage {
        ShellStage::Kernel => NodeKind::Kernel,
        ShellStage::Uboot => NodeKind::Uboot,
        ShellStage::Tfa => NodeKind::Tfa,
        ShellStage::Kmod => NodeKind::Kmod,
        ShellStage::Userspace => NodeKind::Userspace,
        ShellStage::Ffmpeg => NodeKind::Ffmpeg,
        ShellStage::Packaging => return Ok(()),
    };
    match node(build, kind).why_absent {
        None => Ok(()),
        Some(why) => Err(format!(
            "{}. A session enters the root a stage compiles in, so there is none to enter.",
            stage_absent(recipe, kind.as_str(), why)
        )
        .into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::ShellStageArg;
    use crate::testsupport::repo_root;
    use boot2deb_core::resolve_recipe;

    fn resolved(recipe: &str) -> ResolvedBuild {
        resolve_recipe(&repo_root(), recipe, &Overrides::default()).unwrap()
    }

    /// A session is refused for a stage the recipe has no root for, and the refusal
    /// names why rather than reporting a tree that could not be found. Asserted against
    /// two shipped recipes that differ in exactly this: the base RK1 recipe compiles no
    /// media-accel stack, the media-accel one does.
    #[test]
    fn a_stage_this_recipe_does_not_have_is_refused_with_the_reason() {
        let base = resolved("turing-rk1/forky");
        let media = resolved("turing-rk1/media-accel-forky");

        let refused = ensure_build_has(&base, ShellStage::Ffmpeg, "turing-rk1/forky")
            .expect_err("a base recipe compiles no ffmpeg");
        assert!(
            refused.to_string().contains("media-accel"),
            "the refusal names why: {refused}"
        );
        assert!(ensure_build_has(&base, ShellStage::Userspace, "r").is_err());
        assert!(ensure_build_has(&media, ShellStage::Userspace, "r").is_ok());
        assert!(ensure_build_has(&media, ShellStage::Ffmpeg, "r").is_ok());

        // Both compile a kernel and a bootloader, and every deliverable packages
        // something — so those roots are enterable on either.
        for build in [&base, &media] {
            assert!(ensure_build_has(build, ShellStage::Kernel, "r").is_ok());
            assert!(ensure_build_has(build, ShellStage::Uboot, "r").is_ok());
            assert!(ensure_build_has(build, ShellStage::Packaging, "r").is_ok());
        }
        // Neither declares an out-of-tree module, so neither has a kmod root.
        assert!(ensure_build_has(&base, ShellStage::Kmod, "r").is_err());
        // Both pack the rkbin BL31, so neither has a TF-A root, until `--bl31 tfa`
        // selects the provider that compiles one.
        assert!(ensure_build_has(&base, ShellStage::Tfa, "r").is_err());
        let tfa = resolve_recipe(
            &repo_root(),
            "turing-rk1/forky",
            &Overrides {
                bl31: Some(boot2deb_core::model::Bl31Provider::Tfa),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(ensure_build_has(&tfa, ShellStage::Tfa, "r").is_ok());
    }

    /// Every value of the flag is a distinct engine stage, so no two `--stage`
    /// choices share one root by a mapping slip.
    #[test]
    fn every_stage_flag_names_a_distinct_root() {
        let stages = [
            ShellStageArg::Kernel,
            ShellStageArg::Uboot,
            ShellStageArg::Tfa,
            ShellStageArg::Kmod,
            ShellStageArg::Userspace,
            ShellStageArg::Ffmpeg,
            ShellStageArg::Packaging,
        ];
        let mut named: Vec<&str> = stages
            .iter()
            .map(|s| ShellStage::from(*s).as_str())
            .collect();
        named.sort_unstable();
        named.dedup();
        assert_eq!(named.len(), stages.len());
    }
}
