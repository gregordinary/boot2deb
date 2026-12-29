//! `verify-config`: the kernel-config gate.
//!
//! Generates the kernel `.config` (base defconfig + fragments via `merge_config.sh`)
//! on a patched kernel tree and, with a reference config, checks byte-identical
//! `CONFIG_*` parity against it. The tree is an explicit `--kernel-path` (assumed
//! already at the locked ref with the series applied) or the locked kernel
//! auto-fetched and patched for the caller, so the gate works on a fresh clone.
//!
//! The fragments are read as they are in the config tree. An edited one makes the lock
//! stale, and the gate then warns and continues ([`Staleness::Warn`]). It is what judges
//! the edit, before `update` moves the lock to it.

use crate::args::{ConfigArgs, PatchesSourceArgs};
use crate::config::{fetch_verify_tree, resolve_patches_source, PinnedBuild, Staleness};
use crate::render::{
    print_event_at, print_event_beside_json, print_json, verdict, warn, Verbosity,
};
use crate::sandboxes;
use crate::workdir::WorkDir;
use boot2deb_core::assets;
use boot2deb_core::lock::KernelPin;
use boot2deb_core::model::{Overrides, ResolvedCompiledKernel};
use boot2deb_core::pins::PinKind;
use boot2deb_core::series::Scope;
use boot2deb_core::{BuildPoint, ConfigRoot, SeriesSet};
use boot2deb_engine::event::{Event, Step};
use boot2deb_engine::git::PinnedTree;
use boot2deb_engine::sandbox::MovedBase;
use boot2deb_engine::srcfetch::CachedTree;
use boot2deb_engine::{kconfig, pins, EventSink};
use serde_json::json;
use std::path::{Path, PathBuf};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Run `verify-config <recipe>`.
///
/// Under `--json` the *verdict* is one document and the only thing on stdout. The config
/// `make` runs still stream as they do for a build, on stderr, because a wedged
/// `olddefconfig` is something a CI log has to show.
pub(crate) fn run(
    root: &ConfigRoot,
    point: BuildPoint,
    args: ConfigArgs,
    json_out: bool,
    verbosity: Verbosity,
) -> Result<()> {
    let pinned = PinnedBuild::load(root, point, &Overrides::default(), Staleness::Warn)?;
    let (build, recipe) = (&pinned.build, pinned.reference.as_str());
    // There is a kernel config to verify only where a kernel is configured. A distro
    // kernel arrives pre-built from the mirror: Debian defines its `.config`, so there
    // are no fragments to merge and nothing this gate could compare.
    let kernel = build
        .image
        .as_ref()
        .and_then(|i| i.kernel.compiled())
        .ok_or_else(|| {
            format!(
                "recipe '{recipe}' uses kernel '{}', a distro package built by Debian — its \
                 kernel config is not ours to generate, so there is nothing to verify",
                build
                    .image
                    .as_ref()
                    .map(|i| i.kernel.id())
                    .unwrap_or("(none)")
            )
        })?;
    // Fragment names resolve to fragments/<name>.config along the config search
    // path (overlay-aware), erroring if any is missing.
    let fragments = assets::fragment_paths(root, build)?;
    let sink = move |e: Event| {
        if json_out {
            print_event_beside_json(verbosity, &e)
        } else {
            print_event_at(verbosity, &e)
        }
    };

    // Under the config root's cache, for the reason [`kconfig_cache`] gives. The
    // slash-free recipe identity (device included) keeps two boards' verifies from
    // colliding on one dir.
    //
    // [`kconfig_cache`]: crate::config::kconfig_cache
    let work_dir = WorkDir::at(
        args.work_dir
            .unwrap_or_else(|| crate::config::kconfig_cache(root).join(recipe.replace('/', "-"))),
    );
    // The root kbuild runs in is the one a build compiles in: the same role, host arch and
    // archive, so `cc-option` probes get their result from the compiler the build uses.
    // A gate that generated its config with a different toolchain is not a gate.
    let archive = sandboxes::archive_for(build, Some(&pinned.lock), args.snapshot.snapshot)?;
    let prepared = sandboxes::prepare(
        root,
        build,
        &work_dir,
        archive,
        &args.keyring,
        MovedBase::SetUp,
    )?;
    let cross = (prepared.host_deb_arch != build.arch.debian_arch())
        .then_some(build.cross_compile.as_str());

    // Resolve the kernel tree to configure. An explicit `--kernel-path` is used as-is
    // (assumed at the locked ref with the patch series applied). Otherwise the locked
    // kernel is auto-fetched clean and its kernel series applied for us — the config
    // gate then runs out-of-tree, and `cached` returns the shared cache tree to a
    // clean base afterwards so `verify-patches` can reuse it. It also has the tree's
    // lock, so it is kept until then: the gate reads the patched tree throughout, and
    // another gate on the same kernel would reset it.
    let (tree, cached): (PathBuf, Option<(CachedTree, String)>) = match args.kernel_path {
        Some(p) => (p, None),
        None => {
            let pin = pinned.lock.kernel.as_ref().ok_or_else(|| {
                format!("the lock for '{recipe}' pins no kernel — re-run `boot2deb update`")
            })?;
            let tree = patched_kernel(
                root,
                &pinned,
                (kernel, pin),
                args.kernel_src.kernel_src,
                &args.patches,
                &sink,
            )?;
            (tree.path().to_path_buf(), Some((tree, pin.commit.clone())))
        }
    };

    std::fs::create_dir_all(&*work_dir)
        .map_err(|e| format!("failed to create {}: {e}", work_dir.display()))?;
    // Two gates of one recipe write the same generated configs.
    let _work = crate::workdir::lock_scratch(&work_dir, false)?;

    // The tree, plus each fragment: `merge_config.sh` opens the fragments from inside
    // the root by path. The work dir too: the `O=` out-of-tree builds write into it, and a
    // path the cage cannot see is a path `make` reports as missing.
    let mut binds = vec![tree.clone(), work_dir.to_path_buf()];
    binds.extend(fragments.iter().cloned());
    let gate_step = Step::start(&sink, "config-root");
    let config_root = boot2deb_engine::build::stage_root(
        &prepared.roots.cross,
        &boot2deb_engine::sandbox::BuildRootSpec {
            packages: boot2deb_engine::build::kernel::BUILD_DEPS,
            pool: None,
            stage: "verify-config",
        },
        &binds,
        &gate_step,
    )?;
    gate_step.finish();

    let inputs = kconfig::ConfigInputs {
        tree: &tree,
        arch: &build.kernel_arch,
        cross_compile: cross,
        base_defconfig: &kernel.base_defconfig,
        fragments: &fragments,
        cr: &config_root,
    };

    let step = Step::start(&sink, "verify-config");
    let verdict = match args.reference_config.as_deref() {
        Some(reference) => check_parity(&inputs, reference, &work_dir, recipe, json_out, &step),
        None => check_merge(&inputs, &work_dir, recipe, json_out, &step),
    };
    if verdict.is_ok() {
        step.finish();
    }
    // Restore the shared cache tree to a clean base regardless of the gate's outcome,
    // so a later verify-patches reuse (and this command's own next run) sees the pin.
    if let Some((tree, base)) = &cached {
        let _ = boot2deb_engine::srcfetch::restore_tree(tree.path(), base);
    }
    verdict
}

