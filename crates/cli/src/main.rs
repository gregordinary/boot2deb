//! boot2deb CLI — a thin client over the config core and the engine.
//!
//! The subcommands:
//!
//! - The five `list-*` commands, with `resolve` and `doctor`: config inspection and
//!   host preflight.
//! - `support-matrix`: each shipped recipe's support claim, joined to its lock's
//!   pins.
//! - `new-device`: scaffold a new device and recipe from the typed model.
//! - `update`: resolve upstream refs into the lock.
//! - `outdated`: survey, read-only, what has moved upstream since.
//! - `affected`: list the build points a change to the tree affects, and the validated
//!   support claims whose inputs have changed since their image was built.
//! - `verify-patches`, `verify-config`, and `verify-sources`: the patch,
//!   kernel-config, and source-durability gates.
//! - `patch import`: fetch, normalize, and slot a patch into a series.
//! - `build`: drive the compile, rootfs and image pipeline from the lock.
//! - `diff`: compare two build points, offline, from the documents a build already
//!   wrote.
//! - `sbom`: export an image's bill of materials as SPDX or CycloneDX.
//! - `size`: break down what an image's package set weighs, from the published plan.
//! - `why-rebuild`: explain, offline, which compile nodes the next build reuses and
//!   which it rebuilds.
//! - `shell`: open an interactive session in the root a build stage compiles in.
//! - `try`: boot the built image under QEMU and assert the userland works before
//!   flashing.
//! - `clean`: remove a recipe's build scratch.
//!
//! This module is the entry point only. It parses the argument tree
//! ([`crate::args`]), composes the config root, and dispatches to the handler in
//! [`crate::commands`] that implements each subcommand. Every error surfaces here once,
//! as the process's exit code — with one exception, `shell`, whose result is a command's
//! own exit status.

// First, so its macros stand in for the standard ones in every module after it.
#[macro_use]
mod output;

mod args;
mod artifacts;
mod build_report;
mod builder;
mod clock;
mod commands;
mod config;
mod fsutil;
mod inventory;
mod nextstep;
mod prefetch;
mod prompt;
mod published;
mod recipelock;
mod render;
mod sandboxes;
mod sourceflags;
#[cfg(test)]
mod testsupport;
mod timing;
mod workdir;

use args::{Cli, Command, PatchAction};
use boot2deb_core::ConfigRoot;
use clap::{CommandFactory, FromArgMatches};
use config::ensure_config_root;
use render::Verbosity;
use std::process::ExitCode;

fn main() -> ExitCode {
    // Before anything creates a file: the umask is a process attribute, so it is the
    // one build-host setting that affects the image through no environment variable at
    // all. Declared here rather than inherited.
    boot2deb_engine::build::declare_umask();
    let matches = Cli::command().get_matches();
    let name = command_name(&matches);
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    // Every overlay must name an existing directory; a bad `--overlay` fails here
    // rather than silently composing a search path the operator did not intend.
    //
    // Made absolute once, here, so every path joined onto the search path is absolute
    // too: a sandbox binds a config file at its host path, where a relative one names
    // something else, and a message that shows a path can be acted on from anywhere.
    let overlays = cli.overlay.into_iter().map(fsutil::absolutize);
    let root = match ConfigRoot::with_overlays(fsutil::absolutize(cli.root), overlays) {
        Ok(root) => root,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let verbosity = Verbosity::from_flags(cli.quiet, cli.verbose);
    match run(&root, &name, cli.command, cli.json, verbosity) {
        Ok(()) => ExitCode::SUCCESS,
        // `shell` is the one command whose result is a *command's* exit status rather
        // than a verdict of its own, so its status is adopted as the process's and is
        // not announced as an error. A shell that exits 2 because the last thing run in
        // it exited 2 has not failed at anything boot2deb did.
        Err(e) => match e.downcast::<commands::shell::SessionExit>() {
            Ok(session) => ExitCode::from(session.0),
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::FAILURE
            }
        },
    }
}

