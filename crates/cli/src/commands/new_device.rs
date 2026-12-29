//! `new-device`: scaffold a device (and, by default, its recipe) from the typed model.
//!
//! Interactive on a terminal (menus over the closed axis enums and the SoC/arch-
//! compatible kernels + features), flag-driven when `--non-interactive` or piped.
//! Every derivable value is filled from the layers. The researched ones are left as
//! `# TODO:` suggestions. Writes into the highest-precedence `--overlay` when one is
//! given, so a third party scaffolds into their own tree, and otherwise into the
//! primary root. It then resolve-checks the result and prints the values the author
//! must still verify.

use crate::args::NewDeviceArgs;
use crate::fsutil::write_scaffold_file;
use crate::prompt::{ask_choice, ask_features, ask_value};
use crate::render::advise;
use boot2deb_core::model::{BootMethod, KernelDef, Layout, Overrides, Soc};
use boot2deb_core::scaffold::DeviceScaffold;
use boot2deb_core::size::ImageSize;
use boot2deb_core::{resolve_device, ConfigError, ConfigRoot};

/// Run `new-device <name>`.
pub(crate) fn run(
    root: &ConfigRoot,
    name: &str,
    args: NewDeviceArgs,
) -> Result<(), Box<dyn std::error::Error>> {
    check_name(name)?;
    let scaffold = choose(root, name, &args)?;

    // Write into the highest-precedence search path: the last `--overlay` if any
    // (the third-party's own tree), else the primary root.
    let out_dir = root
        .search_paths()
        .last()
        .expect("a config root always has a primary path")
        .clone();
    let device_path = out_dir.join("devices").join(format!("{name}.toml"));
    write_scaffold_file(&device_path, &scaffold.device_toml(), args.force)?;
    println!("wrote {}", device_path.display());
    // Recipes nest under their device folder; the scaffolded starter's leaf is the
    // suite, so its reference is `<device>/<suite>` (e.g. `my-board/forky`).
    let recipe_ref = format!("{name}/{}", scaffold.suite);
    if let Some(recipe) = scaffold.recipe_toml() {
        let recipe_path = out_dir
            .join("recipes")
            .join(name)
            .join(format!("{}.toml", scaffold.suite));
        write_scaffold_file(&recipe_path, &recipe, args.force)?;
        println!("wrote {}", recipe_path.display());
    }

    // Resolve-check the freshly written device against the same root (which already
    // includes `out_dir` in its search path). The scaffold's placeholder values are
    // structurally valid, so this should pass — proving the layer composition — while
    // the research notes below name what still fails at build time if left as-is.
    //
    // Name the tree it actually resolved against: saying "the config root" for a
    // scaffold that was written into an overlay would credit the wrong tree, and the whole
    // point of the check is that the composition across the two works.
    let wrote_into = if out_dir == root.path() {
        "the config root".to_string()
    } else {
        format!("overlay {}", out_dir.display())
    };
    match resolve_device(root, name, &Overrides::default()) {
        Ok(_) => println!("\nresolves cleanly against {wrote_into}."),
        Err(e) => advise(format!(
            "resolve reported: {e}\n  (fix the flagged values, then re-run `boot2deb resolve {name}`)"
        )),
    }

    let notes = scaffold.research_notes();
    if !notes.is_empty() {
        println!("\nvalues to research before building (each is a best-effort guess):");
        let width = notes.iter().map(|n| n.field.len()).max().unwrap_or(0);
        for n in &notes {
            println!(
                "  {:<width$} = {:?}\n      {}",
                n.field, n.value, n.guidance
            );
        }
    }

    // A distro-package kernel pins no commit, so its first `update` needs no ref; a
    // compiled one does, and omitting it is the error the user would otherwise meet.
    let compiles_kernel = matches!(root.kernel(&scaffold.kernel), Ok(KernelDef::Compiled(_)));
    println!(
        "\n{}",
        next_steps(
            &device_path,
            (out_dir != *root.path()).then_some(out_dir.as_path()),
            (!args.no_recipe).then_some(&recipe_ref),
            compiles_kernel.then_some(scaffold.kernel.as_str()),
        )
    );
    Ok(())
}