/// The locked kernel from the shared cache, with every patch series its lock names applied
/// as a build applies them. The caller has the tree to itself while it keeps the value, and
/// returns it to its clean base after use.
fn patched_kernel(
    root: &ConfigRoot,
    pinned: &PinnedBuild,
    (kernel, kernel_pin): (&ResolvedCompiledKernel, &KernelPin),
    kernel_src: Option<String>,
    patches: &PatchesSourceArgs,
    sink: &dyn EventSink,
) -> Result<CachedTree> {
    // A kernel with no patch series reads no `patches` checkout: the config
    // gate then runs against the pristine locked tree.
    let series = match pinned
        .lock
        .patches
        .as_ref()
        .zip(kernel_pin.patches.as_ref())
    {
        Some((pin, applied)) => {
            let (patches_root, _dev) = resolve_patches_source(
                patches.patches_path.as_deref(),
                patches.patches_url.as_deref(),
                pin,
                root,
                sink,
            )?;
            // The `.config` this gate judges is generated from the series as the
            // checkout has it, so a drifted checkout means the verdict is about
            // a kernel other than the locked one. Warn rather than refuse: the
            // point of reading the working tree is co-development.
            let drift = pins::patches_drift(patches_root.path(), &pinned.lock, &[PinKind::Kernel])?;
            if let Some(drift) = drift {
                warn(format!(
                    "{drift} — configuring against the working tree's series, not the pinned one"
                ));
            }
            // Composed before the fetch, so a series that does not cover the locked
            // kernel fails fast. The gate then configures against exactly the patches a
            // build of this kernel applies.
            let set = SeriesSet::load(patches_root.path(), &applied.series)?;
            let series: Vec<String> = set
                .compose(Scope::Kernel, &kernel_pin.reference)?
                .into_iter()
                .map(str::to_string)
                .collect();
            Some((patches_root, series))
        }
        None => None,
    };
    // `--kernel-src` overrides the configured upstream for the fetch (a local
    // ../linux is near-instant); the tree is still checked out at the locked
    // commit.
    let url = match kernel_src {
        Some(s) => s,
        None => pins::kernel_source_url(&kernel.source)?,
    };
    let source = PinnedTree {
        what: "kernel",
        url: &url,
        reference: &kernel_pin.reference,
        commit: &kernel_pin.commit,
    };
    let tree = fetch_verify_tree(&source, root, sink)?;
    if let Some((patches_root, series)) = series {
        let target = format!("{} @ {}", kernel_pin.id, kernel_pin.reference);
        let step = Step::start(sink, "apply-patches");
        let kernel_series: Vec<&str> = series.iter().map(String::as_str).collect();
        let n = boot2deb_engine::srcfetch::apply_kernel_series(
            tree.path(),
            &kernel_pin.commit,
            patches_root.path(),
            &kernel_series,
            &target,
        )?;
        step.log(format!("applied {n} kernel patch(es) for the config gate"));
        step.finish();
    }
    Ok(tree)
}