/// Dispatch one parsed command against the composed config root.
///
/// `name` is the command as typed ([`command_name`]). `json` and `verbosity` reach only the
/// commands whose output they change: `json` the ones with a machine form
/// ([`JSON_COMMANDS`]), `verbosity` the ones that stream build events.
fn run(
    root: &ConfigRoot,
    name: &str,
    command: Command,
    json: bool,
    verbosity: Verbosity,
) -> Result<(), Box<dyn std::error::Error>> {
    // `--json` is global, so clap accepts it everywhere — but it only *means*
    // something where a command has a machine form. A flag that silently does nothing
    // is a trap for the scripted caller it exists for, so an unsupported pairing is an
    // error naming what to parse instead.
    if json && !JSON_COMMANDS.contains(&name) {
        return Err(format!(
            "--json is not supported by `{name}`: it has no machine-readable form. \
             The commands that do are {}.{}",
            JSON_COMMANDS.join(", "),
            json_alternative(name),
        )
        .into());
    }
    // `--root` defaults to `.`, so a run from any other directory has no config tree. One
    // structural check up front says so, where each layer's own "not found" error would
    // not name the cause. `patch import` is exempt because it does not read the config
    // root: it operates on the patches repo, and its recipe hint degrades gracefully.
    // `seed` edits an image it is given. `cli-reference`/`completions`/`man` render the
    // command tree, which is compiled in. A bare `doctor` is *not* exempt — it
    // verifies the vendored trust anchors, so a missing root is a real answer it cannot
    // give rather than a check it can skip.
    if !matches!(
        command,
        Command::Patch { .. }
            | Command::Seed { .. }
            | Command::CliReference { .. }
            | Command::Completions { .. }
            | Command::Man
    ) {
        ensure_config_root(root)?;
    }
    match command {
        Command::ListDevices => commands::list::devices(root, json),
        Command::ListRecipes => commands::list::recipes(root, json),
        Command::ListKernels => commands::list::kernels(root, json),
        Command::ListFeatures => commands::list::features(root, json),
        Command::ListKmods => commands::list::kmods(root, json),
        Command::SupportMatrix { markdown } => commands::support_matrix::run(root, markdown),
        Command::CliReference { markdown } => commands::cli_reference::run(markdown),
        Command::Completions { shell } => commands::shellenv::completions(shell),
        Command::Man => commands::shellenv::man(),
        Command::NewDevice { name, args } => commands::new_device::run(root, &name, args),
        Command::Resolve { target, overrides } => {
            commands::resolve::run(root, &target, overrides.into(), json)
        }
        Command::Doctor {
            target,
            work,
            overrides,
        } => commands::doctor::run(root, target, work.work_dir, overrides.into(), json),
        Command::Update { point, args } => {
            commands::update::run(root, &point.point()?, args, verbosity)
        }
        Command::VerifyPatches { point, args } => {
            commands::verify_patches::run(root, point.point()?, args, json, verbosity)
        }
        Command::VerifyConfig { point, args } => {
            commands::verify_config::run(root, point.point()?, args, json, verbosity)
        }
        Command::VerifyPackages { point, args } => {
            commands::verify_packages::run(root, point.point()?, args, json)
        }
        Command::VerifyImage {
            recipes,
            features,
            dirs,
        } => commands::verify_image::run(root, &recipes, &features, &dirs, json),
        Command::VerifySources { recipes } => commands::verify_sources::run(root, &recipes, json),
        Command::Patch { action } => match action {
            PatchAction::Import { source, args } => commands::patch::import(root, &source, args),
        },
        Command::Build {
            recipes,
            keep_going,
            args,
        } => commands::build::run_many(root, &recipes, args, keep_going, json, verbosity),
        Command::Reproduce {
            recipe,
            from,
            with_caches,
            args,
        } => commands::reproduce::run(root, &recipe, from, with_caches, args, json, verbosity),
        Command::Diff {
            left,
            right,
            sections,
            patches_path,
        } => commands::diff::run(
            root,
            &left,
            &right,
            &sections,
            patches_path.as_deref(),
            json,
        ),
        Command::Sbom {
            target,
            format,
            out,
            features,
            dirs,
        } => commands::sbom::run(root, &target, format, out, &features, &dirs),
        Command::Size {
            target,
            by,
            top,
            features,
            dirs,
        } => commands::size::run(
            root,
            &target,
            by,
            // `--top 0` is "every row", which is what a `0` limit means to a reader;
            // passing it through as a limit of zero would print a header and nothing.
            (top > 0).then_some(top),
            &features,
            &dirs,
            json,
        ),
        Command::Outdated { recipes } => commands::outdated::run(root, &recipes, json),
        Command::Affected { since, claims: _ } => {
            commands::affected::run(root, since.as_deref(), json)
        }
        Command::WhyRebuild { point, args } => {
            commands::why_rebuild::run(root, point.point()?, args, json)
        }
        Command::Shell { point, args } => {
            commands::shell::run(root, point.point()?, args, verbosity)
        }
        Command::Clean { recipe, args } => commands::clean::run(root, recipe.as_deref(), args),
        Command::Press {
            point,
            output,
            args,
        } => commands::press::run(root, point.point()?, output, args, verbosity),
        Command::Seed { image, args } => commands::seed::run(&image, args, verbosity),
        Command::Try { point, args } => {
            commands::try_boot::run(root, point.point()?, args, verbosity)
        }
    }
}