/// Refuse a device name that cannot be a slug.
fn check_name(name: &str) -> Result<(), Box<dyn std::error::Error>> {
    // The slug is a file stem, a TOML value, and — because `hostname` defaults to it —
    // the name the image comes up under. The shape rule is the loader's, called here so
    // a name it would refuse fails before anything is written rather than after.
    boot2deb_core::hostname::check(name)
        .map_err(|why| format!("device name '{name}' is invalid: {why}"))?;
    // Generated boards are additionally lowercase and dotless. Neither is required to
    // load — a hand-authored board may use either — but a slug is a file name as well
    // as a host name, and DNS is case-insensitive while a filesystem may not be, so a
    // generator that offered `MyBoard` would be offering two boards that are one host.
    if !name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err(format!(
            "device name '{name}' is invalid — use lowercase letters, digits, and dashes"
        )
        .into());
    }
    Ok(())
}

/// Settle every choice a board makes: from its flag, else at a prompt, else by its default.
///
/// # Errors
///
/// A flag whose value the SoC does not support, a config root with no layer to choose, and
/// a missing `--soc` where there is no terminal to ask at.
fn choose(
    root: &ConfigRoot,
    name: &str,
    args: &NewDeviceArgs,
) -> Result<DeviceScaffold, Box<dyn std::error::Error>> {
    let interactive = !args.non_interactive && std::io::IsTerminal::is_terminal(&std::io::stdin());

    // SoC: the closed enum, narrowed to those that actually have a `socs/<soc>.toml`
    // here (a genuinely new SoC family needs a model.rs edit first — out of scope for
    // scaffolding a board). The SoC fixes arch, dt_dir, and the module list.
    let available_socs: Vec<Soc> = Soc::all()
        .iter()
        .copied()
        .filter(|s| root.soc(*s).is_ok())
        .collect();
    if available_socs.is_empty() {
        return Err(
            "no socs/<soc>.toml found under the config root — nothing to build a device on".into(),
        );
    }
    // The SoC is the identifying choice, so it is required (never silently defaulted)
    // when there is no terminal to prompt at.
    if !interactive && args.soc.is_none() {
        let valid = available_socs
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(
            format!("--soc is required in non-interactive mode (choose one of: {valid})").into(),
        );
    }
    let soc = ask_choice(
        "SoC",
        args.soc.as_deref(),
        &available_socs,
        interactive,
        |s: &Soc| s.as_str().to_string(),
        |s| s.parse(),
    )?;
    let soc_layer = root.soc(soc)?;
    let arch = soc_layer.arch;

    // Boot methods that serve this SoC (their `supported_socs` lists it). The first is
    // the default, so an unfiltered list would give a board a method its silicon cannot
    // boot from.
    let boot_methods = boot_methods_for(root, soc)?;
    if boot_methods.is_empty() {
        return Err(format!(
            "no boot method supports soc '{soc}' — add it to a layer's supported_socs under \
             boot-methods/ first"
        )
        .into());
    }
    let boot_method = ask_choice(
        "boot method",
        args.boot_method.as_deref(),
        &boot_methods,
        interactive,
        |b: &BootMethod| b.as_str().to_string(),
        |s| s.parse(),
    )?;

    // Kernels valid for this SoC (its `supported_socs` lists the SoC).
    let kernels: Vec<String> = root
        .list("kernels")?
        .into_iter()
        .filter(|k| {
            root.kernel(k)
                .map(|kd| kd.supported_socs().contains(&soc))
                .unwrap_or(false)
        })
        .collect();
    if kernels.is_empty() {
        return Err(format!(
            "no kernel definition supports soc '{soc}' — add one under kernels/ first"
        )
        .into());
    }
    let kernel = ask_choice(
        "kernel",
        args.kernel.as_deref(),
        &kernels,
        interactive,
        |k: &String| k.clone(),
        |s| Ok(s.to_string()),
    )?;

    // The base layer's defaults are offered first, and one that is taken is left out of the
    // device file, so the board follows the base layer.
    let base = root.base()?;
    let mut layouts = Layout::all().to_vec();
    layouts.sort_by_key(|l| *l != base.default_layout);
    let layout = ask_choice(
        "layout",
        args.layout.as_deref(),
        &layouts,
        interactive,
        |l: &Layout| l.as_str().to_string(),
        |s| s.parse(),
    )?;
    let base_suite = base.default_suite.as_deref().unwrap_or_default();
    let suite = ask_value("suite", args.suite.clone(), base_suite, interactive);
    // The suite is the recipe's file stem, so it is checked before it becomes a path.
    boot2deb_core::distro::check_suite(&suite)?;
    let hostname = ask_value("hostname", args.hostname.clone(), name, interactive);
    let image_size = args.image_size.clone().map(String::from);
    let image_size: ImageSize = ask_value(
        "image size",
        image_size,
        base.image_size.as_str(),
        interactive,
    )
    .parse()?;
    let description = ask_value(
        "description",
        args.description.clone(),
        &format!("{name} ({soc})"),
        interactive,
    );

    // Features compatible with the resolved SoC/arch (the same gates resolution
    // enforces) and are not in every image for it already, offered for the recipe
    // scaffold.
    let compatible: Vec<String> = root
        .list("features")?
        .into_iter()
        .filter(|f| !soc_layer.features.contains(f))
        .filter(|f| {
            root.feature(f)
                .map(|ft| ft.supports_soc(soc) && ft.supports_arch(arch))
                .unwrap_or(false)
        })
        .collect();
    let features = if !args.features.is_empty() {
        for f in &args.features {
            if !compatible.contains(f) {
                return Err(format!(
                    "feature '{f}' is not one a recipe for soc '{soc}'/arch '{arch}' can select: it is unknown, incompatible, or already in every image for the SoC"
                )
                .into());
            }
        }
        args.features.clone()
    } else if interactive {
        ask_features(&compatible)
    } else {
        Vec::new()
    };

    Ok(DeviceScaffold {
        name: name.to_string(),
        description,
        soc,
        boot_method,
        kernel,
        suite,
        layout: (layout != base.default_layout).then_some(layout),
        hostname,
        image_size: (image_size != base.image_size).then_some(image_size),
        base_suite: base.default_suite,
        dt_dir: soc_layer.dt_dir.clone(),
        soc_rkbin: soc_layer.rkbin.clone(),
        soc_has_tfa: soc_layer.tfa.is_some(),
        features,
        emit_recipe: !args.no_recipe,
    })
}