/// Generate the `.config` and compare its every `CONFIG_*` symbol with `reference`. The
/// config `make` runs stream like any build stage, so a long or wedged run is visible.
///
/// A fragment symbol that the result does not have is only a warning here: the reference
/// decides, and it may agree.
fn check_parity(
    inputs: &kconfig::ConfigInputs,
    reference: &Path,
    work_dir: &Path,
    recipe: &str,
    json_out: bool,
    step: &Step,
) -> Result<()> {
    let report = kconfig::check_parity(inputs, reference, work_dir, step)?;
    if json_out {
        print_json(&json!({
            "recipe": recipe,
            "mode": "parity",
            "reference": reference.display().to_string(),
            "generated_symbols": report.generated_symbols,
            "reference_symbols": report.reference_symbols,
            "unmet": report.unmet,
            "differences": report.differences.iter().map(|d| json!({
                "symbol": d.symbol,
                // Rendered through Display: a kconfig value is the
                // verbatim text after the `=`, and "not set" is a value.
                "generated": d.left.to_string(), "reference": d.right.to_string(),
            })).collect::<Vec<_>>(),
            "result": verdict(report.is_match()),
        }))?;
    } else {
        for sym in &report.unmet {
            warn(format!("fragment symbol not in final .config: {sym}"));
        }
        if report.is_match() {
            println!(
                "verify-config {recipe}: CONFIG_* parity OK ({} symbols) vs {}",
                report.reference_symbols,
                reference.display()
            );
        } else {
            eprintln!(
                "verify-config {recipe}: {} CONFIG_* difference(s) vs {} (generated {} / reference {}):",
                report.differences.len(),
                reference.display(),
                report.generated_symbols,
                report.reference_symbols
            );
            for d in &report.differences {
                eprintln!("  {}: generated={} reference={}", d.symbol, d.left, d.right);
            }
        }
    }
    if report.is_match() {
        Ok(())
    } else {
        Err("kernel config parity check failed".into())
    }
}

/// Generate the `.config` and check that it has every symbol the fragments set, as they
/// set it.
fn check_merge(
    inputs: &kconfig::ConfigInputs,
    work_dir: &Path,
    recipe: &str,
    json_out: bool,
    step: &Step,
) -> Result<()> {
    let generated = kconfig::generate(inputs, &work_dir.join("gen"), step)?;
    let clean = generated.unmet.is_empty();
    if json_out {
        print_json(&json!({
            "recipe": recipe,
            "mode": "merge",
            "generated_symbols": generated.config.len(),
            "unmet": generated.unmet,
            "result": verdict(clean),
        }))?;
    } else if clean {
        println!(
            "verify-config {recipe}: clean merge ({} symbols); no reference config given",
            generated.config.len()
        );
    } else {
        eprintln!(
            "verify-config {recipe}: {} fragment symbol(s) not in final .config:",
            generated.unmet.len()
        );
        for sym in &generated.unmet {
            eprintln!("  {sym}");
        }
    }
    if clean {
        Ok(())
    } else {
        Err("kernel config merge left symbols unmet".into())
    }
}