/// The commands with a machine-readable form, as typed.
///
/// The set is deliberately the commands a *script* consumes: the inventories, the
/// resolution, the gates a CI job asserts on, and the build stream. The rest
/// either produce a file (`support-matrix --markdown`, `new-device`) or are read by a
/// person deciding what to do next, and giving those a machine form would be inventing
/// a schema nothing asked for. A command that is not here refuses `--json`.
const JSON_COMMANDS: &[&str] = &[
    "list-devices",
    "list-recipes",
    "list-kernels",
    "list-features",
    "list-kmods",
    "resolve",
    "doctor",
    "verify-patches",
    "verify-config",
    "verify-packages",
    "verify-image",
    "verify-sources",
    "build",
    "reproduce",
    "diff",
    "size",
    "outdated",
    "affected",
    "why-rebuild",
];

/// The subcommand as typed, with the actions of a command that has some: `patch import`.
fn command_name(matches: &clap::ArgMatches) -> String {
    let mut words = Vec::new();
    let mut at = matches;
    while let Some((name, inner)) = at.subcommand() {
        words.push(name);
        at = inner;
    }
    words.join(" ")
}

/// The structured route to the same information, where one exists — so the `--json`
/// rejection redirects instead of merely refusing.
fn json_alternative(name: &str) -> &'static str {
    match name {
        "support-matrix" => " For the matrix as a document, use `support-matrix --markdown`.",
        "cli-reference" => " For the flag reference as a document, use `cli-reference --markdown`.",
        "update" => " The lock `update` writes is the machine-readable result; read that.",
        "sbom" => " `sbom` writes JSON already; select the schema with --format.",
        "clean" => " For what would be removed, use `clean --dry-run`.",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The name in a message is the command as typed, whatever flags are around it, and
    /// every command listed as having a machine form exists.
    #[test]
    fn the_json_commands_are_named_as_they_are_typed() {
        let name = |args: &[&str]| {
            command_name(
                &Cli::command()
                    .try_get_matches_from([&["boot2deb"], args].concat())
                    .unwrap(),
            )
        };
        assert_eq!(name(&["--json", "clean", "b/f", "--dry-run"]), "clean");
        assert_eq!(
            name(&["patch", "import", "x.patch", "--series", "s", "--scope", "kernel"]),
            "patch import"
        );
        let cli = Cli::command();
        for name in JSON_COMMANDS {
            assert!(cli.find_subcommand(name).is_some(), "{name}");
        }
    }
}