/// The boot methods in `root` whose layer lists `soc`, in [`BootMethod::all`] order.
///
/// A method with no layer file here is left out. A layer that does not load is an error
/// that gives the file, since leaving it out would hide the fault behind a shorter list.
fn boot_methods_for(root: &ConfigRoot, soc: Soc) -> Result<Vec<BootMethod>, ConfigError> {
    let mut methods = Vec::new();
    for bm in BootMethod::all() {
        match root.boot_method(*bm) {
            Ok(layer) if layer.supported_socs().contains(&soc) => methods.push(*bm),
            Ok(_) | Err(ConfigError::NotFound { .. }) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(methods)
}

/// The closing handoff: the ordered commands that take the scaffold to an image.
///
/// It has to be runnable exactly as printed, which is why it takes more than the
/// recipe reference. Two things that reference does not contain, and both are known
/// here rather than being the user's to rediscover from an error:
///
/// - `overlay` — the `--overlay` without which nothing finds the files just written.
/// - `compiled_kernel` — for a kernel this board compiles, the first `update` has no
///   previous lock to inherit a ref from, so the line shows the `--kernel-ref`
///   placeholder and says what goes in it.
///
/// `recipe` is `None` under `--no-recipe`, where there is nothing to update or build
/// yet and the handoff stops at the edit.
///
/// Pure, so the handoff is unit-testable without scaffolding a tree.
fn next_steps(
    device_path: &std::path::Path,
    overlay: Option<&std::path::Path>,
    recipe: Option<&str>,
    compiled_kernel: Option<&str>,
) -> String {
    let overlay_flag = overlay.map_or(String::new(), |o| format!("--overlay {} ", o.display()));
    let kernel_ref = if compiled_kernel.is_some() {
        " --kernel-ref <tag>"
    } else {
        ""
    };
    let mut s = format!(
        "next steps:\n  1. edit {} and replace the TODO values",
        device_path.display()
    );
    let Some(recipe) = recipe else { return s };
    s.push_str(&format!(
        "\n  2. boot2deb {overlay_flag}update {recipe}{kernel_ref}    # resolve pins into the lock\
         \n  3. boot2deb {overlay_flag}build {recipe}    # build the image"
    ));
    if let Some(kernel) = compiled_kernel {
        s.push_str(&format!(
            "\n\n<tag> is the kernel version to pin (e.g. v7.2) — '{kernel}' compiles from \
             source, so\nthe first update has no previous lock to inherit a ref from. Later \
             updates may omit it."
        ));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testsupport::{repo_root, repo_root_path};
    use boot2deb_core::resolve_recipe;

    /// A `NewDeviceArgs` with every option unset — the non-interactive baseline a test
    /// tweaks per case. `non_interactive` is set so the helpers never touch stdin.
    fn new_device_args() -> NewDeviceArgs {
        NewDeviceArgs {
            description: None,
            soc: None,
            boot_method: None,
            kernel: None,
            suite: None,
            layout: None,
            hostname: None,
            image_size: None,
            features: vec![],
            no_recipe: false,
            force: false,
            non_interactive: true,
        }
    }

    #[test]
    fn the_handoff_is_runnable_exactly_as_printed() {
        let dev = std::path::Path::new("/o/devices/my-board.toml");
        let ovl = std::path::Path::new("/o");

        // The overlay case: without the flag, step 2 cannot find the file step 1 names.
        // A compiled kernel additionally shows the ref its first update cannot inherit.
        let s = next_steps(
            dev,
            Some(ovl),
            Some("my-board/forky"),
            Some("rk3588-mainline"),
        );
        assert!(
            s.contains("boot2deb --overlay /o update my-board/forky --kernel-ref <tag>"),
            "{s}"
        );
        assert!(
            s.contains("boot2deb --overlay /o build my-board/forky"),
            "{s}"
        );
        assert!(s.contains("rk3588-mainline"), "{s}");

        // Scaffolded into the primary root: no flag to pass, and a distro-package
        // kernel pins no commit, so no ref placeholder either.
        let s = next_steps(dev, None, Some("my-board/forky"), None);
        assert!(s.contains("boot2deb update my-board/forky    #"), "{s}");
        assert!(!s.contains("--overlay"), "{s}");
        assert!(!s.contains("--kernel-ref"), "{s}");
        assert!(!s.contains("<tag>"), "{s}");

        // --no-recipe: nothing has been written that could be updated or built, so the
        // handoff stops rather than naming a reference that does not exist.
        let s = next_steps(dev, None, None, Some("rk3588-mainline"));
        assert!(s.contains("1. edit"), "{s}");
        assert!(!s.contains("update"), "{s}");
        assert!(!s.contains("build"), "{s}");
    }

    #[test]
    fn new_device_rejects_a_bad_name() {
        // An invalid name fails before any file is written (no SoC lookup needed).
        let root = repo_root();
        let err = run(&root, "Bad Name", new_device_args())
            .unwrap_err()
            .to_string();
        assert!(err.contains("invalid"), "{err}");
    }

    #[test]
    fn new_device_non_interactive_requires_soc() {
        let root = repo_root();
        let err = run(&root, "some-board", new_device_args())
            .unwrap_err()
            .to_string();
        assert!(err.contains("--soc is required"), "{err}");
    }

    #[test]
    fn new_device_scaffolds_into_an_overlay_and_resolves() {
        // Primary = shipped repo (for the SoC/kernel/feature definitions), overlay =
        // a scratch dir the new files land in — the third-party path.
        let overlay = tempfile::tempdir().unwrap();
        let root =
            ConfigRoot::with_overlays(repo_root_path(), [overlay.path().to_path_buf()]).unwrap();
        let args = NewDeviceArgs {
            soc: Some("rk3588".into()),
            features: vec!["media-accel-rockchip".into()],
            ..new_device_args()
        };
        run(&root, "test-board", args).unwrap();
        // Files land in the overlay, not the primary root.
        assert!(overlay.path().join("devices/test-board.toml").is_file());
        // The starter recipe nests under its device folder, leaf = suite (forky).
        assert!(overlay
            .path()
            .join("recipes/test-board/forky.toml")
            .is_file());
        // The scaffolded recipe resolves against the composed search path, including
        // its selected feature — and the media-accel feature pulls in the SoC sources
        //. (The device alone has no features; they live in the recipe.)
        let build = resolve_recipe(&root, "test-board/forky", &Overrides::default()).unwrap();
        assert_eq!(build.soc, Soc::Rk3588);
        let image = build
            .image
            .as_ref()
            .expect("the generated recipe builds an image");
        assert_eq!(image.features, vec!["media-accel-rockchip"]);
        assert!(!image.userspace.is_empty());
    }

    /// The default boot method is one the SoC boots with, and the device it writes
    /// resolves with no edit.
    #[test]
    fn new_device_defaults_to_a_boot_method_the_soc_supports() {
        for (soc, want) in [
            ("rk3588", BootMethod::RockchipRkbin),
            ("rk3288", BootMethod::Depthcharge),
            ("bcm2835", BootMethod::RpiFirmware),
        ] {
            let overlay = tempfile::tempdir().unwrap();
            let root = ConfigRoot::with_overlays(repo_root_path(), [overlay.path().to_path_buf()])
                .unwrap();
            let args = NewDeviceArgs {
                soc: Some(soc.into()),
                ..new_device_args()
            };
            run(&root, "test-board", args).unwrap();
            let build = resolve_device(&root, "test-board", &Overrides::default())
                .unwrap_or_else(|e| panic!("{soc}: {e}"));
            assert_eq!(build.boot_method, want, "{soc}");
        }
    }

    #[test]
    fn new_device_refuses_a_boot_method_the_soc_cannot_use() {
        let overlay = tempfile::tempdir().unwrap();
        let root =
            ConfigRoot::with_overlays(repo_root_path(), [overlay.path().to_path_buf()]).unwrap();
        let args = NewDeviceArgs {
            soc: Some("bcm2835".into()),
            boot_method: Some("rockchip-rkbin".into()),
            ..new_device_args()
        };
        let err = run(&root, "test-board", args).unwrap_err().to_string();
        assert!(err.contains("choose one of: rpi-firmware"), "{err}");
        assert!(!overlay.path().join("devices").exists());
    }

    /// The suite becomes the recipe's file name, so one that is a path is refused
    /// before either file is written.
    #[test]
    fn new_device_refuses_a_suite_that_is_not_one_name() {
        let overlay = tempfile::tempdir().unwrap();
        let root =
            ConfigRoot::with_overlays(repo_root_path(), [overlay.path().to_path_buf()]).unwrap();
        let args = NewDeviceArgs {
            soc: Some("rk3588".into()),
            suite: Some("../../escaped".into()),
            ..new_device_args()
        };
        let err = run(&root, "test-board", args).unwrap_err().to_string();
        assert!(err.contains("suite"), "{err}");
        assert!(!overlay.path().join("devices").exists());
    }

    #[test]
    fn new_device_refuses_an_incompatible_feature() {
        let overlay = tempfile::tempdir().unwrap();
        let root =
            ConfigRoot::with_overlays(repo_root_path(), [overlay.path().to_path_buf()]).unwrap();
        let args = NewDeviceArgs {
            soc: Some("rk3588".into()),
            features: vec!["no-such-feature".into()],
            ..new_device_args()
        };
        let err = run(&root, "test-board", args).unwrap_err().to_string();
        assert!(
            err.contains("'no-such-feature' is not one a recipe"),
            "{err}"
        );
    }
}
