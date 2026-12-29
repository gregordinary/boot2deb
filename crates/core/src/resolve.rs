//! Axis resolution: a device (+ optional recipe + CLI overrides) collapses to a
//! fully-validated [`ResolvedBuild`]. Deterministic, no I/O beyond reading the
//! config layers through [`ConfigRoot`].

use crate::error::ConfigError;
use crate::expect::{ExpectScope, ExpectationGroup};
use crate::loader::ConfigRoot;
use crate::model::*;

/// Resolve a device directly (device defaults, then `overrides`).
pub fn resolve_device(
    root: &ConfigRoot,
    device_name: &str,
    overrides: &Overrides,
) -> Result<ResolvedBuild, ConfigError> {
    let (device, device_lineage) = root.device_with_lineage(device_name)?;
    let soc = root.soc(device.soc)?;
    let arch = root.arch(soc.arch)?;
    // Taken before the layers are consumed by the moves below, since both
    // construction sites need them and neither runs before the other.
    let (soc_caveats, device_caveats) = (soc.caveats.clone(), device.caveats.clone());
    // Same reason: the expectation gather runs after the kernel and boot layers
    // have been resolved, by which point the hardware layers are partially moved.
    let (soc_expect, device_expect) = (soc.expect.clone(), device.expect.clone());

    // Boot method: override must be within the device's supported set.
    let boot_method = overrides.boot_method.unwrap_or(device.boot_method);
    if !device.supported_boot_methods.contains(&boot_method) {
        return Err(ConfigError::UnsupportedBootMethod {
            device: device_name.to_string(),
            boot_method: boot_method.to_string(),
            supported: join(&device.supported_boot_methods),
        });
    }
    let bm = root.boot_method(boot_method)?;
    // The device's list says what the board's author chose, and this says what the part
    // can do. A wrong pair resolves cleanly otherwise and builds an image nothing boots.
    if !bm.supported_socs().contains(&device.soc) {
        return Err(ConfigError::BootMethodSocMismatch {
            device: device_name.to_string(),
            boot_method: boot_method.to_string(),
            soc: device.soc.to_string(),
            supported: join(bm.supported_socs()),
        });
    }

    let uboot_only = overrides.deliverable == Deliverable::Uboot;
    // A u-boot-only deliverable only exists where the boot method builds a u-boot;
    // boot2deb does not emit a depthcharge board's firmware.
    if uboot_only && boot_method != BootMethod::RockchipRkbin {
        return Err(ConfigError::UbootOnlyWithoutBootloader {
            device: device_name.to_string(),
            boot_method: boot_method.to_string(),
        });
    }

    // Both DTB names and the device-tree directory become paths, and the names become
    // values in the shell-sourced board.conf as well. Checked on every path the board
    // builds, like the hostname below.
    validate_dtb_path("kernel_dtb", &device.kernel_dtb)?;
    if let Some(fdtfile) = &device.uboot_fdtfile {
        validate_dtb_path("uboot_fdtfile", fdtfile)?;
    }
    if !is_plain_relative_path(&soc.dt_dir) {
        return Err(ConfigError::InvalidField {
            what: "dt_dir",
            value: soc.dt_dir,
            why: "is not a relative path of plain components",
        });
    }
    validate_userspace_names(&soc.userspace)?;

    // A board having its own device tree must actually build the DTB it boots;
    // check that here so a filename typo is a typed error rather than a kernel that
    // builds fine and then finds no DTB at boot.
    validate_device_dts(&device.device_dts, &device.kernel_dtb, device_name)?;

    // Out-of-tree modules: each name the board opted into loads its own `kmods/` layer
    // and is shape-checked before any build work — an escaping subdir would feed
    // `make M=` a foreign tree, an escaping local-patch path would read a file from
    // outside the config root, and a bad name would produce an unbuildable `.deb`. The
    // "distro kernel compiles nothing" case is caught separately in `resolve_kernel`,
    // where the kernel choice is known. Validated here, before the u-boot-only early
    // return, so a broken `kmods/<name>.toml` is an error on every path the board
    // builds — not only the ones that would compile it.
    let (device_kmods, kmod_expectations) = resolve_kmods(root, &device.device_kmods, device_name)?;

    let kernel_cmdline = validate_kernel_cmdline(device.kernel_cmdline.as_deref())?;

    // The board's name on the network, checked before the u-boot-only early return so
    // a typo in `devices/<name>.toml` is an error on every path the board builds. Only
    // the image path writes it, but a device file that cannot produce a valid image is
    // worth failing on whichever recipe finds it first.
    validate_hostname(&device.hostname)?;

    // The initramfs module list, checked here for the same reason as the hostname: a
    // name no module can match fails the build of every recipe on the board, and the
    // first one to find it should say so.
    let initramfs_modules = resolve_initramfs_modules(&soc.initramfs, &device.initramfs)?;

    let layout = overrides.layout.unwrap_or(device.default_layout);

    // The boot method's *own* requirements, enforced only for the method that has
    // them: rkbin blobs, a `uboot_defconfig`, and the selected u-boot series where
    // u-boot is compiled; a board profile where a signed kernel partition is written.
    // A board is never asked for a field its boot method would not read.
    let boot = resolve_boot(
        &bm,
        &device,
        &soc,
        &BootPoint {
            device_name,
            layout,
            board: overrides.board.as_deref(),
            kernel_cmdline: &kernel_cmdline,
            uboot_series: overrides.uboot_series.as_deref(),
            bl31: overrides.bl31,
        },
    )?;

    // A u-boot-only build resolves no kernel, suite, features, or rootfs: its sole
    // deliverable is the bootloader the u-boot node emits, so every image axis is
    // absent and the lock records only the u-boot pins. The `image_size`/`hostname`
    // it contains are the device defaults, never read on this path (no image node).
    if uboot_only {
        // Every rootfs-axis override is rejected before the early return rather than
        // dropped with it. This path skips feature loading, `resolve_l10n`, and the
        // `image_size` parse, so a value that is a hard error on every other path
        // — a misspelled `--feature`, an `--image-size 1M` — would otherwise be
        // accepted in silence and exit 0.
        reject_rootfs_overrides(device_name, overrides)?;
        // This deliverable resolves no image suite, but it still produces a `.deb`, and
        // the root that archives it has to be provisioned for some suite. The board's
        // own declared default is that suite: it is the one this board's image builds
        // resolve, so they share a packaging root rather than provisioning two. Resolved
        // to its distro like any suite used with the archive — `supported_suites` is
        // not consulted, since that list constrains which suites this board is *imaged*
        // for, and nothing here is imaged.
        let (distro_name, distro) = root.distro_for_suite(&device.default_suite, soc.arch)?;
        let (host_name, host_distro) =
            root.host_distro_for(&distro_name, &distro, &device.default_suite)?;
        let host_distro = host_distro.resolve(&host_name, &device.default_suite);
        let distro = distro.resolve(&distro_name, &device.default_suite);
        return Ok(ResolvedBuild {
            device: device_name.to_string(),
            device_lineage,
            description: device.description,
            arch: soc.arch,
            soc: device.soc,
            boot_method,
            packaging_suite: device.default_suite,
            distro,
            host_distro,
            layout,
            boot,
            kernel_dtb: device.kernel_dtb,
            device_dts: device.device_dts,
            kernel_cmdline,
            dt_dir: soc.dt_dir,
            kernel_arch: arch.kernel_arch,
            cross_compile: arch.cross_compile,
            kbuild_image: arch.kbuild_image,
            // The hardware limitations still hold: this deliverable produces the
            // firmware that board boots, and a bootloader is no less constrained by
            // the silicon than an image is. There is no feature or recipe half —
            // this deliverable selects neither.
            caveats: hardware_caveats(&soc_caveats, &device_caveats),
            // No kernel, no rootfs, no account, no image: the whole image axis is
            // absent rather than filled with values nothing reads.
            image: None,
        });
    }

    // Features are resolved before the kernel, because they feed it: a capability
    // whose driver is out-of-tree contributes the patch series and kconfig
    // fragment that build it, and `resolve_kernel` composes those onto the kernel's
    // and the device's.
    let features = overrides.features.clone().unwrap_or_default();
    // Reject a feature selected twice: its overlay + packages would otherwise apply
    // twice.
    let mut seen_features = std::collections::HashSet::new();
    for name in &features {
        if !seen_features.insert(name) {
            return Err(ConfigError::DuplicateFeature {
                feature: name.clone(),
            });
        }
    }
    // Load + validate the selected features: each must exist, support the
    // resolved SoC, and not conflict with another in the set. The package-set +
    // overlay merge is the rootfs node's job; resolution rejects an ill-formed
    // selection up front.
    let mut loaded_features = Vec::with_capacity(features.len());
    for name in &features {
        let feat = root.feature(name)?;
        feat.ensure_supports_soc(name, device.soc)?;
        feat.ensure_supports_arch(name, soc.arch)?;
        loaded_features.push((name.clone(), feat));
    }
    crate::feature::ensure_no_conflicts(&loaded_features)?;
    // Capability requirements, checked only when something asks for one — the scan
    // below loads every feature manifest in the tree, and it exists solely so the
    // error can name the providers that would fix the composition.
    if loaded_features
        .iter()
        .any(|(_, f)| !f.requires_capability.is_empty())
    {
        // The scan checks the composition and reads nothing the build consumes, so it
        // is not recorded as an input: a capability another feature provides cannot
        // change this build, only whether it resolves.
        let known_providers = root.unprobed(|| -> Result<_, ConfigError> {
            let mut known_providers = Vec::new();
            for name in root.list("features")? {
                // A manifest that does not parse is not this check's business to report:
                // selecting it fails with its own error, and an unselected broken feature
                // must not break an unrelated build.
                if let Ok(f) = root.feature(&name) {
                    if !f.provides.is_empty() {
                        known_providers.push((name, f.provides));
                    }
                }
            }
            Ok(known_providers)
        })?;
        crate::feature::ensure_capabilities_satisfied(&loaded_features, &known_providers)?;
    }

    // Kernel: override or device default, validated against the device's list
    // and the kernel's supported SoCs.
    let kernel_id = overrides
        .kernel
        .clone()
        .unwrap_or_else(|| device.default_kernel.clone());
    if !device.supported_kernels.contains(&kernel_id) {
        return Err(ConfigError::UnknownKernelForDevice {
            device: device_name.to_string(),
            kernel: kernel_id,
            supported: device.supported_kernels.join(", "),
        });
    }
    let kdef = root.kernel(&kernel_id)?;
    if !kdef.supported_socs().contains(&device.soc) {
        return Err(ConfigError::SocMismatch {
            kernel: kernel_id,
            soc: device.soc.to_string(),
            supported: join(kdef.supported_socs()),
        });
    }
    // Captured before `resolve_kernel` consumes the definition; the expectation
    // gather below files these under the kernel id.
    let kernel_expect = kdef.expect().to_vec();
    let kernel = resolve_kernel(
        kdef,
        kernel_id.clone(),
        &device,
        device_name,
        &loaded_features,
    )?;

    let suite = overrides
        .suite
        .clone()
        .unwrap_or_else(|| device.default_suite.clone());
    // A bad suite otherwise fails deep in the bootstrap; reject it here. The distro
    // lookup checks the shape first, which also keeps a leading-`-` suite from ever
    // reaching the archive as a positional, and then finds the one layer serving it.
    // Shape and service first, the device's list second, so a malformed string is
    // named as malformed rather than reported as absent from a list it could never
    // join.
    let (distro_name, distro_layer) = root.distro_for_suite(&suite, soc.arch)?;
    check_suite_supported(device_name, &device.supported_suites, &suite)?;
    let (host_name, host_layer) = root.host_distro_for(&distro_name, &distro_layer, &suite)?;
    // A feature that builds the media-accel stack (`requires_media_accel`) needs the
    // SoC to supply the `[[userspace]]`/`[ffmpeg]` source trees its `.deb`s compile
    // from, with at least one userspace tree built unasked so the userspace stage
    // always has a package to publish. Gate here so a bad composition fails at
    // resolve, not deep in the build. The flag also decides whether this build contains
    // sources at all: a selection with no such feature drops them, and the
    // userspace/ffmpeg nodes are skipped.
    let needs_media_accel = crate::feature::first_requiring_media_accel(&loaded_features);
    if let Some(feature) = needs_media_accel {
        if soc.userspace.iter().all(|t| t.optional) || soc.ffmpeg.is_none() {
            return Err(ConfigError::FeatureRequiresMediaAccel {
                feature: feature.to_string(),
                soc: device.soc.to_string(),
            });
        }
    }
    let build_media_accel = needs_media_accel.is_some();
    // Every tree the stack compiles publishes the packages it lists, and the userspace
    // stage collects exactly those. A tree that lists none would compile into nothing
    // the image can install, and leave the stage with no package to publish.
    if build_media_accel {
        if let Some(tree) = soc.userspace.iter().find(|t| t.debs.is_empty()) {
            return Err(ConfigError::InvalidField {
                what: "userspace tree",
                value: tree.name.clone(),
                why: "its `debs` names no package, so the userspace stage would compile it \
                      into nothing the image installs",
            });
        }
    }
    // The license flavor of the FFmpeg this build produces. No gate is needed
    // alongside it: the feature that sets it declares `requires_capability =
    // ["ffmpeg"]`, so a selection asking for the nonfree flavor without a provider
    // has already failed the capability check above.
    let ffmpeg_nonfree = crate::feature::first_enabling_ffmpeg_nonfree(&loaded_features).is_some();

    // Union the features' third-party apt sources, de-duplicated by name.
    // Two features contributing an identical source share it; a same-name/
    // different-definition clash is a resolution error, since the bootstrap could
    // not tell which repo to activate.
    let apt_sources = merge_apt_sources(&loaded_features)?;

    // The loader: what finds the kernel on this image and starts it. Resolved with the
    // rest of the image axes because it lives in the rootfs (its packages, its hooks,
    // its checks) and in the image's partition table; a u-boot-only build refused a
    // selection above.
    let loader = resolve_loader(
        root,
        &bm,
        soc.arch,
        &LoaderPoint {
            device_name,
            dtb: device
                .uboot_fdtfile
                .as_deref()
                .unwrap_or(&device.kernel_dtb),
            selected: overrides.loader,
        },
    )?;
    let (loader_packages, loader_exclude, loader_expect): (Vec<PackageEntry>, &[String], _) =
        match &loader {
            Some((resolved, layer)) => {
                // The architecture's GRUB package comes from the axis and from no layer,
                // as the generator's does: the package then always matches the platform
                // the customize step installs GRUB for.
                let mut packages: Vec<PackageEntry> = resolved
                    .efi()
                    .map(|efi| PackageEntry::from(efi.arch.grub_package))
                    .into_iter()
                    .collect();
                packages.extend(layer.packages().iter().cloned());
                (
                    packages,
                    layer.exclude(),
                    Some((resolved.loader(), layer.expect().to_vec())),
                )
            }
            None => (Vec::new(), &[], None),
        };

    // Merge the rootfs package set: base ∪ soc ∪ boot-method ∪ loader ∪ device ∪
    // kernel ∪ Σ features, de-duplicated with order preserved (base first). apt solves
    // the set, so nothing depends on the order — it only keeps the merged list stable.
    //
    // A distro-package kernel joins the set here: it installs from the mirror like
    // any other package (and is pinned like one, in the solved manifest), rather than
    // arriving as a built artifact through the local repo.
    let base = root.base()?;
    let kernel_packages: Vec<String> = match &kernel {
        ResolvedKernel::Distro(k) => vec![k.package.clone()],
        ResolvedKernel::Compiled(_) => Vec::new(),
    };
    //
    // The two hardware layers' nonfree firmware merges in its own layer's position on
    // an ordinary build and is left out entirely on a libre one, where the kernel has
    // no loader that could ask for it — see [`ResolvedImage::libre`]. It is a
    // subtraction from the *include* set rather than an entry in `rootfs_exclude`,
    // because the package is not unwanted: it is unreachable, and naming it in an
    // exclude set would also forbid it as any other package's dependency.
    let libre = kernel.libre();
    // The components the image resolves against and offers on the board. A libre
    // kernel narrows them to the distro's free subset, and a distro with none cannot
    // host one: its archive would offer exactly the firmware the image promises not to
    // contain.
    let components = distro_layer
        .image_components(libre)
        .ok_or_else(|| ConfigError::LibreWithoutFreeComponents {
            kernel: kernel_id.clone(),
            distro: distro_name.clone(),
        })?
        .to_vec();
    // The initramfs generator: the recipe's pick, else the distro's default. A
    // depthcharge board's initramfs settings are written for initramfs-tools alone, and
    // the rpi-firmware kernel hook copies the initrd from initramfs-tools' own
    // post-update hook, so any other generator would build an initrd the board never
    // boots with those settings or never sees.
    let initramfs_generator = overrides
        .initramfs_generator
        .unwrap_or(distro_layer.initramfs_generator);
    if matches!(
        boot_method,
        BootMethod::Depthcharge | BootMethod::RpiFirmware
    ) && initramfs_generator != crate::distro::InitramfsGenerator::InitramfsTools
    {
        return Err(ConfigError::InitramfsGeneratorUnsupported {
            device: device_name.to_string(),
            boot_method: boot_method.to_string(),
            generator: initramfs_generator.to_string(),
        });
    }
    let (soc_firmware, device_firmware) = match libre {
        true => (&[][..], &[][..]),
        false => (
            soc.nonfree_firmware_packages.as_slice(),
            device.nonfree_firmware_packages.as_slice(),
        ),
    };
    // Each layer's entries are filtered to the suite being built before they merge, so
    // a package that exists only in some suites contributes only there. The filter is
    // here rather than in the loader because the suite is a property of the *build*: one
    // layer file serves every suite, and which of its entries apply is not knowable until
    // a recipe has picked one.
    //
    // A conditional entry naming no suite is refused rather than dropped — see
    // [`PackageEntry::validate`]. The layer name in the failure is the file to edit.
    let kernel_entries: Vec<PackageEntry> = kernel_packages
        .iter()
        .cloned()
        .map(PackageEntry::Plain)
        .collect();
    // The generator's package comes from the axis and from no layer, so an image can
    // never be asked for both of two packages that conflict. The time client's comes
    // from the distro layer's `time_client` for the same reason: the client the build
    // configures is then always the one the image installs.
    let generator_entry = [PackageEntry::from(initramfs_generator.package())];
    let time_client = distro_layer.time_client;
    let time_client_entry = [PackageEntry::from(time_client.package())];
    // A `distros` condition naming a layer the tree does not have would never apply.
    // The scan reads only the directory listing, which decides whether this build
    // resolves and never what it builds, so it is not recorded as an input.
    let known_distros = root.unprobed(|| root.list("distros"))?;
    let filter = PackageFilter {
        distro: &distro_name,
        suite: &suite,
        known_distros: &known_distros,
    };
    let distro_label = format!("distro '{distro_name}'");
    let soc_layer = format!("soc '{}'", device.soc);
    let device_layer = format!("device '{device_name}'");
    let mut rootfs_packages = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (layer, src) in [
        ("the base layer", base.packages.as_slice()),
        (&distro_label, distro_layer.packages.as_slice()),
        ("the initramfs generator", generator_entry.as_slice()),
        ("the time client", time_client_entry.as_slice()),
        (&soc_layer, soc.packages.as_slice()),
        (&soc_layer, soc_firmware),
        ("the boot method", bm.packages()),
        ("the loader", loader_packages.as_slice()),
        (&device_layer, device.packages.as_slice()),
        (&device_layer, device_firmware),
        ("the kernel", kernel_entries.as_slice()),
    ] {
        extend_unique(&mut rootfs_packages, &mut seen, src, &filter, layer)?;
    }
    for (name, feat) in &loaded_features {
        extend_unique(
            &mut rootfs_packages,
            &mut seen,
            &feat.packages,
            &filter,
            &format!("feature '{name}'"),
        )?;
    }
    // Each app's deb is a package the image installs, whether or not the feature that
    // declares the app also lists it: the build produced it for this image.
    let apps = merge_apps(&loaded_features, soc.arch)?;
    let app_debs: Vec<PackageEntry> = apps
        .iter()
        .map(|a| PackageEntry::Plain(a.deb.clone()))
        .collect();
    extend_unique(
        &mut rootfs_packages,
        &mut seen,
        &app_debs,
        &filter,
        "the selected apps",
    )?;

    // Exclude set: every layer's + feature's `exclude`, unioned. A scoped
    // subtraction is the one thing a pure package union cannot express, so it is a
    // separate set rather than a negative entry in the include list.
    let mut rootfs_exclude = Vec::new();
    let mut seen_exclude = std::collections::HashSet::new();
    for src in [
        base.exclude.as_slice(),
        distro_layer.exclude.as_slice(),
        soc.exclude.as_slice(),
        bm.exclude(),
        loader_exclude,
        device.exclude.as_slice(),
    ] {
        extend_names(&mut rootfs_exclude, &mut seen_exclude, src);
    }
    for (_, feat) in &loaded_features {
        extend_names(&mut rootfs_exclude, &mut seen_exclude, &feat.exclude);
    }
    // Exclude wins: a name both included by some layer and excluded by
    // another is dropped from the include set, so the bootstrap is never handed the
    // same package as both `--include` and `--exclude`.
    rootfs_packages.retain(|pkg| !seen_exclude.contains(pkg));

    // Union the pre-built extra debs across every layer + feature,
    // de-duplicated by sha256 (the content identity) and validated (exactly one
    // locator, well-formed hash) up front — a malformed pin fails at resolve, not
    // mid-build.
    let extra_debs = merge_extra_debs(&base, &soc, &bm, &device, &loaded_features)?;
    let ffmpeg_libs = merge_ffmpeg_libs(&loaded_features)?;

    let image_size = overrides
        .image_size
        .clone()
        .unwrap_or_else(|| device.image_size.clone());

    // Validate the authored image size up front: a typo (`"2GB!"`) must fail at
    // resolve, not deep in the image stage after the whole pipeline has run. The
    // resolved build keeps the authored string; the image node re-parses it into its
    // byte/LBA `Geometry`. A zero-size image is not buildable — a *fitted* one has no
    // size yet to be zero, since the rootfs decides it several stages later. (The boot
    // method's own offsets are parsed the same way, in `resolve_boot`.)
    if crate::size::parse_image_size(&image_size)? == crate::size::ImageSize::Fixed(0) {
        return Err(ConfigError::InvalidSize {
            value: image_size.clone(),
        });
    }

    // Localization: base-layer distro policy (locale, generated locales, timezone) plus
    // the device's keymap, each overridable. Validated here so a bad zone or a locale
    // with no codeset is a typed error at resolve, not a dangling /etc/localtime or an
    // ungenerated LANG discovered on the booted board.
    let (locale, locales_generate, timezone, keymap) = resolve_l10n(&base, &device, overrides)?;
    // Time *sync* rather than localization: the zone above says how to render the
    // clock, this says where the clock comes from.
    let ntp_servers = resolve_ntp_servers(&base, overrides)?;

    // The account axis: who can log in to the finished image and what reaching root
    // costs them. Base-layer policy, each part overridable. Validated here for the same
    // reason as the localization axes — a key `sshd` will skip and a password too short
    // to resist guessing are both invisible on a booted board.
    let account = resolve_account(&base, &soc, &bm, &device, overrides)?;

    // The layers' runtime checks, one group per declaring layer in merge order. Built
    // here rather than inside the literal because the four hardware/kernel layers each
    // contribute a `(scope, name, expect)` triple, which is exactly an
    // [`ExpectationGroup`] — so they are constructed as one and the gather only has to
    // drop the layers that declared nothing.
    let expectations = declared_expectations(
        [
            (ExpectScope::Soc, device.soc.to_string(), soc_expect),
            (
                ExpectScope::BootMethod,
                boot_method.to_string(),
                bm.expect().to_vec(),
            ),
        ]
        .into_iter()
        .chain(
            loader_expect.map(|(loader, expect)| (ExpectScope::Loader, loader.to_string(), expect)),
        )
        .chain([
            (ExpectScope::Device, device_name.to_string(), device_expect),
            (ExpectScope::Kernel, kernel_id.clone(), kernel_expect),
        ])
        .map(|(scope, name, expect)| ExpectationGroup {
            scope,
            name,
            expect,
        })
        .chain(loaded_features.iter().map(|(name, feat)| ExpectationGroup {
            scope: ExpectScope::Feature,
            name: name.clone(),
            expect: feat.expect.clone(),
        }))
        .chain(kmod_expectations),
    );

    Ok(ResolvedBuild {
        device: device_name.to_string(),
        device_lineage,
        description: device.description,
        arch: soc.arch,
        soc: device.soc,
        boot_method,
        // The image's own suite archives the image's own `.deb`s: one `dpkg` for the
        // whole build, so a `--suite sid` image does not contain a u-boot deb that
        // forky's `dpkg` produced.
        packaging_suite: suite.clone(),
        distro: distro_layer.resolve(&distro_name, &suite),
        host_distro: host_layer.resolve(&host_name, &suite),
        layout,
        boot,
        kernel_dtb: device.kernel_dtb,
        device_dts: device.device_dts,
        kernel_cmdline,
        dt_dir: soc.dt_dir,
        kernel_arch: arch.kernel_arch,
        cross_compile: arch.cross_compile,
        kbuild_image: arch.kbuild_image,
        // Silicon, then board, then each selected feature. A recipe's own caveats are
        // appended by [`resolve_recipe`], which is the only caller that has them.
        caveats: feature_caveats(
            hardware_caveats(&soc_caveats, &device_caveats),
            &loaded_features,
        ),
        image: Some(ResolvedImage {
            kernel,
            suite,
            features,
            libre,
            components,
            user: distro_layer.default_user.clone(),
            initramfs_generator,
            time_client,
            loader: loader.map(|(resolved, _)| resolved),
            image_size,
            hostname: device.hostname,
            // Filled in by `resolve_recipe`: a direct device build has no recipe and
            // so declares no volumes.
            data_volumes: Vec::new(),
            rootfs_packages,
            rootfs_exclude,
            locale,
            locales_generate,
            timezone,
            ntp_servers,
            keymap,
            sudo: account.sudo,
            first_boot_password: account.first_boot_password,
            ssh_authorized_keys: account.authorized_keys,
            groups: account.groups,
            initramfs_modules,
            device_kmods,
            // Sources ride only when a feature builds the stack; a base build drops
            // them (validated above: `build_media_accel` implies the SoC supplies both).
            userspace: if build_media_accel {
                soc.userspace
            } else {
                Vec::new()
            },
            ffmpeg: build_media_accel.then_some(soc.ffmpeg).flatten(),
            ffmpeg_nonfree,
            apt_sources,
            extra_debs,
            ffmpeg_libs,
            apps,
            expectations,
            // A recipe field; `resolve_recipe` sets it, and a direct device build
            // (no recipe) ships the unit disabled.
            selftest_on_boot: false,
        }),
    })
}

/// Every layer's `[[expect]]` checks, one [`ExpectationGroup`] per **declaring** layer,
/// in the order the caller composed them — SoC, boot method, loader, device, kernel,
/// features in selection order, then each kmod in the device's order.
///
/// Groups are per layer, not flattened, because the layer is both the unit of authorship
/// and the unit a failure has to name: the rootfs stage writes each group as its own
/// `/etc/boot2deb/selftest.d/<scope>-<name>.checks` file, so a check that fails on the
/// board shows the layer whose contract it is.
///
/// All this does is drop the layers that declare nothing — a group with an empty list
/// would compile to an empty file, which says "this layer expects nothing" where the
/// absence of a file says it more clearly. The *construction* stays with the caller,
/// where each layer is still in scope and its scope and name are known.
fn declared_expectations(
    layers: impl IntoIterator<Item = crate::expect::ExpectationGroup>,
) -> Vec<crate::expect::ExpectationGroup> {
    layers
        .into_iter()
        .filter(|g| !g.expect.is_empty())
        .collect()
}

/// What a loader resolves against beyond its layer and the boot method's.
struct LoaderPoint<'a> {
    /// The device being resolved, for every error.
    device_name: &'a str,
    /// The DTB name the board's u-boot loads by: its `uboot_fdtfile`, else its
    /// `kernel_dtb`. Already checked by [`validate_dtb_path`]. Read under the `efi`
    /// loader alone.
    dtb: &'a str,
    /// A recipe's or `--loader`'s selection, or `None` for the boot method's default.
    selected: Option<Loader>,
}

/// Resolve an image's loader: the selection, or the boot method's default, checked
/// against the loaders the boot method lists, with the loader's layer loaded.
///
/// `None` under a boot method whose firmware loads the kernel itself, which lists no
/// loaders. A selection there is refused rather than ignored, since nothing in the image
/// would act on it.
fn resolve_loader(
    root: &ConfigRoot,
    bm: &BootMethodLayer,
    arch: Arch,
    point: &LoaderPoint,
) -> Result<Option<(ResolvedLoader, LoaderLayer)>, ConfigError> {
    let &LoaderPoint {
        device_name,
        dtb,
        selected,
    } = point;
    let boot_method = bm.method().as_str();
    let BootMethodLayer::RockchipRkbin(l) = bm else {
        return match selected {
            Some(loader) => Err(ConfigError::LoaderWithoutChoice {
                device: device_name.to_string(),
                boot_method,
                loader: loader.to_string(),
            }),
            None => Ok(None),
        };
    };
    if !l.loaders.contains(&l.default_loader) {
        return Err(ConfigError::DefaultLoaderNotListed {
            boot_method,
            loader: l.default_loader.to_string(),
            supported: join(&l.loaders),
        });
    }
    let loader = selected.unwrap_or(l.default_loader);
    if !l.loaders.contains(&loader) {
        return Err(ConfigError::UnsupportedLoader {
            device: device_name.to_string(),
            boot_method,
            loader: loader.to_string(),
            supported: join(&l.loaders),
        });
    }
    let layer = root.loader(loader)?;
    let resolved = match &layer {
        LoaderLayer::Extlinux(_) => ResolvedLoader::Extlinux,
        LoaderLayer::Efi(efi) => {
            const MIB: u64 = 1 << 20;
            let bytes = crate::size::parse_size(&efi.esp_size)?;
            if bytes == 0 || !bytes.is_multiple_of(MIB) {
                return Err(ConfigError::InvalidEspSize {
                    value: efi.esp_size.clone(),
                });
            }
            ResolvedLoader::Efi(ResolvedEfi {
                esp_size: efi.esp_size.clone(),
                arch: arch.efi(),
                dtb: dtb.to_string(),
            })
        }
    };
    Ok(Some((resolved, layer)))
}

/// Validate a DTB name, the device key `what`: a relative path of plain path characters,
/// ending in `.dtb`, with no `..`. It is joined onto the kernel's output tree and becomes
/// a FAT path under the `efi` loader. It is also a value in the shell-sourced
/// `/etc/boot2deb/board.conf`, which a root-run kernel hook reads, so anything else is
/// refused rather than escaped.
fn validate_dtb_path(what: &'static str, dtb: &str) -> Result<(), ConfigError> {
    let bad = |why| {
        Err(ConfigError::InvalidField {
            what,
            value: dtb.to_string(),
            why,
        })
    };
    if !dtb.ends_with(".dtb") || dtb.starts_with('/') {
        return bad("must be a DT-output-dir-relative path ending in .dtb");
    }
    if dtb
        .split('/')
        .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return bad("must not contain an empty, `.` or `..` path segment");
    }
    if !dtb
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '-' | '_' | '+' | ','))
    {
        return bad("may hold letters, digits and `/ . - _ + ,` only");
    }
    Ok(())
}

/// Validate the names of a SoC's userspace trees: each a bare identifier, and no two the
/// same. A name is a directory under the work directory that the stage deletes and
/// recreates, a cache node and a lock key, so a path in one would let the stage delete a
/// directory it does not own.
fn validate_userspace_names(trees: &[UserspaceTree]) -> Result<(), ConfigError> {
    for (i, tree) in trees.iter().enumerate() {
        let why = if !is_bare_identifier(&tree.name) {
            "is not a bare identifier (lowercase letters, digits, `-` and `_`)"
        } else if trees[..i].iter().any(|t| t.name == tree.name) {
            "is declared twice"
        } else {
            continue;
        };
        return Err(ConfigError::InvalidField {
            what: "userspace name",
            value: tree.name.clone(),
            why,
        });
    }
    Ok(())
}

/// Whether `name` is a bare identifier: non-empty, of lowercase letters, digits, `-` and
/// `_`. What a stage can use as a directory of its own, a cache node and a lock key.
fn is_bare_identifier(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// What a boot method resolves *against* beyond its own layer: the board's identity and
/// the build-point choices that reach the bootloader.
///
/// A struct rather than five positional arguments because four of them are
/// `&str`/`Option<&str>`-shaped: a swapped pair would resolve a build naming the wrong
/// board profile or the wrong u-boot series, and would compile.
struct BootPoint<'a> {
    /// The device being resolved. Every error this raises includes it; not a
    /// field of [`DeviceLayer`], which is keyed by its file name.
    device_name: &'a str,
    /// The resolved layout. Depthcharge refuses `split`: the firmware finds its kernel
    /// partition by scanning the boot medium's own GPT, so there is no second medium.
    layout: Layout,
    /// A `--board` override, or `None` to take the device's declared default profile.
    /// Resolved by `depthcharge`, the method that has one, and rejected by every other.
    board: Option<&'a str>,
    /// The board's validated extra kernel arguments. `depthcharge` folds them into the
    /// cmdline it *signs*; under `rockchip-rkbin` the loader's hooks read them from
    /// `board.conf` as `KERNEL_CMDLINE`.
    kernel_cmdline: &'a str,
    /// A `--uboot-series` override, or `None` for the device's default. Resolved by
    /// `rockchip-rkbin`, the method that compiles a bootloader, and rejected by every
    /// other.
    uboot_series: Option<&'a str>,
    /// A `--bl31` or recipe `bl31` selection, or `None` for the device's default.
    /// Resolved by `rockchip-rkbin` and rejected by every other method.
    bl31: Option<Bl31Provider>,
}

/// Resolve the boot-method-specific half of a build, enforcing that method's
/// requirements — and only that method's.
///
/// This is where the layered config stops being uniform: `rockchip-rkbin` compiles
/// u-boot and so demands a `uboot_defconfig` and an rkbin blob set, while
/// `depthcharge` compiles no bootloader at all and instead demands a board profile.
/// Asking every device for every method's fields would make a Chromebook declare a
/// u-boot defconfig it will never build.
fn resolve_boot(
    bm: &BootMethodLayer,
    device: &DeviceLayer,
    soc: &SocLayer,
    point: &BootPoint,
) -> Result<ResolvedBoot, ConfigError> {
    let &BootPoint {
        device_name,
        layout,
        board: board_override,
        kernel_cmdline,
        uboot_series: uboot_series_override,
        bl31: bl31_override,
    } = point;
    if let (Some(board), false) = (board_override, bm.method() == BootMethod::Depthcharge) {
        return Err(ConfigError::BoardWithoutProfiles {
            device: device_name.to_string(),
            boot_method: bm.method().to_string(),
            board: board.to_string(),
        });
    }
    match bm {
        BootMethodLayer::RockchipRkbin(l) => {
            let uboot_defconfig = device
                .uboot_defconfig
                .clone()
                .filter(|v| !v.trim().is_empty())
                .ok_or(ConfigError::MissingBootField {
                    device: device_name.to_string(),
                    boot_method: BootMethod::RockchipRkbin.as_str(),
                    what: "uboot_defconfig",
                })?;
            // rkbin is layered: the SoC supplies the defaults (SoC-generic BL31, a
            // common-memory DDR TPL, and BL32 where the boot chain needs OP-TEE) and
            // the device overrides per field (typically just the DDR TPL).
            let rkbin = resolve_rkbin(
                &soc.rkbin,
                &device.rkbin,
                device.ddr_init.unwrap_or_default(),
                device_name,
            )?;
            let bl31 = resolve_bl31(
                &Bl31Inputs {
                    soc_rkbin: &soc.rkbin,
                    device_rkbin: &device.rkbin,
                    soc_tfa: soc.tfa.as_ref(),
                    supported: &device.supported_bl31,
                    default: device.default_bl31,
                },
                device_name,
                bl31_override,
            )?;
            for s in [
                &l.idbloader_offset,
                &l.uboot_itb_offset,
                &l.partition_offset,
            ] {
                crate::size::parse_size(s)?;
            }
            let (uboot_series, uboot_patches_url, uboot_patches_ref) =
                resolve_uboot_series(l, device, device_name, uboot_series_override)?;
            Ok(ResolvedBoot::RockchipRkbin(Box::new(ResolvedRkbinBoot {
                uboot_defconfig,
                uboot_source: l.uboot_source.clone(),
                uboot_ref: l.uboot_ref.clone(),
                uboot_series,
                uboot_patches_url,
                uboot_patches_ref,
                bl31,
                rkbin,
                offsets: Offsets {
                    idbloader: l.idbloader_offset.clone(),
                    uboot_itb: l.uboot_itb_offset.clone(),
                    partitions: l.partition_offset.clone(),
                },
            })))
        }
        BootMethodLayer::Depthcharge(l) => {
            // A depthcharge board's firmware is its own coreboot, so there is no BL31
            // and no u-boot series to choose. A selection is a mistake worth naming, not
            // a no-op to absorb.
            reject_uboot_selections(device, BootMethod::Depthcharge, point)?;
            // `split` exists to put the bootloader on a *different* medium from the
            // rootfs. boot2deb builds no bootloader for depthcharge, and the firmware finds
            // the kernel partition by scanning the GPT of the same disk it will root
            // from — so there is nothing to split off.
            if layout == Layout::Split {
                return Err(ConfigError::UnsupportedLayout {
                    boot_method: BootMethod::Depthcharge.as_str(),
                    layout: layout.to_string(),
                    why: "the firmware finds the kernel partition by scanning the boot \
                          medium's own GPT, so there is no separate bootloader medium to emit",
                });
            }
            let dc = device
                .depthcharge
                .as_ref()
                .ok_or(ConfigError::MissingBootField {
                    device: device_name.to_string(),
                    boot_method: BootMethod::Depthcharge.as_str(),
                    what: "a [depthcharge] block (board, supported_boards)",
                })?;
            let board = board_override.unwrap_or(&dc.board).to_string();
            if !dc.supported_boards.contains(&board) {
                return Err(ConfigError::UnknownBoardProfile {
                    device: device_name.to_string(),
                    board,
                    supported: dc.supported_boards.join(", "),
                });
            }
            // Membership says the profile is one the device offers; this says the string
            // is one the rootfs stage can write. Both are needed: `supported_boards` is
            // itself config, so a device file could offer a profile whose *name* is
            // hostile.
            validate_board_profile(&board)?;
            // The device's slot size wins over the method's when it states one: the
            // slot has to be at least as large as the payload the selected profile's
            // firmware will accept, and only the device knows which firmware it is
            // built for.
            let kpart_size = dc.kpart_size.as_ref().unwrap_or(&l.kpart_size);
            let kpart_offset_bytes = crate::size::parse_size(&l.kpart_offset)?;
            let kpart_size_bytes = crate::size::parse_size(kpart_size)?;
            // The signing cmdline is the boot method's, then the base console gate,
            // then the device's extra arguments; the merged value must pass the same
            // rules (a device-authored `root=` is caught by validate_kernel_cmdline,
            // but a `%` is only rejected here, where depthchargectl is in the path).
            // The device's arguments come last so a board can override the gate.
            let cmdline = if kernel_cmdline.is_empty() {
                format!("{} {CONSOLE_LOGLEVEL_ARG}", l.cmdline)
            } else {
                format!("{} {CONSOLE_LOGLEVEL_ARG} {kernel_cmdline}", l.cmdline)
            };
            validate_depthcharge_cmdline(&cmdline)?;
            if l.kpart_slots == 0 || l.kpart_slots > crate::model::MAX_KPART_SLOTS {
                return Err(ConfigError::InvalidKpartSlots {
                    value: l.kpart_slots,
                    max: crate::model::MAX_KPART_SLOTS,
                });
            }
            let flags = cros_kpart::SlotAttributes::new(
                l.kpart_priority,
                l.kpart_tries,
                l.kpart_successful,
            )?
            .to_word();
            // The rootfs begins where the last slot ends. Derived rather than
            // authored so widening a slot moves the rootfs with it instead of
            // overlapping it; the image node re-checks alignment and fit against the
            // same value. Rendered back through [`size::format_size`] so it reads like
            // the authored offsets it sits beside rather than as a bare byte count.
            //
            // Checked arithmetic even though the slot count is already bounded above:
            // the offset and size are author-supplied u64s, and a wrap here would
            // place the rootfs *inside* the kernel slots.
            let rootfs_offset = kpart_size_bytes
                .checked_mul(u64::from(l.kpart_slots))
                .and_then(|slots| kpart_offset_bytes.checked_add(slots))
                .ok_or_else(|| ConfigError::KpartGeometryOverflow {
                    offset: l.kpart_offset.clone(),
                    size: kpart_size.clone(),
                    slots: l.kpart_slots,
                })?;
            Ok(ResolvedBoot::Depthcharge(ResolvedDepthchargeBoot {
                board,
                kpart: Kpart {
                    offset: l.kpart_offset.clone(),
                    size: kpart_size.clone(),
                    slots: l.kpart_slots,
                    priority: l.kpart_priority,
                    tries: l.kpart_tries,
                    successful: l.kpart_successful,
                    flags,
                },
                cmdline,
                rootfs_offset: crate::size::format_size(rootfs_offset),
                // The slot is the whole input: it is the budget the initramfs shares
                // with the kernel image, and a board with room to spare should not be
                // paying xz's decompression time at every boot for margin it does not
                // need.
                initramfs_compress: InitramfsCompress::for_kpart_size(kpart_size_bytes),
            }))
        }
        BootMethodLayer::RpiFirmware(l) => Ok(ResolvedBoot::RpiFirmware(resolve_rpi_boot(
            l, device, soc, point,
        )?)),
    }
}

/// The resolved u-boot series plus its paired patches source and ref (series,
/// url, ref) — all `Some` together, or all `None` when u-boot ships pristine.
type UbootSeriesPins = (Option<String>, Option<String>, Option<String>);

/// Resolve the u-boot patch series for a `rockchip-rkbin` build: the CLI/recipe
/// override, else the device default, validated against the device's
/// `supported_uboot_series`. Returns the series plus its paired patches source
/// and ref (all `Some` together, or all `None` when u-boot ships pristine).
///
/// A board that declares no series ships pristine u-boot (`None`); a board that
/// declares series but no default, with none selected, is a config error. The
/// [`NO_PATCH_SERIES`](crate::series::NO_PATCH_SERIES) sentinel selects pristine
/// even on a board that lists series. A real series requires the boot method's
/// `patches_url`, mirroring a kernel definition's rule.
fn resolve_uboot_series(
    l: &RockchipRkbinLayer,
    device: &DeviceLayer,
    device_name: &str,
    override_series: Option<&str>,
) -> Result<UbootSeriesPins, ConfigError> {
    let selected = override_series
        .map(str::to_string)
        .or_else(|| device.default_uboot_series.clone());
    let Some(name) = selected else {
        if !device.supported_uboot_series.is_empty() {
            return Err(ConfigError::MissingDefaultUbootSeries {
                device: device_name.to_string(),
            });
        }
        return Ok((None, None, None));
    };
    // The pristine sentinel is always accepted; a named series must be one the
    // device declares.
    if crate::series::patch_series(&name).is_some()
        && !device.supported_uboot_series.contains(&name)
    {
        return Err(ConfigError::UnknownUbootSeriesForDevice {
            device: device_name.to_string(),
            series: name,
            supported: device.supported_uboot_series.join(", "),
        });
    }
    let Some(series) = crate::series::patch_series(&name).map(str::to_string) else {
        return Ok((None, None, None));
    };
    // A series must name the repo it comes from: the lock records the source beside
    // the commit, and a commit id means nothing without one.
    let Some(url) = l.patches_url.clone() else {
        return Err(ConfigError::MissingUbootPatchesUrl {
            device: device_name.to_string(),
            series,
        });
    };
    let patches_ref = l
        .patches_ref
        .clone()
        .unwrap_or_else(|| crate::model::DEFAULT_PATCHES_REF.to_string());
    Ok((Some(series), Some(url), Some(patches_ref)))
}

/// Validate and normalize a device's extra kernel command-line arguments
/// ([`DeviceLayer::kernel_cmdline`]): trimmed, or empty when absent.
///
/// The value is embedded verbatim inside a double-quoted assignment in
/// `/etc/boot2deb/board.conf`, a file **sourced by shell scripts** on the device
/// (`mk_extlinux`, the kernel postinst hooks) — so any character the shell would
/// interpret inside double quotes is rejected rather than escaped: `"`, `\`, `$`,
/// backticks, and any control character (newlines would end the assignment).
/// `root=` is rejected on every boot path for the same reason as depthcharge's
/// rule: the device derives root from `/etc/fstab`, and an authored `root=` is a
/// second source of truth that silently wins or loses depending on argument order.
fn validate_kernel_cmdline(cmdline: Option<&str>) -> Result<String, ConfigError> {
    let Some(raw) = cmdline else {
        return Ok(String::new());
    };
    let value = raw.trim();
    let bad = |why| {
        Err(ConfigError::InvalidField {
            what: "kernel cmdline",
            value: value.to_string(),
            why,
        })
    };
    if value.chars().any(|c| ['"', '\\', '$', '`'].contains(&c)) {
        return bad(
            "it contains a shell-active character (one of \" \\ $ `); the value is embedded \
             in a double-quoted assignment in /etc/boot2deb/board.conf, which device scripts \
             source — plain `key=value` arguments only",
        );
    }
    if value.chars().any(|c| c.is_control()) {
        return bad(
            "it contains a control character; the value must be a single line of \
             space-separated kernel arguments",
        );
    }
    if value.split_whitespace().any(|tok| tok.starts_with("root=")) {
        return bad(
            "it sets `root=`, which the device derives from its /etc/fstab on every boot \
             path — remove it and let fstab be the single source",
        );
    }
    Ok(value.to_string())
}

/// Reject a depthcharge cmdline that `depthchargectl` cannot pass, or that claims
/// something `depthchargectl` decides.
///
/// Two rules, each learned from a boot that failed:
///  - **No `%`.** `depthchargectl` writes its computed cmdline back through a
///    `ConfigParser` whose interpolation rejects a raw `%` — it is a hard error, and
///    no escaping works (`%%U` is un-escaped on read and rejected on write). The
///    `kern_guid=%U` the firmware substitutes is prepended later, by `mkdepthcharge`,
///    past that round-trip.
///  - **No `root=`.** `depthchargectl` derives root from `/etc/fstab` and *strips* any
///    `root=` that disagrees with it — here and again on every on-device kernel
///    upgrade. Authoring one would be a value that silently does not survive.
fn validate_depthcharge_cmdline(cmdline: &str) -> Result<(), ConfigError> {
    let bad = |why| {
        Err(ConfigError::InvalidField {
            what: "kernel cmdline",
            value: cmdline.to_string(),
            why,
        })
    };
    if cmdline.contains('%') {
        return bad(
            "it contains a '%', which depthchargectl's config round-trip rejects outright \
             (no escaping works); the kern_guid=%U substitution is added by mkdepthcharge, \
             past that round-trip",
        );
    }
    if cmdline
        .split_whitespace()
        .any(|tok| tok.starts_with("root="))
    {
        return bad(
            "it sets `root=`, which depthchargectl derives from the image's /etc/fstab and \
             strips when it disagrees — remove it and let fstab be the single source",
        );
    }
    Ok(())
}

/// Resolve the kernel axis, and reject the inputs a distro-package kernel could
/// never act on.
///
/// A distro kernel compiles nothing, so a `device_dts`, `device_config_fragments`,
/// `device_patch_series`, or `device_kmods` on such a build is not merely redundant —
/// it is a board whose device tree will never be compiled, whose kconfig will never be
/// merged, and whose out-of-tree modules have no tree to build against. That reads as
/// configured and boots as broken, so it is a typed error instead. A selected
/// feature's kernel contributions are rejected for the same reason, under
/// [`ConfigError::FeatureNeedsCompiledKernel`].
///
/// `features` is the validated selection, in recipe order; its kconfig fragments
/// and patch series compose last, after the kernel's and the device's.
fn resolve_kernel(
    kdef: KernelDef,
    kernel_id: String,
    device: &DeviceLayer,
    device_name: &str,
    features: &[(String, crate::feature::Feature)],
) -> Result<ResolvedKernel, ConfigError> {
    let (feature_fragments, feature_series) = crate::feature::kernel_contributions(features);
    match kdef {
        KernelDef::Compiled(k) => {
            // Apply order, narrowest last: kernel-owned fragments, then the device's,
            // then the selected features'. A feature is the opt-in, so it gets the
            // final say on a symbol the layers below it also set.
            let mut config_fragments = k.config_fragments;
            config_fragments.extend(device.device_config_fragments.iter().cloned());
            config_fragments.extend(feature_fragments);
            // The resolved list is the kernel's series, then the device's, then the
            // features', in that order: an empty list is a kernel that applies no
            // series, and nothing downstream reads the `patches` repo for it. Composing
            // them (a SoC-wide fix series from the kernel, an out-of-tree driver
            // series from the board or from a capability feature) all ride the one
            // `patches_url` checkout below — the patch-series analogue of the
            // `config_fragments` merge just above.
            //
            // A series two of them name is applied once, where it is first named. It is a
            // fixed set of commits, and a second `git am` of them fails.
            let mut patch_series = Vec::new();
            for name in k
                .patch_series
                .into_iter()
                .chain(device.device_patch_series.iter().cloned())
                .chain(feature_series)
            {
                if !patch_series.contains(&name) {
                    patch_series.push(name);
                }
            }
            // Named series must name the repo they come from: the lock records the
            // source beside the commit, and a commit id means nothing without one.
            // Caught here rather than at pin time, so the config is wrong at `resolve`
            // instead of surfacing much later in `update`.
            if !patch_series.is_empty() && k.patches_url.is_none() {
                return Err(ConfigError::MissingPatchesUrl {
                    kernel: kernel_id,
                    series: patch_series.join(", "),
                });
            }
            // Paired with the series so the three are present together — nothing
            // downstream has to consider a source without a series.
            let patches_url = k.patches_url.filter(|_| !patch_series.is_empty());
            let patches_ref = (!patch_series.is_empty()).then(|| {
                k.patches_ref
                    .clone()
                    .unwrap_or_else(|| crate::model::DEFAULT_PATCHES_REF.to_string())
            });
            Ok(ResolvedKernel::Compiled(ResolvedCompiledKernel {
                id: kernel_id,
                flavor: k.flavor,
                source: k.source,
                track: k.track,
                base_defconfig: k.base_defconfig,
                patch_series,
                patches_url,
                patches_ref,
                config_fragments,
                libre: k.libre,
            }))
        }
        KernelDef::Distro(k) => {
            // A feature's kernel contributions fail the same way the device's do, but
            // name the feature: the fix is to drop the capability from the recipe or
            // move to a compiled kernel, neither of which is a device-layer edit.
            if let Some((feature, what)) = crate::feature::first_contributing_kernel_input(features)
            {
                return Err(ConfigError::FeatureNeedsCompiledKernel {
                    feature: feature.to_string(),
                    kernel: kernel_id,
                    what,
                });
            }
            for (what, declared) in [
                ("device_dts", !device.device_dts.is_empty()),
                (
                    "device_config_fragments",
                    !device.device_config_fragments.is_empty(),
                ),
                (
                    "device_patch_series",
                    !device.device_patch_series.is_empty(),
                ),
                ("device_kmods", !device.device_kmods.is_empty()),
            ] {
                if declared {
                    return Err(ConfigError::DistroKernelCompilesNothing {
                        device: device_name.to_string(),
                        kernel: kernel_id,
                        what,
                    });
                }
            }
            Ok(ResolvedKernel::Distro(ResolvedDistroKernel {
                id: kernel_id,
                package: k.package,
            }))
        }
    }
}

/// Validate a device's loose device-tree sources against its `kernel_dtb`.
///
/// Two checks, both cheap and both fatal before any build work:
///  - **Shape**: every entry is a relative, `..`-free path to a `.dts` or `.dtsi`.
///    The engine joins these onto the config-root search path and copies the result
///    into the kernel tree, so an escaping path would smuggle in a foreign file.
///  - **Correspondence**: `kernel_dtb`'s basename is produced by one of the listed
///    `.dts` sources (`rockchip/board.dtb` ← `.../board.dts`). Without this a typo
///    yields a kernel that builds and then boots to a missing DTB.
///
/// An empty `device_dts` is the upstream-DTB case and imposes no constraint: the
/// kernel's own tree builds the board's DTB.
fn validate_device_dts(
    device_dts: &[String],
    kernel_dtb: &str,
    device_name: &str,
) -> Result<(), ConfigError> {
    let invalid = |path: &str, why| ConfigError::InvalidDeviceDts {
        device: device_name.to_string(),
        path: path.to_string(),
        why,
    };
    for entry in device_dts {
        let path = std::path::Path::new(entry);
        if entry.trim().is_empty() {
            return Err(invalid(entry, "the entry is empty"));
        }
        if path.is_absolute() {
            return Err(invalid(entry, "the path is absolute"));
        }
        if path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(invalid(entry, "the path escapes the config root via '..'"));
        }
        if !matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("dts" | "dtsi")
        ) {
            return Err(invalid(entry, "the file is not a .dts or .dtsi"));
        }
    }
    if device_dts.is_empty() {
        return Ok(());
    }
    // `kernel_dtb` is DT-output-dir-relative (`rockchip/board.dtb`); only its
    // basename can match a source file, whose own directory is a config-root layout
    // choice unrelated to the in-tree DT dir.
    let stem = std::path::Path::new(kernel_dtb)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let expected = format!("{stem}.dts");
    let built = device_dts
        .iter()
        .filter_map(|e| std::path::Path::new(e).file_name()?.to_str())
        .any(|name| name == expected);
    if !built {
        return Err(ConfigError::KernelDtbNotInDeviceDts {
            device: device_name.to_string(),
            kernel_dtb: kernel_dtb.to_string(),
            sources: device_dts.join(", "),
            expected,
        });
    }
    Ok(())
}

/// Load and validate each kmod a device lists, in declared order.
///
/// The name list is the device's; everything else comes from `kmods/<name>.toml`, so a
/// second board having the same chip lists it instead of copying its declaration. A
/// repeat in the list is rejected: one kmod is one build node, one deb, and one lock pin.
///
/// An empty list imposes no constraint — the board has no out-of-tree module.
fn resolve_kmods(
    root: &ConfigRoot,
    names: &[String],
    device_name: &str,
) -> Result<(Vec<ResolvedKmod>, Vec<crate::expect::ExpectationGroup>), ConfigError> {
    let mut seen = std::collections::BTreeSet::new();
    let mut resolved = Vec::with_capacity(names.len());
    // The kmods' selftest expectations, grouped per kmod in the device's order —
    // returned beside the resolved kmods (rather than contained in [`ResolvedKmod`])
    // because they join the build-wide expectation list, where every other layer's
    // groups live.
    let mut expectations = Vec::new();
    for name in names {
        if !seen.insert(name.as_str()) {
            return Err(ConfigError::DuplicateKmod {
                device: device_name.to_string(),
                kmod: name.clone(),
            });
        }
        let k = root.kmod(name)?;
        validate_kmod(&k, name)?;
        if !k.expect.is_empty() {
            expectations.push(crate::expect::ExpectationGroup {
                scope: crate::expect::ExpectScope::Kmod,
                name: name.clone(),
                expect: k.expect,
            });
        }
        resolved.push(ResolvedKmod {
            name: name.clone(),
            description: k.description,
            git: k.git,
            git_ref: k.git_ref,
            subdir: k.subdir,
            patch_dir: k.patch_dir,
            repo_patches: k.repo_patches,
            local_patches: k.local_patches,
            make_args: k.make_args,
            modules: k.modules,
            firmware: k.firmware,
        });
    }
    Ok((resolved, expectations))
}

/// Validate one out-of-tree module declaration (`kmods/<name>.toml`).
///
/// Every field must be safe to feed the build without escaping the trees it is joined
/// onto, and the kmod must name a well-formed package:
///  - **name**: dpkg-package-safe — it becomes `<name>-modules-<kver>` and the
///    `kmod:<name>` build/cache node.
///  - **git / ref**: non-empty (the exact commit is pinned in the lock).
///  - **subdir / patch_dir**: relative and `..`-free (the subdir feeds `make M=`).
///  - **repo_patches**: bare filenames under `patch_dir` (joined as `patch_dir/<file>`).
///  - **local_patches**: bare filenames under `kmods/<name>/patches/` (read along the
///    overlay search path like a fragment).
///  - **make_args**: a bare `KEY=VALUE` — no leading `-`, whitespace, or shell
///    metacharacters. The entry becomes one `make` argv word, and make reads a leading
///    `-` as an option (`-C`, `-f` would redirect the build at another tree).
///  - **modules**: bare `.ko` basenames.
fn validate_kmod(k: &KmodLayer, name: &str) -> Result<(), ConfigError> {
    let invalid = |why| ConfigError::InvalidKmod {
        kmod: name.to_string(),
        why,
    };
    // Relative, non-empty, `..`-free.
    let contained = |p: &str| -> Result<(), &'static str> {
        if p.trim().is_empty() {
            return Err("a path is empty");
        }
        let path = std::path::Path::new(p);
        if path.is_absolute() {
            return Err("a path is absolute");
        }
        if path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err("a path escapes the tree via '..'");
        }
        Ok(())
    };
    // A bare filename: non-empty, no separator, not a directory reference.
    let bare = |p: &str| -> Result<(), &'static str> {
        if p.trim().is_empty() {
            return Err("an entry is empty");
        }
        if p.contains('/') {
            return Err("an entry has a path separator (expected a bare filename)");
        }
        if p == "." || p == ".." {
            return Err("an entry is a directory reference");
        }
        Ok(())
    };
    let name_ok = name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '+' | '.'));
    if !name_ok {
        return Err(invalid(
            "the name is not dpkg-package-safe (lowercase alphanumeric plus '-', '+', '.', starting alphanumeric)",
        ));
    }
    if k.git.trim().is_empty() {
        return Err(invalid("the git url is empty"));
    }
    if k.git_ref.trim().is_empty() {
        return Err(invalid("the git ref is empty"));
    }
    contained(&k.subdir).map_err(invalid)?;
    contained(&k.patch_dir).map_err(invalid)?;
    for p in &k.repo_patches {
        bare(p).map_err(invalid)?;
    }
    // Bare like the repo's own: a local patch is looked up at `kmods/<name>/patches/<p>`,
    // so a separator would reach outside the kmod's own directory.
    for lp in &k.local_patches {
        bare(lp).map_err(invalid)?;
    }
    // Each entry goes into `make`'s argv verbatim, so it must read as a variable
    // assignment and nothing else. A leading `-` is refused for the same reason a
    // defconfig name is (see `reject_unsafe_make_target` in the engine): make parses
    // it as an option, and `-C`/`-f` redirect the build at another tree or makefile.
    // The shell metacharacters are refused because the value is also folded into
    // shell-quoted build scripts.
    for a in &k.make_args {
        let unsafe_arg = !a.contains('=')
            || a.starts_with('-')
            || a.chars().any(|c| {
                c.is_whitespace()
                    || matches!(
                        c,
                        ';' | '&' | '|' | '$' | '`' | '<' | '>' | '(' | ')' | '\'' | '"' | '\\'
                    )
            });
        if unsafe_arg {
            return Err(invalid(
                "a make_args entry is not a bare KEY=VALUE (no leading '-', whitespace, or shell metacharacters)",
            ));
        }
    }
    for m in &k.modules {
        bare(m).map_err(invalid)?;
    }
    if let Some(fw) = &k.firmware {
        // Both paths are joined under a build/rootfs root, so both must be relative
        // and `..`-free — the source under the fetched repo, the install under the deb.
        contained(&fw.subdir).map_err(invalid)?;
        contained(&fw.install).map_err(invalid)?;
    }
    Ok(())
}

/// Merge the SoC-layer rkbin defaults with the device overrides (device wins per
/// field) and validate the result: `tpl` is required where `ddr_init` is `rkbin` (a
/// missing or blank one is a [`ConfigError::MissingBlob`]), `bl32` stays optional, each is
/// a bare file name, and
/// `upstream` is required with a usable URL, ref and relative directory
/// ([`ConfigError::BadBlobUpstream`]), since the build fetches every blob from it. The
/// rkbin BL31 is [`resolve_bl31`]'s, since only the `rkbin` provider reads it.
///
/// Where `ddr_init` is `u-boot` the result has no `tpl`. A SoC default is then passed over,
/// since it serves the SoC's other boards, and a `tpl` the device itself names is a
/// [`ConfigError::InvalidField`], since nothing would read it.
fn resolve_rkbin(
    soc: &RkbinLayer,
    device: &RkbinLayer,
    ddr_init: DdrInit,
    device_name: &str,
) -> Result<Rkbin, ConfigError> {
    // A blank string counts as unset (filtered per side), so an empty device
    // override never masks a good SoC default; then device wins over SoC.
    let clean = |o: &Option<String>| o.clone().filter(|v| !v.trim().is_empty());
    let pick = |dev: &Option<String>, soc: &Option<String>| clean(dev).or_else(|| clean(soc));
    let require = |v: Option<String>, what: &str| {
        v.ok_or_else(|| ConfigError::MissingBlob {
            device: device_name.to_string(),
            what: what.into(),
        })
    };
    let upstream = device
        .upstream
        .clone()
        .or_else(|| soc.upstream.clone())
        .ok_or_else(|| ConfigError::BadBlobUpstream {
            device: device_name.to_string(),
            table: "rkbin.upstream",
            why: "no layer declares one, so there is nowhere to fetch the blobs from".into(),
        })?;
    validate_blob_upstream(&upstream, "rkbin.upstream", device_name)?;
    let tpl = match (ddr_init, clean(&device.tpl)) {
        (DdrInit::Rkbin, _) => {
            let tpl = require(pick(&device.tpl, &soc.tpl), "rkbin.tpl")?;
            validate_blob_name("rkbin.tpl", &tpl)?;
            Some(tpl)
        }
        (DdrInit::UBoot, None) => None,
        (DdrInit::UBoot, Some(tpl)) => {
            return Err(ConfigError::InvalidField {
                what: "rkbin.tpl",
                value: tpl,
                why: "the device sets ddr_init = \"u-boot\", so u-boot builds the TPL and \
                      nothing reads this one",
            })
        }
    };
    let bl32 = pick(&device.bl32, &soc.bl32);
    if let Some(bl32) = &bl32 {
        validate_blob_name("rkbin.bl32", bl32)?;
    }
    Ok(Rkbin {
        tpl,
        bl32,
        upstream,
    })
}

/// Refuse a blob, the key `what`, that is not a bare file name. It is joined onto the
/// upstream directory and the local blob cache, and its lock pin is read back under the
/// same rule.
fn validate_blob_name(what: &'static str, file: &str) -> Result<(), ConfigError> {
    if is_bare_file_name(file) {
        Ok(())
    } else {
        Err(ConfigError::InvalidField {
            what,
            value: file.to_string(),
            why: "must be a bare file name of [A-Za-z0-9._-]",
        })
    }
}

/// Refuse a blob repository the build could not fetch from: a non-empty `git` and `ref`,
/// neither option-like, and a `dir` relative to the repository root that never steps
/// through `.` or `..`. `table` is the TOML table in the error.
fn validate_blob_upstream(
    upstream: &BlobUpstream,
    table: &'static str,
    device_name: &str,
) -> Result<(), ConfigError> {
    let why = if upstream.git.trim().is_empty() || upstream.git.starts_with('-') {
        Some("its git URL is empty or begins with '-'")
    } else if upstream.git_ref.trim().is_empty() || upstream.git_ref.starts_with('-') {
        Some("its ref is empty or begins with '-'")
    } else if upstream.dir.is_empty() || upstream.dir.starts_with('/') {
        Some("its dir must be a path relative to the repository root")
    } else if upstream
        .dir
        .split('/')
        .any(|step| step == ".." || step == ".")
    {
        Some("its dir must not step through . or ..")
    } else {
        None
    };
    match why {
        Some(why) => Err(ConfigError::BadBlobUpstream {
            device: device_name.to_string(),
            table,
            why: why.into(),
        }),
        None => Ok(()),
    }
}

/// Resolve an `rpi-firmware` build's boot half: the boot method's geometry and
/// `config.txt` lines, and the SoC's GPU firmware.
///
/// Refused here: a `split` layout (the boot ROM reads the firmware from the same card
/// the rootfs is on, so there is no second medium), a BL31 or u-boot series selection
/// (the method builds neither), a boot volume or offset that is not a whole number of
/// MiB, a `config.txt` line [`validate_config_txt_line`] refuses, and a SoC that lists
/// no GPU firmware or lists it badly.
fn resolve_rpi_boot(
    l: &RpiFirmwareLayer,
    device: &DeviceLayer,
    soc: &SocLayer,
    point: &BootPoint,
) -> Result<ResolvedRpiBoot, ConfigError> {
    let device_name = point.device_name;
    reject_uboot_selections(device, BootMethod::RpiFirmware, point)?;
    if point.layout == Layout::Split {
        return Err(ConfigError::UnsupportedLayout {
            boot_method: BootMethod::RpiFirmware.as_str(),
            layout: point.layout.to_string(),
            why: "the boot ROM reads the firmware from the card the rootfs is on, so there \
                  is no separate bootloader medium to emit",
        });
    }
    const MIB: u64 = 1 << 20;
    for (what, value) in [
        ("partition_offset", &l.partition_offset),
        ("boot_size", &l.boot_size),
    ] {
        let bytes = crate::size::parse_size(value)?;
        if bytes == 0 || !bytes.is_multiple_of(MIB) {
            return Err(ConfigError::InvalidField {
                what,
                value: value.clone(),
                why: "must be a non-zero whole number of MiB",
            });
        }
    }
    for line in &l.config_txt {
        validate_config_txt_line(line)?;
    }
    let gpu = soc
        .gpu_firmware
        .as_ref()
        .ok_or(ConfigError::MissingBootField {
            device: device_name.to_string(),
            boot_method: BootMethod::RpiFirmware.as_str(),
            what: "a [gpu_firmware] table on its SoC layer",
        })?;
    validate_blob_upstream(&gpu.upstream, "gpu_firmware.upstream", device_name)?;
    if gpu.files.is_empty() {
        return Err(ConfigError::InvalidField {
            what: "gpu_firmware.files",
            value: "[]".into(),
            why: "names no file, so the boot volume would hold no firmware",
        });
    }
    for (i, file) in gpu.files.iter().enumerate() {
        if !is_bare_file_name(file) {
            return Err(ConfigError::InvalidField {
                what: "gpu_firmware.files",
                value: file.clone(),
                why: "must be a bare file name of [A-Za-z0-9._-]",
            });
        }
        if gpu.files[..i].contains(file) {
            return Err(ConfigError::InvalidField {
                what: "gpu_firmware.files",
                value: file.clone(),
                why: "is listed twice",
            });
        }
    }
    Ok(ResolvedRpiBoot {
        partition_offset: l.partition_offset.clone(),
        boot_size: l.boot_size.clone(),
        config_txt: l.config_txt.clone(),
        gpu_firmware: GpuFirmware {
            files: gpu.files.clone(),
            upstream: gpu.upstream.clone(),
        },
    })
}

/// The `config.txt` keys the `rpi-firmware` kernel hook writes itself, from the
/// installed kernel. An authored line setting one would contradict the hook's.
const RPI_HOOK_KEYS: &[&str] = &["kernel", "initramfs", "device_tree", "cmdline", "os_prefix"];

/// Refuse a `config.txt` line the kernel hook could not write as authored: it must be
/// one `key=value` directive whose key is a lowercase identifier and not one of
/// [`RPI_HOOK_KEYS`], and whose value is non-empty printable ASCII with no whitespace,
/// quote, `$`, backquote or backslash. The lines reach the hook through the
/// shell-sourced `/etc/boot2deb/board.conf`, so anything else is refused rather than
/// escaped.
fn validate_config_txt_line(line: &str) -> Result<(), ConfigError> {
    let bad = |why| {
        Err(ConfigError::InvalidField {
            what: "config_txt",
            value: line.to_string(),
            why,
        })
    };
    let Some((key, value)) = line.split_once('=') else {
        return bad("must be one key=value directive");
    };
    if key.is_empty()
        || !key
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    {
        return bad("must start with a key of lowercase letters, digits and _");
    }
    if RPI_HOOK_KEYS.contains(&key) {
        return bad("sets a key the kernel hook writes from the installed kernel");
    }
    if value.is_empty()
        || !value
            .chars()
            .all(|c| c.is_ascii_graphic() && !matches!(c, '"' | '\'' | '$' | '`' | '\\'))
    {
        return bad("must have a value of printable ASCII with no whitespace, quote, $, ` or \\");
    }
    Ok(())
}

/// Whether `name` is a bare file name: non-empty, drawn from `[A-Za-z0-9._-]`, not
/// starting with `-`, and not `.` or `..`.
fn is_bare_file_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// What [`resolve_bl31`] reads from the SoC and device layers.
struct Bl31Inputs<'a> {
    /// The SoC's `[rkbin]`, for its `atf` default.
    soc_rkbin: &'a RkbinLayer,
    /// The device's `[rkbin]`, whose `atf` wins over the SoC's.
    device_rkbin: &'a RkbinLayer,
    /// The SoC's `[tfa]`, when TF-A has a port for it.
    soc_tfa: Option<&'a TfaSource>,
    /// The device's `supported_bl31`, empty for `rkbin` alone.
    supported: &'a [Bl31Provider],
    /// The device's `default_bl31`.
    default: Option<Bl31Provider>,
}

/// Resolve the BL31 of a `rockchip-rkbin` build: the recipe or `--bl31` selection,
/// else the device's `default_bl31`, else `rkbin` for a device that lists no
/// providers. The selection must be in the device's `supported_bl31` (`rkbin` alone
/// when it lists none), and the provider's own inputs must be present:
///
/// - `rkbin` requires the merged `[rkbin].atf` (device wins over SoC), a
///   [`ConfigError::MissingBlob`] otherwise.
/// - `tfa` requires the SoC's `[tfa]`, with a non-empty `git`, a non-empty ref that
///   is not option-like, and a bare `[a-z0-9_]` `plat`, a
///   [`ConfigError::BadTfaSource`] otherwise.
///
/// The provider not selected may be absent, since nothing reads it.
fn resolve_bl31(
    inputs: &Bl31Inputs,
    device_name: &str,
    selected: Option<Bl31Provider>,
) -> Result<Bl31, ConfigError> {
    let supported = if inputs.supported.is_empty() {
        &[Bl31Provider::Rkbin][..]
    } else {
        inputs.supported
    };
    let provider = match selected.or(inputs.default) {
        Some(p) => p,
        None if inputs.supported.is_empty() => Bl31Provider::Rkbin,
        None => {
            return Err(ConfigError::MissingDefaultBl31 {
                device: device_name.to_string(),
            })
        }
    };
    if !supported.contains(&provider) {
        return Err(ConfigError::UnsupportedBl31 {
            device: device_name.to_string(),
            bl31: provider.to_string(),
            supported: join(supported),
        });
    }
    match provider {
        Bl31Provider::Rkbin => {
            let file = [&inputs.device_rkbin.atf, &inputs.soc_rkbin.atf]
                .into_iter()
                .flatten()
                .find(|v| !v.trim().is_empty())
                .cloned()
                .ok_or_else(|| ConfigError::MissingBlob {
                    device: device_name.to_string(),
                    what: "rkbin.atf".into(),
                })?;
            validate_blob_name("rkbin.atf", &file)?;
            Ok(Bl31::Rkbin { file })
        }
        Bl31Provider::Tfa => {
            let bad = |why: &str| ConfigError::BadTfaSource {
                device: device_name.to_string(),
                why: why.to_string(),
            };
            let src = inputs
                .soc_tfa
                .ok_or_else(|| bad("its SoC layer declares no [tfa] source"))?;
            if src.git.trim().is_empty() {
                return Err(bad("[tfa].git is empty"));
            }
            if src.git_ref.trim().is_empty() || src.git_ref.starts_with('-') {
                return Err(bad(
                    "[tfa].ref must be a non-empty ref that does not start with '-'",
                ));
            }
            let plat_ok = !src.plat.is_empty()
                && src
                    .plat
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
            if !plat_ok {
                return Err(bad("[tfa].plat must be a TF-A platform name of [a-z0-9_]"));
            }
            let path_ok = |p: &str| {
                !p.is_empty()
                    && !p.starts_with(['/', '-'])
                    && p.split('/').all(|step| !matches!(step, "" | "." | ".."))
                    && p.bytes().all(|b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'.')
                    })
            };
            if !src.submodules.iter().all(|p| path_ok(p)) {
                return Err(bad(
                    "each [tfa].submodules entry must be a relative path in the tree, \
                     not stepping through . or ..",
                ));
            }
            Ok(Bl31::Tfa(Box::new(src.clone())))
        }
    }
}

/// Refuse a BL31 or u-boot series selection under a boot method that builds no u-boot.
/// The device's own `default_bl31`, `default_uboot_series` and `ddr_init` count as
/// selections, since a board that boots only through such a method has nothing to default. A device that has
/// them for its `rockchip-rkbin` method and is resolved under another one is not refused
/// for them alone.
fn reject_uboot_selections(
    device: &DeviceLayer,
    boot_method: BootMethod,
    point: &BootPoint,
) -> Result<(), ConfigError> {
    let builds_uboot = device
        .supported_boot_methods
        .contains(&BootMethod::RockchipRkbin);
    let what = if point.bl31.is_some() {
        "bl31"
    } else if point.uboot_series.is_some() {
        "uboot_series"
    } else if device.default_bl31.is_some() && !builds_uboot {
        "default_bl31"
    } else if device.default_uboot_series.is_some() && !builds_uboot {
        "default_uboot_series"
    } else if device.ddr_init.is_some() && !builds_uboot {
        "ddr_init"
    } else {
        return Ok(());
    };
    Err(ConfigError::SelectionWithoutBootloader {
        device: point.device_name.to_string(),
        boot_method: boot_method.to_string(),
        what,
    })
}

/// Union the pre-built [`ExtraDeb`]s a build's layers and features pull from
/// outside the Debian mirror, keyed by sha256 — the content identity.
///
/// Two layers/features pulling byte-identical bytes (same sha256) collapse to one
/// entry, even if their locators differ, since moving identical bytes is not a new
/// deb. The entry keeps the first locator and goes to every target that any of them
/// lists. Each entry is validated (exactly one locator, lowercase-hex hash) as
/// it is seen, so a malformed pin fails at resolve. Order follows first appearance
/// across base → soc → boot-method → device → features.
fn merge_extra_debs(
    base: &BaseLayer,
    soc: &SocLayer,
    bm: &BootMethodLayer,
    device: &DeviceLayer,
    features: &[(String, crate::feature::Feature)],
) -> Result<Vec<ExtraDeb>, ConfigError> {
    let mut merged: Vec<ExtraDeb> = Vec::new();
    let mut absorb = |set: &[ExtraDeb]| -> Result<(), ConfigError> {
        for d in set {
            d.validate()?;
            match merged.iter_mut().find(|m| m.sha256 == d.sha256) {
                Some(kept) => {
                    for target in &d.targets {
                        if !kept.targets.contains(target) {
                            kept.targets.push(*target);
                        }
                    }
                }
                None => merged.push(d.clone()),
            }
        }
        Ok(())
    };
    absorb(&base.extra_debs)?;
    absorb(&soc.extra_debs)?;
    absorb(bm.extra_debs())?;
    absorb(&device.extra_debs)?;
    for (_, feat) in features {
        absorb(&feat.extra_debs)?;
    }
    Ok(merged)
}

/// The union of the selected features'
/// [`ffmpeg_libs`](crate::feature::Feature::ffmpeg_libs), de-duplicated by `flag` in
/// first-appearance order.
///
/// Features only: a prebuilt ffmpeg library is a property of a capability that was
/// selected, never of the silicon — the hardware layers decide which *userspace trees*
/// ffmpeg links, which is a different question.
///
/// De-duplicated by the flag rather than by the whole entry, because the flag is what
/// is passed to `./configure` and passing one twice is not a second library. Two entries
/// for one flag therefore have to agree on their `links`. The list is an ordered pair of
/// packages, so two different ones have no union, and keeping either would leave the
/// build root without a package the other feature needs.
fn merge_ffmpeg_libs(
    features: &[(String, crate::feature::Feature)],
) -> Result<Vec<crate::model::FfmpegLib>, ConfigError> {
    let mut merged: Vec<crate::model::FfmpegLib> = Vec::new();
    for (feat_name, feat) in features {
        for lib in &feat.ffmpeg_libs {
            match merged.iter().find(|m| m.flag == lib.flag) {
                Some(prior) if prior.links != lib.links => {
                    return Err(ConfigError::ConflictingFfmpegLib {
                        flag: lib.flag.clone(),
                        feature: feat_name.clone(),
                    })
                }
                Some(_) => {}
                None => merged.push(lib.clone()),
            }
        }
    }
    Ok(merged)
}

/// Union the selected features' apps in selection order, validating and normalizing
/// each one for the build's target `arch`.
///
/// Two features naming the same app is only allowed when they agree on it completely.
/// De-duplicating by name alone would silently drop the second declaration, so a build
/// that asked for one app at two different refs would get one of them with nothing
/// said. That is the same reasoning as the `extra_debs` sha256 de-duplication, applied
/// to a pin rather than to bytes. The comparison is made after normalization, so a
/// declaration that states the default patches ref agrees with one that omits it.
fn merge_apps(
    features: &[(String, crate::feature::Feature)],
    arch: Arch,
) -> Result<Vec<crate::model::App>, ConfigError> {
    let mut merged: Vec<crate::model::App> = Vec::new();
    for (feat_name, feat) in features {
        for app in &feat.apps {
            let app = check_app(app, feat_name, arch)?;
            match merged.iter().find(|a| a.name == app.name) {
                Some(prior) if *prior != app => {
                    return Err(ConfigError::ConflictingApp {
                        app: app.name.clone(),
                        feature: feat_name.clone(),
                    })
                }
                Some(_) => {}
                None => merged.push(app),
            }
        }
    }
    Ok(merged)
}

/// Reject an app declaration the build stage could not act on, and return it
/// normalized: the patches ref filled with its default when series are named, and
/// cleared when none are, so nothing downstream considers a ref without a series.
///
/// The name becomes a work directory, an artifact-cache node and a lock key, so it is
/// limited to a bare identifier for the same reason [`UserspaceTree::name`] is. The deb
/// name has to satisfy dpkg. Every other field the stage turns into a path, a URL or a
/// cache key is checked here, so a typo fails at `resolve` rather than mid-build.
fn check_app(
    app: &crate::model::App,
    feature: &str,
    arch: Arch,
) -> Result<crate::model::App, ConfigError> {
    let bad = |what: &'static str, value: &str, why| {
        Err(ConfigError::InvalidField {
            what,
            value: value.to_string(),
            why,
        })
    };
    if !is_bare_identifier(&app.name) {
        return bad(
            "app name",
            &app.name,
            "is not a bare identifier (lowercase letters, digits, `-` and `_`)",
        );
    }
    let deb_ok =
        app.deb
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
            && app.deb.chars().all(|c| {
                c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '+' | '.')
            });
    if !deb_ok {
        return bad(
            "app deb",
            &app.deb,
            "is not dpkg-package-safe (lowercase alphanumeric plus `-`, `+`, `.`, starting alphanumeric)",
        );
    }
    if app.git.is_empty() {
        return bad("app git", &app.git, "is empty");
    }
    if app.git_ref.is_empty() {
        return bad("app ref", &app.git_ref, "is empty");
    }
    if app.patch_series.iter().any(|s| s.is_empty()) {
        return bad("app patch series", "", "names an empty series");
    }
    if !app.patch_series.is_empty() && app.patches_url.is_none() {
        return Err(ConfigError::MissingAppPatchesUrl {
            app: app.name.clone(),
            feature: feature.to_string(),
            series: app.patch_series.join(", "),
        });
    }
    match &app.build {
        crate::model::AppBuild::DotnetDeb(d) => {
            if d.packaging.git.is_empty() {
                return bad("app packaging git", &d.packaging.git, "is empty");
            }
            if d.packaging.git_ref.is_empty() {
                return bad("app packaging ref", &d.packaging.git_ref, "is empty");
            }
            if !is_plain_relative_path(&d.source_dir) {
                return bad(
                    "app source_dir",
                    &d.source_dir,
                    "is not a relative path of plain components",
                );
            }
            if !is_plain_relative_path(&d.project) {
                return bad(
                    "app project",
                    &d.project,
                    "is not a relative path of plain components",
                );
            }
            let version_ok = d
                .sdk
                .version
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit())
                && d.sdk
                    .version
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'));
            if !version_ok {
                return bad(
                    "app sdk version",
                    &d.sdk.version,
                    "is not a .NET SDK release (digits, letters, `.` and `-`, starting with a digit)",
                );
            }
            if d.sdk.sha512.is_empty() {
                return bad("app sdk sha512", "", "names no build-host architecture");
            }
            for (host, hash) in &d.sdk.sha512 {
                if crate::model::dotnet_rid(host).is_none() {
                    return bad(
                        "app sdk sha512 host",
                        host,
                        "is not a Debian architecture .NET publishes an SDK for (amd64, arm64, armhf)",
                    );
                }
                if !crate::sources::is_sha512_hex(hash) {
                    return bad(
                        "app sdk sha512",
                        hash,
                        "is not 128 lowercase hex characters",
                    );
                }
            }
            if crate::model::dotnet_rid(arch.debian_arch()).is_none() {
                return Err(ConfigError::AppArchUnsupported {
                    app: app.name.clone(),
                    feature: feature.to_string(),
                    arch: arch.debian_arch().to_string(),
                });
            }
        }
    }
    let mut normalized = app.clone();
    normalized.patches_ref = (!app.patch_series.is_empty()).then(|| {
        app.patches_ref
            .clone()
            .unwrap_or_else(|| crate::model::DEFAULT_PATCHES_REF.to_string())
    });
    Ok(normalized)
}

/// A relative path made only of plain components: not empty, not absolute, and with
/// no `.` or `..` component. What a stage can join onto a tree it manages without the
/// result leaving that tree.
fn is_plain_relative_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && path
            .split('/')
            .all(|c| !c.is_empty() && c != "." && c != "..")
}

/// One field of the apt one-line source format: non-empty printable ASCII with
/// no whitespace and no `[`/`]` — whitespace separates the line's positional
/// fields and the brackets delimit its option block, so either would be parsed
/// as structure, not content.
fn apt_line_token(v: &str) -> bool {
    !v.is_empty()
        && v.chars()
            .all(|c| c.is_ascii_graphic() && c != '[' && c != ']')
}

/// A portable file-name stem: non-empty, drawn from `[A-Za-z0-9._-]`, and not a
/// directory reference. The character set excludes every path separator, so a value
/// that passes is a *basename* — it is a file inside whichever directory the
/// consumer joins it onto and cannot climb out of one.
fn apt_file_stem(v: &str) -> bool {
    !v.is_empty()
        && v != "."
        && v != ".."
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

/// Validate a feature's [`AptSource`] against the one-line source grammar the
/// bootstrap renders it into: every field a clean token, the URI http(s) (any other
/// transport would sidestep the mirror trust model), and at least one component
/// unless the suite is an exact path (ends in `/`).
///
/// `name` and `signed_by` follow the stricter [`apt_file_stem`] instead,
/// because each becomes a *file name* rather than a line field:
///
///  - `name` is the dedup key here and the `sources.list.d/<name>.list` and
///    `<name>.gpg` stem in the finished rootfs. Holding it to the portable stem set
///    is what makes the dedup key and the file name the same string: any looser set
///    would need a sanitizing map on the way to disk, and a map that is not injective
///    lets two names this function accepted as distinct land on one file.
///  - `signed_by` is joined onto the vendored keyring directory to find the repo's
///    trust anchor, so a value containing `/` or `..` would choose a key from outside
///    the set a reviewer vetted.
fn validate_apt_source(feature: &str, src: &AptSource) -> Result<(), ConfigError> {
    let bad = |field: &'static str, value: &str| ConfigError::AptSourceBadField {
        feature: feature.to_string(),
        name: src.name.clone(),
        field,
        value: value.to_string(),
    };
    if !apt_file_stem(&src.name) {
        return Err(bad("name", &src.name));
    }
    if !apt_line_token(&src.uri)
        || !(src.uri.starts_with("https://") || src.uri.starts_with("http://"))
    {
        return Err(bad("uri", &src.uri));
    }
    if !apt_line_token(&src.suite) {
        return Err(bad("suite", &src.suite));
    }
    if src.components.is_empty() && !src.suite.ends_with('/') {
        return Err(bad("components", "(empty)"));
    }
    for component in &src.components {
        if !apt_line_token(component) {
            return Err(bad("components", component));
        }
    }
    if !apt_file_stem(&src.signed_by) {
        return Err(bad("signed_by", &src.signed_by));
    }
    Ok(())
}

/// Union the selected features' [`AptSource`]s, keyed by `name`. Each source is
/// validated against the apt line grammar first ([`validate_apt_source`]).
/// Two features may legitimately reference the same repo — those
/// collapse to one entry — but a same-name pair with different settings is
/// [`ConfigError::ConflictingAptSource`], since the bootstrap solve could not tell
/// which repo to activate. Order follows first appearance across the feature list.
///
/// Keying on the raw `name` is sound because validation already limits it to the
/// portable file-name stem the rootfs writes it as: the dedup key here and the
/// `sources.list.d` entry there are the same string, so two names that merge into one
/// file cannot pass as distinct repositories.
fn merge_apt_sources(
    features: &[(String, crate::feature::Feature)],
) -> Result<Vec<AptSource>, ConfigError> {
    let mut merged: Vec<(String, AptSource)> = Vec::new();
    for (feat_name, feat) in features {
        for src in &feat.apt_sources {
            validate_apt_source(feat_name, src)?;
            if let Some((owner, existing)) = merged.iter().find(|(_, s)| s.name == src.name) {
                if existing != src {
                    return Err(ConfigError::ConflictingAptSource {
                        feature: owner.clone(),
                        other: feat_name.clone(),
                        name: src.name.clone(),
                    });
                }
                // Identical duplicate — already present, skip.
            } else {
                merged.push((feat_name.clone(), src.clone()));
            }
        }
    }
    Ok(merged.into_iter().map(|(_, s)| s).collect())
}

/// Resolve a [build reference](crate::buildpoint::BuildPoint::reference). Recipe
/// fields are the base axes, and `cli` overrides win.
///
/// The reference is a recipe name, optionally containing a `+`-separated feature
/// suffix. A suffix replaces the recipe's own `features` list the same way
/// `--feature` does. So `turing-rk1/forky+jellyfin` resolves the `turing-rk1/forky`
/// axes with `jellyfin` as the feature selection.
///
/// An explicit `cli.features` still wins over both. A caller that already parsed the
/// reference into a [`BuildPoint`](crate::buildpoint::BuildPoint) and passed its
/// selection through `cli` therefore gets the same answer.
pub fn resolve_recipe(
    root: &ConfigRoot,
    reference: &str,
    cli: &Overrides,
) -> Result<ResolvedBuild, ConfigError> {
    let point = crate::buildpoint::BuildPoint::parse(reference)?;
    let recipe = root.recipe(point.recipe())?;
    ensure_own_artifact_name(root, point.recipe())?;
    // Whether the feature selection about to be resolved is the recipe's own. A `+feat`
    // variant reference and an explicit `--feature` both replace it wholesale, and the
    // recipe's `[support]` claim describes the point it authored, not either of those —
    // so the redistributability gate below applies to the authored form alone.
    let authored_features = cli.features.is_none() && point.feature_override().is_none();
    let merged = Overrides {
        deliverable: recipe.deliverable,
        kernel: cli.kernel.clone().or(recipe.kernel),
        uboot_series: cli.uboot_series.clone().or(recipe.uboot_series),
        bl31: cli.bl31.or(recipe.bl31),
        suite: cli.suite.clone().or(recipe.suite),
        initramfs_generator: cli.initramfs_generator.or(recipe.initramfs_generator),
        layout: cli.layout.or(recipe.layout),
        loader: cli.loader.or(recipe.loader),
        boot_method: cli.boot_method,
        board: cli.board.clone().or(recipe.board),
        features: cli
            .features
            .clone()
            .or_else(|| point.feature_override())
            .or_else(|| (!recipe.features.is_empty()).then_some(recipe.features)),
        image_size: cli.image_size.clone().or(recipe.image_size),
        locale: cli.locale.clone().or(recipe.locale),
        locales_generate: cli.locales_generate.clone().or(recipe.locales_generate),
        timezone: cli.timezone.clone().or(recipe.timezone),
        ntp_servers: cli.ntp_servers.clone().or(recipe.ntp_servers),
        keymap: cli.keymap.clone().or(recipe.keymap),
        sudo: cli.sudo.or(recipe.sudo),
        first_boot_password: cli.first_boot_password.or(recipe.first_boot_password),
        first_boot_password_length: cli
            .first_boot_password_length
            .or(recipe.first_boot_password_length),
        first_boot_password_hash: cli
            .first_boot_password_hash
            .clone()
            .or(recipe.first_boot_password_hash),
        first_boot_password_expire: cli
            .first_boot_password_expire
            .or(recipe.first_boot_password_expire),
        ssh_authorized_keys: cli
            .ssh_authorized_keys
            .clone()
            .or(recipe.ssh_authorized_keys),
        groups: cli.groups.clone().or(recipe.groups),
    };
    let mut build = resolve_device(root, &recipe.device, &merged)?;
    match build.image.as_mut() {
        // Data volumes are recipe-only: no CLI flag and no device default, because
        // whether a board's second slot is populated is a property of the deployment
        // this recipe describes. Validated here rather than in `resolve_device` since
        // the errors name the recipe.
        Some(image) => {
            crate::datavolume::validate_all(&recipe.data_volumes)?;
            let has_feature = image
                .features
                .iter()
                .any(|f| f == crate::datavolume::FEATURE);
            match (has_feature, recipe.data_volumes.is_empty()) {
                // The hook without anything to act on, or declarations with nothing to
                // act on them. Either half alone is inert, and silently ignoring it
                // would give a board that comes up without the disk the recipe says it
                // has.
                (true, true) => {
                    return Err(ConfigError::DataVolumeFeatureMismatch {
                        recipe: reference.to_string(),
                        problem: format!(
                            "selects the '{}' feature but declares no [[data_volumes]]",
                            crate::datavolume::FEATURE
                        ),
                    })
                }
                (false, false) => {
                    return Err(ConfigError::DataVolumeFeatureMismatch {
                        recipe: reference.to_string(),
                        problem: format!(
                            "declares [[data_volumes]] but does not select the '{}' feature",
                            crate::datavolume::FEATURE
                        ),
                    })
                }
                _ => {}
            }
            image.data_volumes = recipe.data_volumes;
            image.selftest_on_boot = recipe.selftest_on_boot;
        }
        // A u-boot recipe has no image axis, so a recipe key that describes one names
        // something this build does not have. Refused rather than assigned to a value
        // nothing reads — the same rule `reject_rootfs_overrides` applies to the flags.
        None => {
            for (key, declared) in [
                ("data_volumes", !recipe.data_volumes.is_empty()),
                ("selftest_on_boot", recipe.selftest_on_boot),
            ] {
                if declared {
                    return Err(ConfigError::OverrideNotApplicable {
                        device: recipe.device.clone(),
                        flag: key,
                    });
                }
            }
        }
    }
    // A claim says a configuration is fit to publish; the nonfree FFmpeg flavor may
    // not be published at all. Rejecting the pair is what keeps "only the free build
    // ships" a property of the config tree rather than something a reviewer has to
    // remember — the shipped tree authors no nonfree recipe, and this is what stops one
    // from being added with a claim attached.
    if let (true, Some(image), Some(_claim)) = (authored_features, &build.image, &recipe.support) {
        if image.ffmpeg_nonfree {
            // Re-read the selection to name the culprit: an error message that says
            // only "some feature" leaves the reader to find it. Error path only.
            let feature = image
                .features
                .iter()
                .find(|f| root.feature(f).is_ok_and(|f| f.ffmpeg_nonfree))
                .cloned()
                .unwrap_or_else(|| "an ffmpeg_nonfree feature".to_string());
            return Err(ConfigError::NonfreeSupportClaim {
                recipe: point.recipe().to_string(),
                feature,
            });
        }
    }
    // The build point's own caveats, after the hardware's: a recipe states what *this
    // point* does not do, which is the narrowest scope and so the last a reader meets.
    // De-duplicated against what the layers already said, so a recipe restating an
    // inherited limitation does not print it twice.
    for text in recipe.support.iter().flat_map(|s| &s.caveats) {
        if !build.caveats.iter().any(|c| &c.text == text) {
            build.caveats.push(Caveat {
                text: text.clone(),
                scope: CaveatScope::Recipe,
            });
        }
    }
    Ok(build)
}

/// Refuse a recipe whose artifacts another recipe of the tree would publish under the
/// same names.
///
/// [`artifact_stem`](crate::buildpoint::BuildPoint::artifact_stem) flattens the `/` of a
/// reference to `-`, so `a/b-c` and `a-b/c` give one stem. A variant's stem is its
/// recipe's and a `+` suffix, so comparing the recipes covers every point.
///
/// The scan reads only directory listings, which decide whether this build resolves and
/// never what it builds, so it is not recorded as an input.
fn ensure_own_artifact_name(root: &ConfigRoot, recipe: &str) -> Result<(), ConfigError> {
    let stem = |name: &str| name.replace('/', "-");
    let recipes = root.unprobed(|| root.list_recipes())?;
    match recipes
        .into_iter()
        .find(|other| other != recipe && stem(other) == stem(recipe))
    {
        Some(other) => Err(ConfigError::ArtifactNameCollision {
            recipe: recipe.to_string(),
            other,
            stem: stem(recipe),
        }),
        None => Ok(()),
    }
}

/// `hardware` extended with each selected feature's caveats, tagged
/// [`CaveatScope::Feature`] and de-duplicated by text against what is already there.
///
/// Between the hardware's and the recipe's because that is where a capability sits:
/// its limits hold only where it is selected, so they are narrower than the
/// silicon's, and they hold in every recipe that selects it, so they are wider than
/// a recipe's. Features keep the recipe's order, so a reader meets them in the order
/// the recipe names them. De-duplication keeps the wider tag, as it does for the
/// hardware pair — a feature restating a SoC limitation stays the SoC's.
fn feature_caveats(
    mut hardware: Vec<Caveat>,
    features: &[(String, crate::Feature)],
) -> Vec<Caveat> {
    for (_, feat) in features {
        for text in &feat.caveats {
            if !hardware.iter().any(|c| &c.text == text) {
                hardware.push(Caveat {
                    text: text.clone(),
                    scope: CaveatScope::Feature,
                });
            }
        }
    }
    hardware
}

/// The hardware half of a build point's caveats: the SoC's then the board's, each
/// tagged with the layer that stated it, de-duplicated by text in first-appearance
/// order.
///
/// Silicon first because it constrains the most: a reader meets the limitation that
/// is true of every board on the part before the one that is true of this board alone.
/// First-appearance de-duplication is what makes that ordering matter — a board
/// restating a SoC caveat keeps the SoC's tag, which is the wider and so the truer
/// of the two.
///
/// This is the whole of a u-boot deliverable's caveats: the silicon and the board still
/// constrain the firmware they boot, and there is no feature or recipe half to add.
fn hardware_caveats(soc: &[String], device: &[String]) -> Vec<Caveat> {
    let mut out: Vec<Caveat> = Vec::new();
    let tagged = soc
        .iter()
        .map(|c| (c, CaveatScope::Soc))
        .chain(device.iter().map(|c| (c, CaveatScope::Device)));
    for (text, scope) in tagged {
        if !out.iter().any(|c| &c.text == text) {
            out.push(Caveat {
                text: text.clone(),
                scope,
            });
        }
    }
    out
}

/// Appends the names of `src` not already taken, preserving order.
///
/// The exclude set's counterpart to [`extend_unique`]. Plain names because an exclude is
/// plain names — see [`SocLayer::exclude`](crate::model::SocLayer::exclude) for why a
/// subtraction needs no suite condition.
fn extend_names(
    acc: &mut Vec<String>,
    seen: &mut std::collections::HashSet<String>,
    src: &[String],
) {
    for name in src {
        if seen.insert(name.clone()) {
            acc.push(name.clone());
        }
    }
}

/// The build a package entry's condition is decided against: the distro layer and
/// suite it resolved to, and the distro layers the tree defines, which a `distros`
/// condition must name.
struct PackageFilter<'a> {
    distro: &'a str,
    suite: &'a str,
    known_distros: &'a [String],
}

/// Appends the entries of `src` that apply to the build `filter` describes, skipping
/// names already taken.
///
/// De-duplication is by name across every layer, so a package two layers both name is
/// installed once and keeps the earlier layer's position. A conditional entry that does
/// not apply is skipped without reserving its name, which is what lets a rename be
/// written as two entries over disjoint suites: on any one build exactly one of them
/// applies, and the other never occupies the slot.
///
/// `layer` is the file an entry came from, for the failure a malformed one raises.
fn extend_unique(
    acc: &mut Vec<String>,
    seen: &mut std::collections::HashSet<String>,
    src: &[PackageEntry],
    filter: &PackageFilter,
    layer: &str,
) -> Result<(), ConfigError> {
    for entry in src {
        entry.validate(layer)?;
        for distro in entry.distros().unwrap_or_default() {
            if !filter.known_distros.contains(distro) {
                return Err(ConfigError::UnknownPackageDistro {
                    package: entry.name().to_string(),
                    layer: layer.to_string(),
                    distro: distro.clone(),
                    known: filter.known_distros.join(", "),
                });
            }
        }
        if !entry.applies_to(filter.distro, filter.suite) {
            continue;
        }
        if seen.insert(entry.name().to_string()) {
            acc.push(entry.name().to_string());
        }
    }
    Ok(())
}

fn join<T: std::fmt::Display>(items: &[T]) -> String {
    items
        .iter()
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Reject any override that sets an axis a u-boot-only deliverable does not have.
///
/// The bootloader is the whole artifact: no kernel is compiled, no suite is
/// bootstrapped, no image is assembled. So the kernel, rootfs, and image axes have
/// nothing to act on, and accepting one would be indistinguishable from acting on it.
/// The axes that *do* survive — `layout`, `boot_method`, `uboot_series` — are passed to
/// [`resolve_boot`] and are validated there like any other build's.
///
/// **Why the type split does not remove this.** [`ResolvedImage`] makes the *result*
/// shape-correct — a u-boot build contains no field these flags would set — but an
/// [`Overrides`] is assembled from CLI flags and a recipe before the deliverable is
/// known, so it can always contain one. The rejection is a check on user input, not an
/// invariant of the model, and it stays a table because that is what a list of flag
/// names is.
///
/// Checked in flag order so the first-reported error is stable.
fn reject_rootfs_overrides(device_name: &str, overrides: &Overrides) -> Result<(), ConfigError> {
    let inapplicable: [(&'static str, bool); 18] = [
        ("--kernel", overrides.kernel.is_some()),
        ("--suite", overrides.suite.is_some()),
        // Recipe-only, so named as the key that sets it.
        (
            "initramfs_generator",
            overrides.initramfs_generator.is_some(),
        ),
        ("--feature", overrides.features.is_some()),
        ("--loader", overrides.loader.is_some()),
        ("--image-size", overrides.image_size.is_some()),
        ("--locale", overrides.locale.is_some()),
        ("--locale-gen", overrides.locales_generate.is_some()),
        ("--timezone", overrides.timezone.is_some()),
        ("--ntp-server", overrides.ntp_servers.is_some()),
        ("--keymap", overrides.keymap.is_some()),
        ("--sudo", overrides.sudo.is_some()),
        (
            "--password-length",
            overrides.first_boot_password_length.is_some(),
        ),
        // The password's source, hash and expiry have no flag: recipe keys.
        (
            "first_boot_password",
            overrides.first_boot_password.is_some(),
        ),
        (
            "first_boot_password_hash",
            overrides.first_boot_password_hash.is_some(),
        ),
        (
            "first_boot_password_expire",
            overrides.first_boot_password_expire.is_some(),
        ),
        // No flag sets this one, so it is named as the recipe key that does.
        (
            "ssh_authorized_keys",
            overrides.ssh_authorized_keys.is_some(),
        ),
        // Likewise recipe-only.
        ("groups", overrides.groups.is_some()),
    ];
    match inapplicable.iter().find(|(_, set)| *set) {
        Some((flag, _)) => Err(ConfigError::OverrideNotApplicable {
            device: device_name.to_string(),
            flag,
        }),
        None => Ok(()),
    }
}

/// Check a well-formed suite against the device's declared
/// [`supported_suites`](crate::model::DeviceLayer::supported_suites).
///
/// The list is validated on the way through rather than at load time, because a
/// contradictory list only matters for a build that resolves a suite: a
/// `deliverable = "uboot"` recipe never gets here, and refusing to *load* the
/// device would take its bootloader recipes down with it.
///
/// Pure, so it is unit-testable.
fn check_suite_supported(
    device_name: &str,
    supported: &[String],
    suite: &str,
) -> Result<(), ConfigError> {
    let wildcard = supported.iter().any(|s| s == ANY_SUITE);
    if supported.is_empty() {
        return Err(ConfigError::NoSupportedSuites {
            device: device_name.to_string(),
        });
    }
    if wildcard && supported.len() > 1 {
        return Err(ConfigError::SuiteWildcardMixed {
            device: device_name.to_string(),
            supported: supported.join(", "),
        });
    }
    if wildcard || supported.iter().any(|s| s == suite) {
        Ok(())
    } else {
        Err(ConfigError::UnsupportedSuite {
            device: device_name.to_string(),
            suite: suite.to_string(),
            supported: supported.join(", "),
        })
    }
}

/// Resolve the localization axis: the system locale, the locales generated into the
/// image, the timezone, and the console keymap.
///
/// The three system-wide values default at the **base** layer (they are distro policy,
/// not hardware) while the keymap defaults at the **device** layer (whether a console
/// keymap means anything is a property of the board); a recipe or CLI flag overrides
/// any of them.
///
/// The one invariant worth stating: the resolved `locale` is *always* generated. It
/// leads the generated set unconditionally, so `LANG` can never name a locale the
/// image lacks — the failure that makes a shell print `Setting locale failed` on every
/// login.
///
/// It leads the set even when glibc would include it anyway (`C.UTF-8` is built into
/// `libc-bin` and needs no `locale-gen` line to *work*). That is not redundant: the
/// `locales` package builds the choice list `dpkg-reconfigure locales` offers for the
/// default locale out of `/etc/locale.gen`, so a system locale missing from that file
/// is a system locale the user cannot see or re-select on the running board.
fn resolve_l10n(
    base: &BaseLayer,
    device: &DeviceLayer,
    overrides: &Overrides,
) -> Result<(String, Vec<String>, String, Option<Keymap>), ConfigError> {
    let locale = overrides
        .locale
        .clone()
        .unwrap_or_else(|| base.locale.clone());
    validate_locale(&locale)?;

    let extras = overrides
        .locales_generate
        .clone()
        .unwrap_or_else(|| base.locales_generate.clone());

    // The system locale leads the generated set, then the configured extras.
    let mut locales_generate = vec![locale.clone()];
    let mut seen = std::collections::HashSet::from([locale.clone()]);
    for extra in &extras {
        validate_locale(extra)?;
        if seen.insert(extra.clone()) {
            locales_generate.push(extra.clone());
        }
    }

    let timezone = overrides
        .timezone
        .clone()
        .unwrap_or_else(|| base.timezone.clone());
    validate_timezone(&timezone)?;

    let keymap = overrides.keymap.clone().or_else(|| device.keymap.clone());
    if let Some(k) = &keymap {
        validate_keymap(k)?;
    }

    Ok((locale, locales_generate, timezone, keymap))
}

/// The resolved account axis: what [`resolve_account`] returns.
///
/// A struct rather than a tuple because all three parts are about one thing — how the
/// finished image is reached — and a caller destructuring three same-shaped values
/// positionally is a swap waiting to happen.
struct Account {
    /// What `sudo` asks of the default account.
    sudo: SudoPolicy,
    /// The first-boot password, its source complete and validated.
    first_boot_password: FirstBootPassword,
    /// Authorized `authorized_keys` lines, each validated, in config order.
    authorized_keys: Vec<String>,
    /// Supplementary group names, each validated, in config order, de-duplicated.
    groups: Vec<String>,
}

/// Resolve the account axis: the sudo policy, the first-boot password, the SSH keys
/// authorized for the default account, and its supplementary groups.
///
/// The first three default at the **base** layer — they are distro/security policy, not
/// properties of a board, and a board has no opinion about who its operator is. A
/// recipe or CLI flag overrides any of them.
///
/// The groups are the exception, and deliberately: a group name is the account's access
/// to a *device*, so the hardware layers contribute to it the way they contribute
/// packages — base ∪ soc ∪ boot-method ∪ device, in merge order. `audio` sits on the
/// SoC layers that also ship the sound stack, which is what keeps the two facts from
/// drifting apart. A recipe's `groups` still replaces the whole resolved set, so a
/// recipe can withhold access a layer would grant.
///
/// Every part is validated here rather than at the point of use, because each failure
/// is silent on the finished image: a malformed key is one `sshd` skips into its own
/// log, a too-short password looks exactly like a long one from the outside, and a
/// mangled supplied hash is a password nobody can type. The
/// keys keep config order — `authorized_keys` is a list `sshd` walks, and preserving
/// the authored order keeps the file a readable statement of who was granted access.
fn resolve_account(
    base: &BaseLayer,
    soc: &SocLayer,
    bm: &BootMethodLayer,
    device: &DeviceLayer,
    overrides: &Overrides,
) -> Result<Account, ConfigError> {
    let sudo = overrides.sudo.unwrap_or(base.sudo);
    let authorized_keys = overrides
        .ssh_authorized_keys
        .clone()
        .unwrap_or_else(|| base.ssh_authorized_keys.clone());
    for (i, key) in authorized_keys.iter().enumerate() {
        if let Err(why) = crate::authkeys::check_authorized_key(key) {
            return Err(ConfigError::InvalidAuthorizedKey {
                // 1-based: the entry's only name is where it sits in the authored list,
                // and that list reads as a first, second, third in the file.
                index: i + 1,
                value: key.clone(),
                why,
            });
        }
    }

    let first_boot_password =
        resolve_first_boot_password(base, overrides, !authorized_keys.is_empty())?;

    // A recipe replaces the whole resolved set; otherwise every hardware layer
    // contributes, in the same order the package merge uses. De-duplicated because
    // the list becomes one comma-separated `usermod -aG` argument, where a repeated
    // name is noise in a build log rather than an error worth failing on; order is
    // the authored one, first mention winning.
    let sources: Vec<&[String]> = match &overrides.groups {
        Some(replacement) => vec![replacement],
        None => vec![&base.groups, &soc.groups, bm.groups(), &device.groups],
    };
    let mut groups: Vec<String> = Vec::new();
    for group in sources.into_iter().flatten() {
        check_group_name(group)?;
        if !groups.contains(group) {
            groups.push(group.clone());
        }
    }

    Ok(Account {
        sudo,
        first_boot_password,
        authorized_keys,
        groups,
    })
}

/// Resolve the first-boot password: the source the selector picks, with the one input
/// that source reads, and the expiry.
///
/// A generated source reads the length and checks its range. A supplied one reads the
/// hash and checks its shape; a length set for it is refused, since nothing is drawn.
/// Each source ignores the other's input, so a hash an overlay supplies never gets to a
/// point that returns to `generated`, and the base layer's default length never stands in
/// the way of a supplied hash.
///
/// The password expires when the config says so and the point authorizes no SSH key
/// (`authorizes_a_key`). An expired password stops a login by key as well: PAM asks for the
/// current password and a new one before any command runs, so `ssh board command` fails.
fn resolve_first_boot_password(
    base: &BaseLayer,
    overrides: &Overrides,
    authorizes_a_key: bool,
) -> Result<FirstBootPassword, ConfigError> {
    let source = match overrides
        .first_boot_password
        .unwrap_or(base.first_boot_password)
    {
        PasswordSourceKind::Generated => {
            let length = overrides
                .first_boot_password_length
                .unwrap_or(base.first_boot_password_length);
            if !(MIN_PASSWORD_LENGTH..=MAX_PASSWORD_LENGTH).contains(&length) {
                return Err(ConfigError::InvalidPasswordLength {
                    value: length as u32,
                    min: MIN_PASSWORD_LENGTH as u32,
                    max: MAX_PASSWORD_LENGTH as u32,
                    default: DEFAULT_PASSWORD_LENGTH as u32,
                });
            }
            PasswordSource::Generated { length }
        }
        PasswordSourceKind::Supplied => {
            if overrides.first_boot_password_length.is_some() {
                return Err(ConfigError::PasswordLengthNotApplicable);
            }
            let text = overrides
                .first_boot_password_hash
                .as_deref()
                .or(base.first_boot_password_hash.as_deref())
                .ok_or(ConfigError::MissingPasswordHash)?;
            PasswordSource::Supplied {
                hash: crate::crypthash::CryptHash::parse(text)
                    .map_err(|why| ConfigError::InvalidPasswordHash { why })?,
            }
        }
    };
    Ok(FirstBootPassword {
        source,
        expire: !authorizes_a_key
            && overrides
                .first_boot_password_expire
                .unwrap_or(base.first_boot_password_expire),
    })
}

/// The modules the initramfs must contain: the SoC layer's list, then the device's, in
/// authored order.
///
/// The device list already contains its whole `extends` lineage, accumulated base-most
/// first by the loader. Each name is checked by
/// [`check_module_name`](crate::initramfs::check_module_name), and a name a later
/// layer restates, in either spelling of `-` and `_`, keeps its first position and
/// spelling.
fn resolve_initramfs_modules(
    soc: &InitramfsLayer,
    device: &InitramfsLayer,
) -> Result<Vec<String>, ConfigError> {
    let mut modules = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for name in soc.modules.iter().chain(&device.modules) {
        crate::initramfs::check_module_name(name)?;
        if seen.insert(crate::initramfs::module_key(name)) {
            modules.push(name.clone());
        }
    }
    Ok(modules)
}

/// Reject a supplementary-group name `usermod` could not act on.
///
/// The resolved list is passed to the target-side customize program as one
/// comma-separated environment value, and `usermod -aG` splits it on commas. A name
/// containing a comma would silently become two names. One containing whitespace would be
/// a name no `/etc/group` line can hold.
///
/// The rest of the rule is Debian's own `NAME_REGEX` from `adduser.conf`. A name
/// starts with a lowercase letter or underscore, then takes lowercase letters, digits,
/// underscores and hyphens.
///
/// Whether the group *exists* is not checked here. Resolution is pure and cannot know
/// what the target's packages will create. The customize program runs under `set -e`,
/// so a name no package provides fails the build there, loudly. That is the right
/// outcome for what is always a typo.
pub fn check_group_name(group: &str) -> Result<(), ConfigError> {
    let bad = |why| {
        Err(ConfigError::InvalidField {
            what: "group",
            value: group.to_string(),
            why,
        })
    };
    if group.is_empty() {
        return bad("empty");
    }
    if group.len() > 32 {
        return bad("longer than the 32 characters a group name may have");
    }
    if !group.starts_with(|c: char| c.is_ascii_lowercase() || c == '_') {
        return bad("does not start with a lowercase letter or an underscore");
    }
    if let Some(c) = group
        .chars()
        .find(|c| !(c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_' || *c == '-'))
    {
        return match c {
            ',' => bad("contains a comma, which `usermod -aG` would read as two groups"),
            _ => bad("contains a character a group name may not hold (lowercase letters, digits, `_` and `-` only)"),
        };
    }
    Ok(())
}

/// Reject a locale `locale-gen` could not act on, or that would not survive the two
/// files it is written to.
///
/// The name becomes a `LANG=` value in `/etc/locale.conf` (shell-sourced by `pam_env`)
/// and the left half of an `/etc/locale.gen` line, so it must be a bare locale name —
/// and it must contain a codeset, since `locale-gen` is given `<name> <codeset>` pairs
/// and there is nowhere else for that half to come from. This is a UTF-8-era
/// constraint on the *build-time* setting only: a legacy 8-bit locale is still one
/// `dpkg-reconfigure locales` away on the running image.
fn validate_locale(locale: &str) -> Result<(), ConfigError> {
    if locale.is_empty() {
        return Err(ConfigError::InvalidField {
            what: "locale",
            value: locale.to_string(),
            why: "empty",
        });
    }
    if !locale
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@'))
    {
        return Err(ConfigError::InvalidField {
            what: "locale",
            value: locale.to_string(),
            why: "must be a bare locale name ([A-Za-z0-9._-@], e.g. 'en_US.UTF-8')",
        });
    }
    if crate::model::locale_codeset(locale).is_none() {
        return Err(ConfigError::InvalidField {
            what: "locale",
            value: locale.to_string(),
            why: "has no codeset — locale-gen needs one (write 'de_DE.UTF-8', not 'de_DE')",
        });
    }
    Ok(())
}

/// Reject a timezone that is not a `tzdata` zone name.
///
/// It becomes the target of the `/etc/localtime` symlink under `/usr/share/zoneinfo/`,
/// so a `..` or a leading `/` would aim the system clock at an arbitrary file outside
/// the zone database. Shape only — whether the zone *exists* is a fact about the
/// target's `tzdata`, which the rootfs stage checks in the chroot.
fn validate_timezone(tz: &str) -> Result<(), ConfigError> {
    if tz.is_empty() {
        return Err(ConfigError::InvalidField {
            what: "timezone",
            value: tz.to_string(),
            why: "empty",
        });
    }
    if tz.starts_with('/') || tz.ends_with('/') {
        return Err(ConfigError::InvalidField {
            what: "timezone",
            value: tz.to_string(),
            why: "must be a zone name relative to /usr/share/zoneinfo (e.g. 'America/New_York')",
        });
    }
    for part in tz.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err(ConfigError::InvalidField {
                what: "timezone",
                value: tz.to_string(),
                why: "must not contain an empty or dot component (no path traversal)",
            });
        }
        if !part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+'))
        {
            return Err(ConfigError::InvalidField {
                what: "timezone",
                value: tz.to_string(),
                why: "zone components are [A-Za-z0-9_+-] (e.g. 'Etc/GMT+5')",
            });
        }
    }
    Ok(())
}

/// Resolve the NTP servers the image prefers: the override when a recipe or flag gives
/// one, otherwise the base-layer list.
///
/// Base-layer rather than device-layer because which time source a board should ask is
/// a property of the network it is deployed on, not of the hardware — the same board on
/// two networks wants two values, and no board wants a different value than its
/// neighbour on the same network.
///
/// An empty result is the normal one and means "write no configuration", leaving the
/// distribution's own servers. See [`ResolvedImage::ntp_servers`].
fn resolve_ntp_servers(
    base: &BaseLayer,
    overrides: &Overrides,
) -> Result<Vec<String>, ConfigError> {
    let servers = overrides
        .ntp_servers
        .clone()
        .unwrap_or_else(|| base.ntp_servers.clone());
    for server in &servers {
        validate_ntp_server(server)?;
    }
    Ok(servers)
}

/// Reject anything that is not a bare host. `timesyncd` splits `NTP=` on whitespace and
/// hands each field to the resolver, and chrony reads a `server` line as
/// whitespace-separated fields. A value with a space in it therefore becomes two servers
/// or a server with a stray option, and a value with a scheme or a port becomes none.
///
/// Deliberately permissive about the host itself — an IPv4 or IPv6 literal and a
/// hostname are all legal, and this cannot know which resolve on the target network.
/// It rejects only the shapes that are wrong regardless of network.
fn validate_ntp_server(server: &str) -> Result<(), ConfigError> {
    if server.is_empty() {
        return Err(ConfigError::InvalidField {
            what: "NTP server",
            value: server.to_string(),
            why: "empty",
        });
    }
    if server.chars().any(char::is_whitespace) {
        return Err(ConfigError::InvalidField {
            what: "NTP server",
            value: server.to_string(),
            why: "must not contain whitespace (the time client splits its configuration \
                  on whitespace, so one entry with a space in it silently becomes two)",
        });
    }
    if server.contains("://") {
        return Err(ConfigError::InvalidField {
            what: "NTP server",
            value: server.to_string(),
            why: "must be a bare host, not a URL (e.g. 'ntp.example.org', not \
                  'ntp://ntp.example.org')",
        });
    }
    // A bracketed IPv6 literal is the URL form and contains a port; the bare address is
    // what both clients want.
    if server.starts_with('[') || server.ends_with(']') {
        return Err(ConfigError::InvalidField {
            what: "NTP server",
            value: server.to_string(),
            why: "IPv6 addresses go in unbracketed (e.g. 'fd00::1', not '[fd00::1]')",
        });
    }
    // A colon is a port separator on everything except an IPv6 literal, which has at
    // least two. The image's client is always configured for port 123.
    if server.matches(':').count() == 1 {
        return Err(ConfigError::InvalidField {
            what: "NTP server",
            value: server.to_string(),
            why: "must not contain a port (the image's time client always uses 123)",
        });
    }
    if server
        .chars()
        .any(|c| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '_')))
    {
        return Err(ConfigError::InvalidField {
            what: "NTP server",
            value: server.to_string(),
            why: "hosts are [A-Za-z0-9.:_-] (a hostname or a bare IP address)",
        });
    }
    Ok(())
}

/// Reject a depthcharge board profile name the rootfs stage cannot write.
///
/// The value is written into `/etc/depthcharge-tools/config`, an INI file that
/// `depthchargectl` parses. A newline in it would add settings of its own. It is also the
/// name `depthchargectl` looks the board's profile up by.
///
/// Real profile names are bare identifiers (`speedy`, `speedy-libreboot`), so the safe
/// set is also the complete one: `[A-Za-z0-9_.-]`, non-empty, not a directory
/// reference.
fn validate_board_profile(board: &str) -> Result<(), ConfigError> {
    let ok = !board.is_empty()
        && board != "."
        && board != ".."
        && board
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
    if ok {
        Ok(())
    } else {
        Err(ConfigError::InvalidField {
            what: "board profile",
            value: board.to_string(),
            why: "expected a bare identifier ([A-Za-z0-9_.-]) — the name is written into \
                  /etc/depthcharge-tools/config and read back by depthchargectl",
        })
    }
}

/// Reject a hostname the image's `/etc/hostname` and `/etc/hosts` could not contain.
///
/// The value is written into both verbatim — as the whole of the first file, and as
/// the name half of a `127.0.1.1` line in the second. `/etc/hosts` is line- and
/// token-oriented, so a newline in the value does not corrupt one entry, it *adds*
/// one: everything after the newline becomes a further host line the operator never
/// wrote, mapping names of an attacker's choosing to addresses of their choosing. A
/// space is the same problem one field down, where the rest of the value becomes an
/// alias of `127.0.1.1`.
///
/// The shape itself is [`hostname::check`](crate::hostname::check), shared with the
/// device-slug rule so the generator's default cannot fall outside what a resolved
/// build accepts.
fn validate_hostname(hostname: &str) -> Result<(), ConfigError> {
    crate::hostname::check(hostname).map_err(|why| ConfigError::InvalidField {
        what: "hostname",
        value: hostname.to_string(),
        why,
    })
}

/// Reject a keymap value `/etc/default/keyboard` cannot hold.
///
/// That file is *sourced by shell* — `console-setup` and `keyboard-setup` read it with
/// `.` — so every value is rendered inside double quotes and a `"`, `$`, or backtick in
/// one would end the string and run as code on the target. The XKB grammar needs none
/// of those characters, so the safe set is also the complete one.
fn validate_keymap(keymap: &Keymap) -> Result<(), ConfigError> {
    if keymap.layout.is_empty() {
        return Err(ConfigError::InvalidField {
            what: "keymap layout",
            value: keymap.layout.clone(),
            why: "empty — a keymap must name a layout (e.g. 'us')",
        });
    }
    for (what, value) in [
        ("keymap layout", &keymap.layout),
        ("keymap model", &keymap.model),
        ("keymap variant", &keymap.variant),
        ("keymap options", &keymap.options),
    ] {
        if !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ',' | ':' | '_' | '-' | '+' | '.'))
        {
            return Err(ConfigError::InvalidField {
                what,
                value: value.clone(),
                why: "XKB values are [A-Za-z0-9,:_+.-] — /etc/default/keyboard is sourced by shell",
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {

    /// The image half of a resolved fixture. Every fixture below that reads one resolves
    /// a device or recipe whose deliverable is an image, so the axis is there; the
    /// unwrap states that rather than threading an `Option` through every assertion.
    fn image_of(build: &ResolvedBuild) -> &crate::model::ResolvedImage {
        build
            .image
            .as_ref()
            .expect("this fixture resolves an image deliverable")
    }
    use super::*;
    use std::path::PathBuf;

    /// The boot2deb repo root (two levels up from this crate's manifest).
    fn repo_root() -> ConfigRoot {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .unwrap()
            .to_path_buf();
        ConfigRoot::new(dir)
    }

    /// A SoC-shaped rkbin layer: the listed files plus the upstream they come from.
    fn layer(atf: Option<&str>, tpl: Option<&str>, bl32: Option<&str>) -> RkbinLayer {
        RkbinLayer {
            atf: atf.map(Into::into),
            tpl: tpl.map(Into::into),
            bl32: bl32.map(Into::into),
            upstream: upstream("bin/rk35"),
        }
    }

    fn upstream(dir: &str) -> Option<BlobUpstream> {
        Some(BlobUpstream {
            git: "https://example.invalid/rkbin.git".into(),
            git_ref: "master".into(),
            dir: dir.into(),
        })
    }

    #[test]
    fn rkbin_upstream_is_inherited_whole_and_must_name_a_relative_dir() {
        let soc = layer(Some("atf.elf"), Some("ddr.bin"), None);
        let r = resolve_rkbin(&soc, &RkbinLayer::default(), DdrInit::Rkbin, "dev").unwrap();
        assert_eq!(r.upstream.dir, "bin/rk35");
        // A device that takes its blobs from elsewhere replaces the table, not a field.
        let dev = RkbinLayer {
            upstream: upstream("vendor/blobs"),
            ..RkbinLayer::default()
        };
        assert_eq!(
            resolve_rkbin(&soc, &dev, DdrInit::Rkbin, "dev")
                .unwrap()
                .upstream
                .dir,
            "vendor/blobs"
        );
        // The build fetches every blob from it, so no layer declaring one is an error.
        let bare = RkbinLayer {
            upstream: None,
            ..soc.clone()
        };
        assert!(matches!(
            resolve_rkbin(&bare, &RkbinLayer::default(), DdrInit::Rkbin, "dev"),
            Err(ConfigError::BadBlobUpstream { .. })
        ));
        for bad_ref in ["", " ", "--upload-pack=x"] {
            let dev = RkbinLayer {
                upstream: upstream("bin/rk35").map(|u| BlobUpstream {
                    git_ref: bad_ref.into(),
                    ..u
                }),
                ..RkbinLayer::default()
            };
            assert!(
                matches!(
                    resolve_rkbin(&soc, &dev, DdrInit::Rkbin, "dev"),
                    Err(ConfigError::BadBlobUpstream { .. })
                ),
                "{bad_ref:?}"
            );
        }
        for bad in ["", "/bin/rk35", "bin/../rk35", "./bin"] {
            let dev = RkbinLayer {
                upstream: upstream(bad),
                ..RkbinLayer::default()
            };
            assert!(
                matches!(
                    resolve_rkbin(&soc, &dev, DdrInit::Rkbin, "dev"),
                    Err(ConfigError::BadBlobUpstream { .. })
                ),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn rkbin_inherits_soc_defaults_when_the_device_overrides_nothing() {
        // Standard-memory board: empty device block, everything from the SoC.
        let soc = layer(Some("atf.elf"), Some("ddr.bin"), None);
        let r = resolve_rkbin(&soc, &RkbinLayer::default(), DdrInit::Rkbin, "dev").unwrap();
        assert_eq!(r.tpl.as_deref(), Some("ddr.bin"));
        assert_eq!(r.bl32, None);
    }

    #[test]
    fn a_u_boot_ddr_init_takes_no_rkbin_tpl() {
        // The SoC's default serves its other boards, so it is passed over.
        let soc = layer(Some("atf.elf"), Some("ddr.bin"), Some("optee.bin"));
        let none = RkbinLayer::default();
        let r = resolve_rkbin(&soc, &none, DdrInit::UBoot, "dev").unwrap();
        assert_eq!(r.tpl, None);
        assert_eq!(r.bl32.as_deref(), Some("optee.bin"), "BL32 is unaffected");
        // One the device names itself would be read by nothing.
        let dev = layer(None, Some("ddr-board.bin"), None);
        assert!(matches!(
            resolve_rkbin(&soc, &dev, DdrInit::UBoot, "dev"),
            Err(ConfigError::InvalidField {
                what: "rkbin.tpl",
                ..
            })
        ));
        // A SoC with no default is then complete too.
        let soc = layer(Some("atf.elf"), None, None);
        assert!(resolve_rkbin(&soc, &none, DdrInit::UBoot, "dev").is_ok());
    }

    #[test]
    fn rkbin_device_overrides_win_per_field() {
        // The device swaps only the DDR TPL (different DRAM).
        let soc = layer(Some("atf.elf"), Some("ddr-lpddr4.bin"), Some("optee.bin"));
        let dev = layer(None, Some("ddr-ddr4.bin"), None);
        let r = resolve_rkbin(&soc, &dev, DdrInit::Rkbin, "dev").unwrap();
        assert_eq!(r.tpl.as_deref(), Some("ddr-ddr4.bin"), "device TPL wins");
        assert_eq!(r.bl32.as_deref(), Some("optee.bin"), "BL32 inherited");
    }

    #[test]
    fn rkbin_bl32_resolves_from_either_layer_and_stays_optional() {
        // BL32 from the SoC (the RK3576 case): inherited onto a board that omits it.
        let soc = layer(Some("atf.elf"), Some("ddr.bin"), Some("optee.bin"));
        let r = resolve_rkbin(&soc, &RkbinLayer::default(), DdrInit::Rkbin, "dev").unwrap();
        assert_eq!(r.bl32.as_deref(), Some("optee.bin"));
        // A device may still override it.
        let dev = layer(None, None, Some("optee-board.bin"));
        let r2 = resolve_rkbin(&soc, &dev, DdrInit::Rkbin, "dev").unwrap();
        assert_eq!(r2.bl32.as_deref(), Some("optee-board.bin"));
    }

    #[test]
    fn rkbin_missing_required_field_is_a_typed_error() {
        // No layer supplies the TPL -> MissingBlob naming the device and field.
        let soc = layer(Some("atf.elf"), None, None);
        let err = resolve_rkbin(&soc, &RkbinLayer::default(), DdrInit::Rkbin, "h96").unwrap_err();
        match err {
            ConfigError::MissingBlob { device, what } => {
                assert_eq!(device, "h96");
                assert_eq!(what, "rkbin.tpl");
            }
            other => panic!("expected MissingBlob, got {other:?}"),
        }
        // A blank override does not mask a good SoC default.
        let soc = layer(Some("atf.elf"), Some("ddr.bin"), None);
        let blanked =
            resolve_rkbin(&soc, &layer(None, Some("  "), None), DdrInit::Rkbin, "h96").unwrap();
        assert_eq!(blanked.tpl.as_deref(), Some("ddr.bin"));
    }

    fn tfa() -> TfaSource {
        TfaSource {
            git: "https://example.invalid/trusted-firmware-a.git".into(),
            git_ref: "v2.16.0".into(),
            plat: "rk3588".into(),
            submodules: vec!["contrib/dtc".into()],
        }
    }

    fn bl31_inputs<'a>(
        soc: &'a RkbinLayer,
        dev: &'a RkbinLayer,
        soc_tfa: Option<&'a TfaSource>,
        supported: &'a [Bl31Provider],
        default: Option<Bl31Provider>,
    ) -> Bl31Inputs<'a> {
        Bl31Inputs {
            soc_rkbin: soc,
            device_rkbin: dev,
            soc_tfa,
            supported,
            default,
        }
    }

    #[test]
    fn a_device_that_lists_no_bl31_providers_uses_rkbin_alone() {
        let soc = layer(Some("atf.elf"), Some("ddr.bin"), None);
        let none = RkbinLayer::default();
        let src = tfa();
        let inputs = bl31_inputs(&soc, &none, Some(&src), &[], None);
        assert_eq!(
            resolve_bl31(&inputs, "dev", None).unwrap(),
            Bl31::Rkbin {
                file: "atf.elf".into()
            }
        );
        // TF-A existing for the SoC is not support for the board.
        match resolve_bl31(&inputs, "dev", Some(Bl31Provider::Tfa)).unwrap_err() {
            ConfigError::UnsupportedBl31 {
                bl31, supported, ..
            } => {
                assert_eq!(bl31, "tfa");
                assert_eq!(supported, "rkbin");
            }
            other => panic!("expected UnsupportedBl31, got {other:?}"),
        }
    }

    #[test]
    fn the_rkbin_bl31_comes_from_the_device_over_the_soc_and_is_required() {
        let soc = layer(Some("soc-bl31.elf"), Some("ddr.bin"), None);
        let dev = layer(Some("board-bl31.elf"), None, None);
        let r = resolve_bl31(&bl31_inputs(&soc, &dev, None, &[], None), "dev", None).unwrap();
        assert_eq!(r.rkbin_file(), Some("board-bl31.elf"));
        // A blank device value does not mask the SoC's.
        let blank = layer(Some(" "), None, None);
        let r = resolve_bl31(&bl31_inputs(&soc, &blank, None, &[], None), "dev", None).unwrap();
        assert_eq!(r.rkbin_file(), Some("soc-bl31.elf"));
        // No layer sets one: a typed error with the field.
        let bare = layer(None, Some("ddr.bin"), None);
        let none = RkbinLayer::default();
        match resolve_bl31(&bl31_inputs(&bare, &none, None, &[], None), "h96", None).unwrap_err() {
            ConfigError::MissingBlob { device, what } => {
                assert_eq!((device.as_str(), what.as_str()), ("h96", "rkbin.atf"));
            }
            other => panic!("expected MissingBlob, got {other:?}"),
        }
    }

    #[test]
    fn a_supported_tfa_selection_resolves_the_socs_source_without_an_rkbin_bl31() {
        // The rkbin BL31 may be absent when it is not the provider selected.
        let soc = layer(None, Some("ddr.bin"), None);
        let none = RkbinLayer::default();
        let src = tfa();
        let both = [Bl31Provider::Rkbin, Bl31Provider::Tfa];
        let inputs = bl31_inputs(&soc, &none, Some(&src), &both, Some(Bl31Provider::Tfa));
        let r = resolve_bl31(&inputs, "dev", None).unwrap();
        assert_eq!(r, Bl31::Tfa(Box::new(src.clone())));
        assert_eq!(r.provider(), Bl31Provider::Tfa);
        assert_eq!(r.rkbin_file(), None);
        // The default is the board's; an explicit selection wins over it, and then
        // needs that provider's input.
        assert!(matches!(
            resolve_bl31(&inputs, "dev", Some(Bl31Provider::Rkbin)),
            Err(ConfigError::MissingBlob { .. })
        ));
    }

    #[test]
    fn a_device_listing_bl31_providers_must_name_a_default() {
        let soc = layer(Some("atf.elf"), Some("ddr.bin"), None);
        let none = RkbinLayer::default();
        let both = [Bl31Provider::Rkbin, Bl31Provider::Tfa];
        let src = tfa();
        let inputs = bl31_inputs(&soc, &none, Some(&src), &both, None);
        assert!(matches!(
            resolve_bl31(&inputs, "dev", None),
            Err(ConfigError::MissingDefaultBl31 { .. })
        ));
        // A selection makes the missing default moot.
        assert!(resolve_bl31(&inputs, "dev", Some(Bl31Provider::Rkbin)).is_ok());
    }

    #[test]
    fn a_tfa_source_is_shape_checked_where_it_is_selected() {
        let soc = layer(Some("atf.elf"), Some("ddr.bin"), None);
        let none = RkbinLayer::default();
        let only = [Bl31Provider::Tfa];
        let tfa_with = |f: &dyn Fn(&mut TfaSource)| {
            let mut t = tfa();
            f(&mut t);
            t
        };
        let cases = [
            ("no [tfa]", None),
            ("empty git", Some(tfa_with(&|t| t.git = " ".into()))),
            ("empty ref", Some(tfa_with(&|t| t.git_ref = String::new()))),
            (
                "option-like ref",
                Some(tfa_with(&|t| t.git_ref = "--upload-pack=x".into())),
            ),
            (
                "plat with a space",
                Some(tfa_with(&|t| t.plat = "rk3588 X=1".into())),
            ),
            (
                "plat with a path",
                Some(tfa_with(&|t| t.plat = "../rk3588".into())),
            ),
            ("empty plat", Some(tfa_with(&|t| t.plat = String::new()))),
            (
                "absolute submodule",
                Some(tfa_with(&|t| t.submodules = vec!["/contrib/dtc".into()])),
            ),
            (
                "escaping submodule",
                Some(tfa_with(&|t| t.submodules = vec!["contrib/../..".into()])),
            ),
            (
                "option-like submodule",
                Some(tfa_with(&|t| t.submodules = vec!["--init".into()])),
            ),
            (
                "empty submodule",
                Some(tfa_with(&|t| t.submodules = vec![String::new()])),
            ),
        ];
        for (what, src) in &cases {
            let inputs = bl31_inputs(&soc, &none, src.as_ref(), &only, Some(Bl31Provider::Tfa));
            assert!(
                matches!(
                    resolve_bl31(&inputs, "dev", None),
                    Err(ConfigError::BadTfaSource { .. })
                ),
                "{what}"
            );
        }
        // A malformed [tfa] is not read when the rkbin provider is selected.
        let bad = tfa_with(&|t| t.plat = String::new());
        let both = [Bl31Provider::Rkbin, Bl31Provider::Tfa];
        let inputs = bl31_inputs(&soc, &none, Some(&bad), &both, Some(Bl31Provider::Rkbin));
        assert!(resolve_bl31(&inputs, "dev", None).is_ok());
    }

    #[test]
    fn a_patch_series_always_contains_its_source_and_ref() {
        // The lock records `source` + `ref` beside the pinned commit, so the three
        // travel together or not at all: a commit id is meaningless outside its repo,
        // and `update` takes this one from a local HEAD rather than a remote, making it
        // the pin likeliest to name something unreachable. Resolution is where the
        // pairing is established, so assert both directions on the shipped config.
        let root = repo_root();

        let patched = resolve_recipe(&root, "turing-rk1/forky", &Overrides::default()).unwrap();
        let k = image_of(&patched)
            .kernel
            .compiled()
            .expect("a compiled kernel");
        assert_eq!(k.patch_series, vec!["rk3588-accel".to_string()]);
        assert!(k
            .patches_url
            .as_deref()
            .is_some_and(|u| u.contains("patches")));
        // No release tag exists yet, so the branch is the honest ref: it says the pin
        // came from the tip of development rather than implying a release never cut.
        assert_eq!(
            k.patches_ref.as_deref(),
            Some(crate::model::DEFAULT_PATCHES_REF)
        );

        // A kernel applying no series pins nothing, so it has neither.
        let unpatched = resolve_recipe(&root, "asus-c201/forky", &Overrides::default()).unwrap();
        let uk = &image_of(&unpatched).kernel;
        assert!(uk.patch_series().is_empty());
        assert!(uk.compiled().is_none());
    }

    /// A depthcharge board's firmware is its own, so it packs no BL31 and a selection
    /// of one is refused rather than ignored, whichever provider it is for.
    #[test]
    fn a_depthcharge_board_refuses_a_bl31_selection() {
        let root = repo_root();
        for provider in Bl31Provider::all() {
            let ov = Overrides {
                bl31: Some(*provider),
                ..Default::default()
            };
            match resolve_device(&root, "asus-c201", &ov) {
                Err(ConfigError::SelectionWithoutBootloader {
                    boot_method, what, ..
                }) => {
                    assert_eq!((boot_method.as_str(), what), ("depthcharge", "bl31"));
                }
                other => panic!("expected SelectionWithoutBootloader, got {other:?}"),
            }
        }
    }

    /// A depthcharge board's initramfs settings are written for initramfs-tools, so
    /// another generator would build an initrd without them. Refused at resolution
    /// rather than discovered as a board that does not boot.
    #[test]
    fn a_depthcharge_board_refuses_dracut() {
        let root = repo_root();
        let dracut = Overrides {
            initramfs_generator: Some(crate::distro::InitramfsGenerator::Dracut),
            ..Default::default()
        };
        match resolve_device(&root, "asus-c201", &dracut) {
            Err(ConfigError::InitramfsGeneratorUnsupported { generator, .. }) => {
                assert_eq!(generator, "dracut")
            }
            other => panic!("expected InitramfsGeneratorUnsupported, got {other:?}"),
        }
        // The same board on its distro's own default resolves.
        assert!(resolve_device(&root, "asus-c201", &Overrides::default()).is_ok());
        // And an rkbin board takes dracut.
        let b = resolve_device(&root, "turing-rk1", &dracut).unwrap();
        assert!(image_of(&b).rootfs_packages.contains(&"dracut".to_string()));
    }

    #[test]
    fn a_uboot_only_recipe_resolves_no_suite_or_kernel() {
        // The loader recipe is a pure bootloader deliverable: it resolves no suite and
        // no kernel, only the u-boot series, so the whole image axis is absent. It is
        // a SoC-generic tool homed on the rk3576-generic device (not a board).
        let root = repo_root();
        let b = resolve_recipe(&root, "rk3576-generic/loader", &Overrides::default()).unwrap();
        assert!(
            b.image.is_none(),
            "a u-boot-only build resolves no image axis at all — no suite, no kernel, \
             no rootfs"
        );
        assert!(!b.produces_image());
        // It still produces a `.deb`, so it still has the suite that archives it —
        // the device's own default, which is what this board's image builds resolve.
        // Sharing that answer is what lets the two share a provisioned packaging root.
        assert_eq!(
            b.packaging_suite,
            root.device("rk3576-generic").unwrap().default_suite
        );
        // And the distro serving that suite, whose archive its roots are provisioned
        // from.
        assert_eq!(b.distro.name, "debian");
        assert_eq!(b.distro.release().suite, b.packaging_suite);
        let boot = b.rkbin_boot().expect("a rockchip-rkbin boot");
        // The u-boot series lives on its own axis, paired with its patches source.
        assert_eq!(boot.uboot_series.as_deref(), Some("rk3576-loader"));
        assert!(boot.uboot_patches_url.is_some());
        assert!(boot.uboot_patches_ref.is_some());

        // The image recipe on the same device resolves a suite, a pristine kernel, and
        // the *display* u-boot series — the series is not a kernel field any more.
        let img = resolve_recipe(&root, "h96-max-m9/forky", &Overrides::default()).unwrap();
        assert!(img.produces_image());
        assert_eq!(image_of(&img).suite, "forky");
        // An image build archives its own `.deb`s with its own suite's `dpkg`.
        assert_eq!(img.packaging_suite, "forky");
        // The kernel includes the SoC-wide `rk3576-fixes` and the board's own
        // `rk3576-npu`, in that order — a device's series compose after its kernel's.
        // The H96's AIC8800 Wi-Fi driver is *not* among them: it is an out-of-tree
        // module built from a pinned repo, composed via `device_kmods`.
        let kseries: Vec<&str> = image_of(&img)
            .kernel
            .patch_series()
            .iter()
            .map(String::as_str)
            .collect();
        assert_eq!(kseries, ["rk3576-fixes", "rk3576-npu"]);
        // The board opts into the aic8800 external module by name; every field below is
        // the shipped `kmods/aic8800.toml`, not something the device restates.
        let kmod = image_of(&img)
            .device_kmods
            .iter()
            .find(|k| k.name == "aic8800")
            .expect("aic8800 device_kmod");
        assert_eq!(kmod.modules, ["aic8800_bsp", "aic8800_fdrv"]);
        // Both make args are required: without NO_REG_SDIO the driver never creates
        // wlan0, and BTLPM does not compile on a 7.1 kernel.
        assert_eq!(
            kmod.make_args,
            [
                "CONFIG_AIC8800_BTLPM_SUPPORT=n",
                "CONFIG_FDRV_NO_REG_SDIO=y"
            ]
        );
        // The local patches are bare filenames under `kmods/aic8800/patches/`, in apply
        // order — the two quieting patches, then the suspend fix. Every build guard
        // comes from radxa's own series, so none of these is one.
        assert_eq!(
            kmod.local_patches,
            [
                "0001-quiet-log-level.patch",
                "0002-quiet-bare-printk.patch",
                "0003-suspend-quiesce-sdio.patch"
            ]
        );
        let fw = kmod
            .firmware
            .as_ref()
            .expect("the aic8800 kmod ships firmware");
        // The install path is what fix-sdio-firmware-path.patch compiles into the BSP
        // loader; a drift here is a driver that boots and then finds no firmware.
        assert_eq!(fw.subdir, "src/SDIO/driver_fw/fw/aic8800D80");
        assert_eq!(fw.install, "usr/lib/firmware/aic8800_fw/SDIO/aic8800D80");
        assert_eq!(
            img.rkbin_boot().unwrap().uboot_series.as_deref(),
            Some("rk3576-display")
        );
    }

    #[test]
    fn an_unknown_uboot_series_is_rejected() {
        // The u-boot series is validated against the device's set, exactly like the
        // kernel axis.
        let root = repo_root();
        let ov = Overrides {
            uboot_series: Some("definitely-not-a-series".into()),
            ..Default::default()
        };
        let err = resolve_device(&root, "h96-max-m9", &ov).unwrap_err();
        assert!(matches!(
            err,
            ConfigError::UnknownUbootSeriesForDevice { .. }
        ));
    }

    #[test]
    fn a_uboot_only_deliverable_needs_a_bootloader_board() {
        // A depthcharge board builds no u-boot, so a u-boot-only deliverable on it has
        // nothing to emit — rejected at resolve.
        let root = repo_root();
        let ov = Overrides {
            deliverable: Deliverable::Uboot,
            ..Default::default()
        };
        let err = resolve_device(&root, "asus-c201", &ov).unwrap_err();
        assert!(matches!(
            err,
            ConfigError::UbootOnlyWithoutBootloader { .. }
        ));
    }

    #[test]
    fn a_uboot_only_build_resolves_no_out_of_tree_modules() {
        // The H96 declares an out-of-tree Wi-Fi driver, and its image recipes build
        // one. Its u-boot-only deliverable compiles no kernel, so there is nothing to
        // build a module against — and a resolved kmod would be pinned in the lock and
        // published in the support matrix as a driver this bootloader image contains.
        let root = repo_root();
        let img = resolve_device(&root, "h96-max-m9", &Default::default()).unwrap();
        assert!(
            !image_of(&img).device_kmods.is_empty(),
            "the board is only a useful test if its image build has kmods"
        );
        let ov = Overrides {
            deliverable: Deliverable::Uboot,
            ..Default::default()
        };
        let uboot_only = resolve_device(&root, "h96-max-m9", &ov).unwrap();
        // The whole image axis is absent, and with it the module list: there is no
        // neutral empty `device_kmods` for the lock or the support matrix to read.
        assert!(uboot_only.image.is_none());
    }

    #[test]
    fn a_uboot_only_build_rejects_the_axes_it_does_not_have() {
        // A u-boot-only build skips feature loading, `resolve_l10n`, and the
        // `image_size` parse, so every rootfs-axis override would otherwise be accepted
        // and dropped in silence — including values that are hard errors on every other
        // path. A misspelled `--feature` exiting 0 is the case that matters.
        let root = repo_root();
        for (flag, ov) in [
            (
                "--feature",
                Overrides {
                    features: Some(vec!["no-such-feature".into()]),
                    ..Default::default()
                },
            ),
            (
                "--image-size",
                Overrides {
                    image_size: Some("1M".into()),
                    ..Default::default()
                },
            ),
            (
                "--suite",
                Overrides {
                    suite: Some("trixie".into()),
                    ..Default::default()
                },
            ),
            (
                "--locale",
                Overrides {
                    locale: Some("nonsense".into()),
                    ..Default::default()
                },
            ),
        ] {
            let err = resolve_recipe(&root, "rk3576-generic/loader", &ov).unwrap_err();
            match err {
                ConfigError::OverrideNotApplicable { flag: got, .. } => assert_eq!(got, flag),
                other => panic!("expected {flag} to be rejected, got {other}"),
            }
        }
        // The axes a bootloader *does* have still resolve: the u-boot series picks the
        // series, and the layout decides whether it is emitted standalone.
        let ov = Overrides {
            uboot_series: Some("rk3576-util".into()),
            layout: Some(Layout::Split),
            ..Default::default()
        };
        let b = resolve_recipe(&root, "rk3576-generic/loader", &ov).unwrap();
        assert_eq!(
            b.rkbin_boot().unwrap().uboot_series.as_deref(),
            Some("rk3576-util")
        );
        assert_eq!(b.layout, Layout::Split);
        // And an override from the rejected list is accepted on an image recipe of the
        // same SoC, so the rejection is about the deliverable, not about the values.
        // `--image-size` rather than `--suite`, because the RK3576 boards declare one
        // supported suite and a second value would be refused for that reason instead.
        let ov = Overrides {
            image_size: Some("8G".into()),
            ..Default::default()
        };
        assert!(resolve_recipe(&root, "h96-max-m9/forky", &ov).is_ok());
    }

    #[test]
    fn the_none_sentinel_resolves_to_no_patch_series() {
        // The `"none"` spelling is config-facing only (the u-boot pristine sentinel);
        // resolution turns it into a typed absence so no downstream code compares
        // against the magic string. The kernel axis expresses "no series" as an empty
        // `patch_series` list instead, so it does not go through this helper.
        assert_eq!(crate::series::patch_series("none"), None);
        assert_eq!(
            crate::series::patch_series("rk3588-accel"),
            Some("rk3588-accel")
        );
    }

    #[test]
    fn device_dts_empty_is_the_upstream_dtb_case() {
        // A board whose DTB is already in the kernel lists no sources, and
        // `kernel_dtb` is then unconstrained by this check.
        assert!(validate_device_dts(&[], "rockchip/rk3576-evb1-v10.dtb", "evb1").is_ok());
    }

    #[test]
    fn device_dts_must_build_the_kernel_dtb() {
        let dts = ["devices/h96/dts/rk3576-h96-max-m9.dts".to_string()];
        // The `.dts` basename matches the `.dtb` basename: the board boots what it builds.
        assert!(validate_device_dts(&dts, "rockchip/rk3576-h96-max-m9.dtb", "h96").is_ok());
        // A `.dtsi` alongside it is fine as long as the `.dts` is present.
        let with_dtsi = [
            "devices/h96/dts/rk3576-h96-common.dtsi".to_string(),
            "devices/h96/dts/rk3576-h96-max-m9.dts".to_string(),
        ];
        assert!(validate_device_dts(&with_dtsi, "rockchip/rk3576-h96-max-m9.dtb", "h96").is_ok());

        // A typo'd `kernel_dtb` is a DTB no source builds -> typed error, not a bad boot.
        let err = validate_device_dts(&dts, "rockchip/rk3576-h96-max-m9s.dtb", "h96").unwrap_err();
        match err {
            ConfigError::KernelDtbNotInDeviceDts {
                device, expected, ..
            } => {
                assert_eq!(device, "h96");
                assert_eq!(expected, "rk3576-h96-max-m9s.dts");
            }
            other => panic!("expected KernelDtbNotInDeviceDts, got {other:?}"),
        }
        // A lone `.dtsi` builds no DTB, so it cannot satisfy `kernel_dtb`.
        let only_dtsi = ["devices/h96/dts/rk3576-h96-max-m9.dtsi".to_string()];
        assert!(validate_device_dts(&only_dtsi, "rockchip/rk3576-h96-max-m9.dtb", "h96").is_err());
    }

    #[test]
    fn device_dts_entries_must_be_contained_dt_sources() {
        let bad = |entry: &str| {
            let err =
                validate_device_dts(&[entry.to_string()], "rockchip/b.dtb", "h96").unwrap_err();
            assert!(
                matches!(err, ConfigError::InvalidDeviceDts { .. }),
                "expected InvalidDeviceDts for {entry:?}, got {err:?}"
            );
        };
        bad(""); // empty
        bad("/etc/passwd.dts"); // absolute
        bad("../../outside/b.dts"); // escapes the config root
        bad("devices/h96/dts/../../../b.dts"); // escapes mid-path
        bad("devices/h96/dts/b.dtb"); // a blob, not a source
        bad("devices/h96/dts/b"); // no extension
    }

    #[test]
    fn a_malformed_suite_is_refused_before_any_distro_layer_is_consulted() {
        let root = repo_root();
        for s in [
            "",               // empty
            "-updates",       // leading dash (option-like)
            "..",             // traversal
            "for ky",         // space
            "forky;rm -rf /", // shell metacharacters
            "forky/../etc",   // path separator
        ] {
            assert!(
                matches!(
                    root.distro_for_suite(s, Arch::Arm64),
                    Err(ConfigError::InvalidField { what: "suite", .. })
                ),
                "{s} should be rejected as malformed"
            );
        }
    }

    #[test]
    fn a_suite_is_checked_against_the_devices_declared_set() {
        let named = ["forky".to_string(), "trixie".to_string()];
        assert!(check_suite_supported("dev", &named, "forky").is_ok());
        assert!(check_suite_supported("dev", &named, "trixie").is_ok());
        // A typo and a suite the board is genuinely not built for land in the same
        // place, and both name the valid set rather than the path they probed.
        for bad in ["forkey", "bookworm"] {
            match check_suite_supported("dev", &named, bad) {
                Err(ConfigError::UnsupportedSuite {
                    suite, supported, ..
                }) => {
                    assert_eq!(suite, bad);
                    assert_eq!(supported, "forky, trixie");
                }
                other => panic!("{bad} should be rejected, got {other:?}"),
            }
        }

        // The wildcard accepts anything well-formed, and is the whole list or none.
        let any = [ANY_SUITE.to_string()];
        for s in ["forky", "bookworm", "sid"] {
            assert!(check_suite_supported("dev", &any, s).is_ok());
        }
        let mixed = [ANY_SUITE.to_string(), "forky".to_string()];
        assert!(matches!(
            check_suite_supported("dev", &mixed, "forky"),
            Err(ConfigError::SuiteWildcardMixed { .. })
        ));
        assert!(matches!(
            check_suite_supported("dev", &[], "forky"),
            Err(ConfigError::NoSupportedSuites { .. })
        ));
    }

    #[test]
    fn a_shipped_board_refuses_a_suite_it_is_not_built_for() {
        let root = repo_root();
        // `sid` is a well-formed codename, so only the device's own claim can refuse
        // it — which is the whole point of the axis being typed.
        let ov = Overrides {
            suite: Some("sid".into()),
            ..Default::default()
        };
        match resolve_device(&root, "turing-rk1", &ov).unwrap_err() {
            ConfigError::UnsupportedSuite { suite, .. } => assert_eq!(suite, "sid"),
            other => panic!("expected UnsupportedSuite, got {other}"),
        }
    }

    #[test]
    fn l10n_defaults_come_from_the_layer_that_determines_them() {
        let root = repo_root();

        // The RK1 is a headless server: it takes the base layer's system-wide locale
        // and timezone, and has no keymap at all — nothing is typing at its console.
        let rk1 = resolve_recipe(&root, "turing-rk1/forky", &Overrides::default()).unwrap();
        assert_eq!(image_of(&rk1).locale, "C.UTF-8");
        assert_eq!(image_of(&rk1).timezone, "UTC");
        assert_eq!(
            image_of(&rk1).keymap,
            None,
            "a headless board declares no keymap"
        );

        // The C201 is a laptop, and is the one shipped board a console keymap
        // configures anything on. It takes the same system-wide locale.
        let c201 = resolve_recipe(&root, "asus-c201/forky", &Overrides::default()).unwrap();
        assert_eq!(image_of(&c201).locale, "C.UTF-8");
        let keymap = image_of(&c201)
            .keymap
            .as_ref()
            .expect("a board with a keyboard declares a keymap");
        assert_eq!(keymap.layout, "us");
        assert_eq!(
            keymap.model, "pc105",
            "the bare-string form takes Debian's model"
        );
    }

    #[test]
    fn the_system_locale_is_always_generated() {
        // The invariant: LANG can never be a locale the image does not contain. It
        // is true even when the locale is one the config never listed, and even when it
        // is C.UTF-8 — which glibc builds in and *would* work ungenerated, but which
        // must still appear in /etc/locale.gen, because that file is where the `locales`
        // package builds the choice list `dpkg-reconfigure locales` offers.
        let root = repo_root();

        // These assert the invariant, not the languages base.toml happens to ship: which
        // locales are worth the image bytes is a policy that moves, and pinning the list
        // here would only make widening it look like a regression.
        let base = resolve_recipe(&root, "turing-rk1/forky", &Overrides::default()).unwrap();
        assert_eq!(
            image_of(&base).locales_generate.first(),
            Some(&image_of(&base).locale),
            "the system locale leads the generated set"
        );
        assert_eq!(
            image_of(&base)
                .locales_generate
                .iter()
                .filter(|l| **l == image_of(&base).locale)
                .count(),
            1,
            "and appears in it exactly once"
        );
        assert!(
            image_of(&base)
                .locales_generate
                .iter()
                .any(|l| l == "en_US.UTF-8"),
            "en_US.UTF-8 is generated on every image, so an SSH client forwarding it \
             selects a locale the image contains"
        );

        // An override the base never lists is generated anyway, and leads the set.
        let de = resolve_recipe(
            &root,
            "turing-rk1/forky",
            &Overrides {
                locale: Some("de_DE.UTF-8".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            image_of(&de).locales_generate.first().unwrap(),
            "de_DE.UTF-8"
        );
        assert_eq!(
            image_of(&de)
                .locales_generate
                .iter()
                .filter(|l| *l == "de_DE.UTF-8")
                .count(),
            1,
            "leading the set does not duplicate a base entry for the same locale"
        );
        assert!(
            image_of(&de)
                .locales_generate
                .iter()
                .any(|l| l == "en_US.UTF-8"),
            "the base's extras still follow the overridden system locale"
        );

        // Naming it in both places generates it once, not twice.
        let dup = resolve_recipe(
            &root,
            "turing-rk1/forky",
            &Overrides {
                locale: Some("fr_FR.UTF-8".into()),
                locales_generate: Some(vec!["fr_FR.UTF-8".into(), "ja_JP.UTF-8".into()]),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            image_of(&dup).locales_generate,
            vec!["fr_FR.UTF-8", "ja_JP.UTF-8"]
        );
    }

    #[test]
    fn a_keymap_override_reaches_a_board_that_defaults_none() {
        // `console-setup` ships on every image, so a keymap is always *actionable* —
        // a headless board simply has no reason to default one. Plugging a USB keyboard
        // into the RK1's HDMI console is a real thing to do, and `--keymap` covers it.
        let root = repo_root();
        let b = resolve_recipe(
            &root,
            "turing-rk1/forky",
            &Overrides {
                keymap: Some(Keymap::from_layout("gb")),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(image_of(&b).keymap.as_ref().unwrap().layout, "gb");
    }

    /// A real ed25519 public key, for the account tests.
    const TEST_KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBl5Nn9dY/aLK4WVQ5c4tYlYCkkC1J3Ry+d0nc3TgtDe operator@workstation";

    #[test]
    fn account_defaults_come_from_the_base_layer_and_a_recipe_overrides_them() {
        let root = repo_root();

        // The shipped default: a prompting sudo, a 12-character generated password,
        // and nobody authorized by key — an image a stock build hands out authorizes
        // whoever has the password it printed, and no one else.
        let b = resolve_recipe(&root, "turing-rk1/forky", &Overrides::default()).unwrap();
        assert_eq!(image_of(&b).sudo, SudoPolicy::Password);
        assert_eq!(
            image_of(&b).first_boot_password,
            FirstBootPassword {
                source: PasswordSource::Generated {
                    length: crate::model::DEFAULT_PASSWORD_LENGTH
                },
                expire: true,
            }
        );
        assert!(image_of(&b).ssh_authorized_keys.is_empty());

        // Each part overrides independently, and the keys keep the authored order —
        // authorized_keys is a file sshd walks, so the order is part of what was written.
        let second = format!("{TEST_KEY}-two");
        let overridden = resolve_recipe(
            &root,
            "turing-rk1/forky",
            &Overrides {
                sudo: Some(SudoPolicy::Nopasswd),
                first_boot_password_length: Some(24),
                first_boot_password_expire: Some(false),
                ssh_authorized_keys: Some(vec![TEST_KEY.to_string(), second.clone()]),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(image_of(&overridden).sudo, SudoPolicy::Nopasswd);
        assert_eq!(
            image_of(&overridden).first_boot_password,
            FirstBootPassword {
                source: PasswordSource::Generated { length: 24 },
                expire: false,
            }
        );
        assert_eq!(
            image_of(&overridden).ssh_authorized_keys,
            vec![TEST_KEY, &second]
        );
    }

    /// The initramfs list is the SoC family's, then the board's. The libreboot C201 adds
    /// its display stack after the family's root-device drivers, and the stock C201,
    /// whose 16 MiB payload has no room for it, has the family's list alone. A board
    /// on a SoC that lists none leaves the choice to `initramfs-tools`.
    #[test]
    fn the_initramfs_list_is_the_socs_then_the_boards() {
        let root = repo_root();
        let display = [
            "rockchipdrm",
            "phy-rockchip-dp",
            "panel-simple",
            "pwm_bl",
            "pwm-rockchip",
        ];

        let stock = resolve_device(&root, "asus-c201", &Overrides::default()).unwrap();
        let family = &image_of(&stock).initramfs_modules;
        assert_eq!(family.len(), 21, "{family:?}");
        for needed in [
            "i2c-rk3x",
            "rk808-regulator",
            "dw_mmc-rockchip",
            "io-domain",
            "ext4",
        ] {
            assert!(family.iter().any(|m| m == needed), "{needed} missing");
        }
        assert!(!family.iter().any(|m| display.contains(&m.as_str())));

        let libreboot =
            resolve_device(&root, "asus-c201-libreboot", &Overrides::default()).unwrap();
        let modules = &image_of(&libreboot).initramfs_modules;
        assert_eq!(modules.len(), 26, "{modules:?}");
        assert_eq!(
            &modules[..21],
            family.as_slice(),
            "the family's list comes first"
        );
        assert_eq!(&modules[21..], display);

        let rk1 = resolve_recipe(&root, "turing-rk1/forky", &Overrides::default()).unwrap();
        assert!(image_of(&rk1).initramfs_modules.is_empty());
    }

    /// A name a later layer restates, in either spelling, keeps its first position, and
    /// a name no module can have is refused at resolve.
    #[test]
    fn the_initramfs_union_dedups_by_module_name_and_refuses_a_bad_one() {
        let layer = |names: &[&str]| InitramfsLayer {
            modules: names.iter().map(|s| s.to_string()).collect(),
        };
        let merged = resolve_initramfs_modules(
            &layer(&["dw_mmc-rockchip", "ext4"]),
            &layer(&["dw_mmc_rockchip", "usbhid", "ext4"]),
        )
        .unwrap();
        assert_eq!(merged, ["dw_mmc-rockchip", "ext4", "usbhid"]);

        let err = resolve_initramfs_modules(&layer(&["ext4.ko"]), &layer(&[])).unwrap_err();
        assert!(err.to_string().contains("ext4.ko"), "{err}");
    }

    /// Groups are the one part of the account axis the hardware layers contribute to,
    /// because a group name is the account's access to a *device*. The union must reach
    /// a board whose SoC declares one, and a recipe must still be able to replace the
    /// whole set — including down to nothing.
    #[test]
    fn groups_union_across_the_hardware_layers_and_a_recipe_replaces_the_set() {
        let root = repo_root();

        // The RK1's SoC layer declares no groups, so a board there gets the base set.
        let rk1 = resolve_recipe(&root, "turing-rk1/forky", &Overrides::default()).unwrap();
        assert_eq!(image_of(&rk1).groups, vec!["video", "render", "adm"]);

        // The RK3576 layer ships the sound stack and declares `audio`, so every board
        // on it gets the group without a recipe naming it — which is the point of the
        // union: a board added to that SoC later inherits it.
        let h96 = resolve_recipe(&root, "h96-max-m9/forky", &Overrides::default()).unwrap();
        assert_eq!(
            image_of(&h96).groups,
            vec!["video", "render", "adm", "audio"]
        );
        assert!(
            image_of(&h96)
                .rootfs_packages
                .iter()
                .any(|p| p == "alsa-utils"),
            "the group and the package it exists for come from the same layer"
        );

        // A recipe replaces the resolved set rather than adding to it, so it can also
        // withhold what a layer would grant.
        let narrowed = resolve_recipe(
            &root,
            "h96-max-m9/forky",
            &Overrides {
                groups: Some(vec!["video".into()]),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(image_of(&narrowed).groups, vec!["video"]);

        let none = resolve_recipe(
            &root,
            "h96-max-m9/forky",
            &Overrides {
                groups: Some(vec![]),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            image_of(&none).groups.is_empty(),
            "an empty list means the login group and nothing else"
        );

        // A name two layers both declare appears once: the list becomes one
        // comma-separated `usermod -aG` argument.
        let dup = resolve_recipe(
            &root,
            "h96-max-m9/forky",
            &Overrides {
                groups: Some(vec!["video".into(), "audio".into(), "video".into()]),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(image_of(&dup).groups, vec!["video", "audio"]);
    }

    /// The resolved list is joined with commas into one `usermod -aG` argument, so a
    /// name containing a comma would silently become two groups — the one malformation
    /// that changes the meaning of the command rather than failing it.
    #[test]
    fn a_group_name_usermod_could_not_act_on_is_refused() {
        for bad in [
            "",
            "video,render",
            "video render",
            "Video",
            "9video",
            "-video",
            "vi/deo",
            "video$",
        ] {
            assert!(
                check_group_name(bad).is_err(),
                "expected '{bad}' to be refused"
            );
        }
        for good in [
            "video", "render", "audio", "_ssh", "kvm", "i2c-dev", "gpio0",
        ] {
            assert!(
                check_group_name(good).is_ok(),
                "expected '{good}' to be accepted"
            );
        }
    }

    /// The bounds exist because a short generated password is invisible on the finished
    /// image: nothing about a booted board says how much entropy its first credential
    /// had, so the only place to catch it is here.
    #[test]
    fn a_password_length_outside_the_accepted_range_is_refused() {
        use crate::model::{MAX_PASSWORD_LENGTH, MIN_PASSWORD_LENGTH};
        let root = repo_root();
        let with_len = |n: u8| {
            resolve_recipe(
                &root,
                "turing-rk1/forky",
                &Overrides {
                    first_boot_password_length: Some(n),
                    ..Default::default()
                },
            )
        };
        // Both ends of the range are accepted — a lower bound that rejected its own value
        // would leave the documented minimum unreachable.
        assert!(with_len(MIN_PASSWORD_LENGTH).is_ok());
        assert!(with_len(MAX_PASSWORD_LENGTH).is_ok());
        for bad in [0, 1, MIN_PASSWORD_LENGTH - 1, MAX_PASSWORD_LENGTH + 1, 255] {
            assert!(
                matches!(
                    with_len(bad),
                    Err(ConfigError::InvalidPasswordLength { .. })
                ),
                "length {bad} should be rejected"
            );
        }
    }

    /// A yescrypt hash as `mkpasswd -m yescrypt` writes it, for the supplied-password
    /// cases.
    const SUPPLIED_HASH: &str =
        "$y$j9T$gvKlIol.znHQIkCtXFT1S0$.30Z0ypfuSvsVWCFep4UYIalkRvfBr.AlJ7HbK6P8a3";

    /// The shipped tree as primary root, under one overlay holding `base_toml` as its
    /// `base.toml` — the shape an operator's private overlay has.
    fn overlaid(base_toml: &str) -> (tempfile::TempDir, ConfigRoot) {
        let overlay = tempfile::tempdir().unwrap();
        std::fs::write(overlay.path().join("base.toml"), base_toml).unwrap();
        let primary = repo_root().path().to_path_buf();
        let root = ConfigRoot::with_overlays(primary, [overlay.path().to_path_buf()]).unwrap();
        (overlay, root)
    }

    /// A userspace tree that lists no package is refused when a feature builds the
    /// stack, and is not consulted when none does.
    #[test]
    fn a_userspace_tree_naming_no_package_is_refused_for_a_media_accel_build() {
        let overlay = tempfile::tempdir().unwrap();
        let primary = repo_root().path().to_path_buf();
        let shipped = std::fs::read_to_string(primary.join("socs/rk3576.toml")).unwrap();
        let emptied = shipped.replace(
            "debs            = [\"librga2\", \"librga-dev\"]",
            "debs            = []",
        );
        assert_ne!(emptied, shipped, "the fixture edit must land");
        std::fs::create_dir_all(overlay.path().join("socs")).unwrap();
        std::fs::write(overlay.path().join("socs/rk3576.toml"), emptied).unwrap();
        let root = ConfigRoot::with_overlays(primary, [overlay.path().to_path_buf()]).unwrap();
        let err = resolve_recipe(
            &root,
            "h96-max-m9/forky",
            &Overrides {
                features: Some(vec!["media-accel-v4l2".into()]),
                ..Overrides::default()
            },
        )
        .unwrap_err();
        assert!(
            matches!(&err, ConfigError::InvalidField { what: "userspace tree", value, .. } if value == "librga"),
            "{err}"
        );
        assert!(resolve_recipe(&root, "h96-max-m9/forky", &Overrides::default()).is_ok());
    }

    /// A SoC whose userspace trees are all optional cannot build the stack: a build that
    /// asks for none of them would leave the userspace stage with no package to publish.
    #[test]
    fn a_soc_whose_userspace_trees_are_all_optional_cannot_build_the_stack() {
        let overlay = tempfile::tempdir().unwrap();
        let primary = repo_root().path().to_path_buf();
        let shipped = std::fs::read_to_string(primary.join("socs/rk3576.toml")).unwrap();
        assert!(
            !shipped.contains("\noptional"),
            "the fixture marks every tree itself"
        );
        let optional = shipped.replace("[[userspace]]\n", "[[userspace]]\noptional = true\n");
        assert_ne!(optional, shipped, "the fixture edit must land");
        std::fs::create_dir_all(overlay.path().join("socs")).unwrap();
        std::fs::write(overlay.path().join("socs/rk3576.toml"), optional).unwrap();
        let root = ConfigRoot::with_overlays(primary, [overlay.path().to_path_buf()]).unwrap();
        let err = resolve_recipe(
            &root,
            "h96-max-m9/forky",
            &Overrides {
                features: Some(vec!["media-accel-v4l2".into()]),
                ..Overrides::default()
            },
        )
        .unwrap_err();
        assert!(
            matches!(&err, ConfigError::FeatureRequiresMediaAccel { soc, .. } if soc == "rk3576"),
            "{err}"
        );
        assert!(resolve_recipe(&root, "h96-max-m9/forky", &Overrides::default()).is_ok());
    }

    /// An expired password stops a login by key until it is changed, so a point that
    /// authorizes a key ships a standing one, whatever layer the key is in and however the
    /// password is chosen. A point without a key keeps the configured expiry.
    #[test]
    fn an_authorized_key_keeps_the_first_boot_password_from_expiring() {
        let expires = |root: &ConfigRoot, overrides: &Overrides| {
            let b = resolve_recipe(root, "turing-rk1/forky", overrides).unwrap();
            image_of(&b).first_boot_password.expire
        };
        let keyed = Overrides {
            ssh_authorized_keys: Some(vec![TEST_KEY.to_string()]),
            ..Default::default()
        };
        let root = repo_root();
        assert!(expires(&root, &Overrides::default()));
        assert!(!expires(&root, &keyed));
        // The key decides, not whether the expiry is written down.
        assert!(!expires(
            &root,
            &Overrides {
                first_boot_password_expire: Some(true),
                ..keyed.clone()
            }
        ));

        // A key every recipe gets, and a recipe that withholds it.
        let (_keep, root) = overlaid(&format!(
            "ssh_authorized_keys = [\"{TEST_KEY}\"]\n\
             first_boot_password = \"supplied\"\n\
             first_boot_password_hash = \"{SUPPLIED_HASH}\"\n"
        ));
        assert!(!expires(&root, &Overrides::default()));
        assert!(expires(
            &root,
            &Overrides {
                ssh_authorized_keys: Some(Vec::new()),
                ..Default::default()
            }
        ));
    }

    /// The case a private overlay exists for: its `base.toml` selects `supplied` and sets
    /// the hash, and every point under it resolves to that hash.
    #[test]
    fn an_overlay_supplies_the_first_boot_password_hash() {
        let (_keep, root) = overlaid(&format!(
            "first_boot_password = \"supplied\"\n\
             first_boot_password_hash = \"{SUPPLIED_HASH}\"\n\
             first_boot_password_expire = false\n"
        ));
        let b = resolve_recipe(&root, "turing-rk1/forky", &Overrides::default()).unwrap();
        let pw = &image_of(&b).first_boot_password;
        let PasswordSource::Supplied { hash } = &pw.source else {
            panic!("expected a supplied password, got {pw:?}");
        };
        assert_eq!(hash.shadow_field(), SUPPLIED_HASH);
        assert!(!pw.expire);
        assert_eq!(
            pw.record(),
            PasswordRecord {
                source: PasswordSourceKind::Supplied,
                expires: false,
                hash_fingerprint: Some(hash.fingerprint()),
            }
        );
        // `resolve --json` shows which hash, never the hash.
        let json = serde_json::to_string(&b).unwrap();
        assert!(!json.contains(SUPPLIED_HASH), "{json}");
        assert!(json.contains(&hash.fingerprint()), "{json}");

        // A recipe's own hash wins over the overlay's.
        let other = "$6$ab$td.Yv18i64fuHSCSFfhcg9cvGN/q.1N72dPYEBvvVyQIQbX2mVX2dRrHRg.vLlqSchKS1d4urAkRbfv.vYLNE1";
        let b = resolve_recipe(
            &root,
            "turing-rk1/forky",
            &Overrides {
                first_boot_password_hash: Some(other.to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        match &image_of(&b).first_boot_password.source {
            PasswordSource::Supplied { hash } => assert_eq!(hash.shadow_field(), other),
            generated => panic!("expected the recipe's hash, got {generated:?}"),
        }
    }

    /// Each source reads its own input only: a generated point drops a hash it inherits,
    /// and a recipe can return to `generated` beneath an overlay that supplies one.
    #[test]
    fn a_generated_point_drops_an_inherited_hash() {
        // An overlay that sets a hash but leaves the selector alone.
        let (_keep, root) = overlaid(&format!("first_boot_password_hash = \"{SUPPLIED_HASH}\"\n"));
        let b = resolve_recipe(&root, "turing-rk1/forky", &Overrides::default()).unwrap();
        assert_eq!(
            image_of(&b).first_boot_password.source,
            PasswordSource::Generated {
                length: crate::model::DEFAULT_PASSWORD_LENGTH
            }
        );
        assert!(!serde_json::to_string(&b).unwrap().contains("sha256:"));

        // An overlay that supplies, and a recipe that returns to generated with a length.
        let (_keep, root) = overlaid(&format!(
            "first_boot_password = \"supplied\"\n\
             first_boot_password_hash = \"{SUPPLIED_HASH}\"\n"
        ));
        let b = resolve_recipe(
            &root,
            "turing-rk1/forky",
            &Overrides {
                first_boot_password: Some(PasswordSourceKind::Generated),
                first_boot_password_length: Some(20),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            image_of(&b).first_boot_password,
            FirstBootPassword {
                source: PasswordSource::Generated { length: 20 },
                expire: true,
            }
        );
    }

    /// `supplied` never falls back to a generated password, a length is refused where
    /// nothing is drawn, and a bad hash is refused without being quoted.
    #[test]
    fn a_supplied_point_needs_a_good_hash_and_no_length() {
        let (_keep, root) = overlaid("first_boot_password = \"supplied\"\n");
        assert!(matches!(
            resolve_recipe(&root, "turing-rk1/forky", &Overrides::default()),
            Err(ConfigError::MissingPasswordHash)
        ));

        let (_keep, root) = overlaid(&format!(
            "first_boot_password = \"supplied\"\n\
             first_boot_password_hash = \"{SUPPLIED_HASH}\"\n"
        ));
        assert!(matches!(
            resolve_recipe(
                &root,
                "turing-rk1/forky",
                &Overrides {
                    first_boot_password_length: Some(16),
                    ..Default::default()
                },
            ),
            Err(ConfigError::PasswordLengthNotApplicable)
        ));

        // A plaintext password pasted into the hash key: refused, and not repeated.
        let pasted = "hunter2-correct-horse";
        let err = resolve_recipe(
            &root,
            "turing-rk1/forky",
            &Overrides {
                first_boot_password_hash: Some(pasted.to_string()),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(
            matches!(err, ConfigError::InvalidPasswordHash { .. }),
            "{err}"
        );
        let message = err.to_string();
        assert!(!message.contains(pasted), "{message}");
        assert!(message.contains("mkpasswd -m yescrypt"), "{message}");
    }

    /// boot2deb's own tree never ships a static password: no layer it contains selects
    /// `supplied` or sets a hash. An operator does that in a private overlay.
    #[test]
    fn the_shipped_tree_never_supplies_a_first_boot_password() {
        let primary = repo_root().path().to_path_buf();
        let mut files = vec![primary.join("base.toml")];
        let mut dirs = vec![primary.join("recipes")];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|e| e == "toml") {
                    files.push(path);
                }
            }
        }
        assert!(
            files.len() > 2,
            "found no recipes under {}",
            primary.display()
        );
        for file in files {
            let value: toml::Value =
                toml::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
            assert!(
                value.get("first_boot_password_hash").is_none(),
                "{} names a first-boot password hash",
                file.display()
            );
            if let Some(source) = value.get("first_boot_password") {
                assert_eq!(
                    source.as_str(),
                    Some("generated"),
                    "{} selects a first-boot password source other than generated",
                    file.display()
                );
            }
        }
        let b = resolve_recipe(&repo_root(), "turing-rk1/forky", &Overrides::default()).unwrap();
        assert_eq!(
            image_of(&b).first_boot_password.source.kind(),
            PasswordSourceKind::Generated
        );
    }

    /// Keys are validated at resolution, so a key `sshd` would silently skip fails the
    /// build instead of shipping an image whose login does not work.
    #[test]
    fn a_malformed_authorized_key_is_refused_and_names_its_position() {
        let root = repo_root();
        let with_keys = |keys: Vec<String>| {
            resolve_recipe(
                &root,
                "turing-rk1/forky",
                &Overrides {
                    ssh_authorized_keys: Some(keys),
                    ..Default::default()
                },
            )
        };
        assert!(with_keys(vec![TEST_KEY.to_string()]).is_ok());

        // The offending entry is identified by its position in the authored list — the only
        // identity it has.
        let err = with_keys(vec![TEST_KEY.to_string(), "ssh-ed25519 nope".to_string()])
            .expect_err("a malformed key fails resolution");
        match err {
            ConfigError::InvalidAuthorizedKey { index, .. } => assert_eq!(index, 2),
            other => panic!("expected InvalidAuthorizedKey, got {other}"),
        }

        // The paste that matters most: a private key would otherwise be baked into
        // every copy of the image.
        let private = "-----BEGIN OPENSSH PRIVATE KEY----- b3BlbnNzaA==";
        let err = with_keys(vec![private.to_string()]).expect_err("private key refused");
        assert!(
            err.to_string().contains("private key material"),
            "the message must name the cause: {err}"
        );
    }

    /// A u-boot-only build has no rootfs, so it has no account — and an axis it cannot
    /// act on must fail rather than be quietly dropped.
    #[test]
    fn account_overrides_do_not_apply_to_a_uboot_deliverable() {
        let root = repo_root();
        for (flag, ov) in [
            (
                "--sudo",
                Overrides {
                    sudo: Some(SudoPolicy::Password),
                    ..Default::default()
                },
            ),
            (
                "--password-length",
                Overrides {
                    first_boot_password_length: Some(24),
                    ..Default::default()
                },
            ),
            (
                "first_boot_password",
                Overrides {
                    first_boot_password: Some(PasswordSourceKind::Generated),
                    ..Default::default()
                },
            ),
            (
                "first_boot_password_hash",
                Overrides {
                    first_boot_password_hash: Some(SUPPLIED_HASH.to_string()),
                    ..Default::default()
                },
            ),
            (
                "first_boot_password_expire",
                Overrides {
                    first_boot_password_expire: Some(false),
                    ..Default::default()
                },
            ),
            (
                "ssh_authorized_keys",
                Overrides {
                    ssh_authorized_keys: Some(vec![TEST_KEY.to_string()]),
                    ..Default::default()
                },
            ),
        ] {
            let err = resolve_recipe(&root, "h96-max-m9/util", &ov)
                .expect_err("a u-boot build has no account axis");
            match err {
                ConfigError::OverrideNotApplicable { flag: got, .. } => assert_eq!(got, flag),
                other => panic!("expected OverrideNotApplicable for {flag}, got {other}"),
            }
        }
    }

    #[test]
    fn validate_locale_demands_a_codeset_and_rejects_shell_metacharacters() {
        for ok in ["C.UTF-8", "en_US.UTF-8", "sr_RS.UTF-8@latin", "ja_JP.UTF-8"] {
            assert!(validate_locale(ok).is_ok(), "{ok} should be a valid locale");
        }
        for bad in [
            "",                    // empty
            "de_DE",               // no codeset: locale-gen takes `<name> <codeset>` pairs
            "en_US.UTF-8; rm -rf", // shell metacharacters (it is written to a sourced file)
            "en_US.UTF-8\"$(id)",  // quote + substitution
            "../../etc/passwd",    // path shape
        ] {
            assert!(
                matches!(
                    validate_locale(bad),
                    Err(ConfigError::InvalidField { what: "locale", .. })
                ),
                "{bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn locale_codeset_is_the_half_after_the_dot_and_before_any_modifier() {
        assert_eq!(crate::model::locale_codeset("en_US.UTF-8"), Some("UTF-8"));
        assert_eq!(crate::model::locale_codeset("C.UTF-8"), Some("UTF-8"));
        // A modifier comes *after* the codeset: `sr_RS.UTF-8@latin UTF-8` is the real
        // /etc/locale.gen line, so the modifier must not be swept into the codeset.
        assert_eq!(
            crate::model::locale_codeset("sr_RS.UTF-8@latin"),
            Some("UTF-8")
        );
        assert_eq!(crate::model::locale_codeset("de_DE"), None);
        assert_eq!(crate::model::locale_codeset("de_DE."), None);
    }

    /// A [`BaseLayer`] with every key at the value a config root that omits it gets.
    ///
    /// Deserialized from an empty document rather than built field by field, so it
    /// stays the *real* set of defaults: a new key with a `#[serde(default)]` appears
    /// here automatically, and a new key without one fails this instead of silently
    /// giving tests a value no config root would produce.
    fn base_layer_fixture() -> BaseLayer {
        toml::from_str("").expect("every base.toml key has a default")
    }

    #[test]
    fn validate_ntp_server_rejects_anything_that_is_not_a_bare_host() {
        for ok in [
            "ntp.example.org",
            "0.debian.pool.ntp.org",
            "192.168.1.1",
            "fd00::1",
            "time-a_g.nist.gov",
        ] {
            assert!(
                validate_ntp_server(ok).is_ok(),
                "{ok} should be a valid NTP server"
            );
        }
        for bad in [
            "",                      // empty
            "ntp.example.org ntp2",  // whitespace: silently becomes two servers
            "ntp://ntp.example.org", // a scheme the resolver can never answer
            "https://ntp.example.org",
            "ntp.example.org:123", // the client is always configured for 123
            "192.168.1.1:123",
            "[fd00::1]",   // the bracketed form is for URLs and implies a port
            "[fd00::1]:1", // both at once
            "ntp.example.org/path",
            "ntp,example.org", // a comma is not a list separator here, a space is
        ] {
            assert!(
                matches!(
                    validate_ntp_server(bad),
                    Err(ConfigError::InvalidField {
                        what: "NTP server",
                        ..
                    })
                ),
                "{bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn ntp_servers_default_to_the_base_list_and_an_override_replaces_it() {
        let base = BaseLayer {
            ntp_servers: vec!["ntp.base".to_string()],
            ..base_layer_fixture()
        };

        // No override: the base list stands.
        let none = Overrides::default();
        assert_eq!(
            resolve_ntp_servers(&base, &none).unwrap(),
            vec!["ntp.base".to_string()]
        );

        // An override replaces rather than appends — the base entry is gone, not first.
        let replaced = Overrides {
            ntp_servers: Some(vec!["ntp.lan".to_string(), "192.168.1.1".to_string()]),
            ..Overrides::default()
        };
        assert_eq!(
            resolve_ntp_servers(&base, &replaced).unwrap(),
            vec!["ntp.lan".to_string(), "192.168.1.1".to_string()]
        );

        // `Some([])` is distinguishable from `None`: it drops what the base named and
        // returns the image to the distribution's own servers, which is the whole reason
        // the override is an `Option<Vec<_>>` rather than a `Vec<_>`.
        let cleared = Overrides {
            ntp_servers: Some(Vec::new()),
            ..Overrides::default()
        };
        assert!(resolve_ntp_servers(&base, &cleared).unwrap().is_empty());
    }

    #[test]
    fn an_invalid_ntp_server_fails_resolution_wherever_it_came_from() {
        let base = BaseLayer {
            ntp_servers: vec!["ntp.example.org:123".to_string()],
            ..base_layer_fixture()
        };
        assert!(matches!(
            resolve_ntp_servers(&base, &Overrides::default()),
            Err(ConfigError::InvalidField {
                what: "NTP server",
                ..
            })
        ));

        // And from an override, over a base that is perfectly fine.
        let good_base = BaseLayer {
            ntp_servers: vec!["ntp.example.org".to_string()],
            ..base_layer_fixture()
        };
        let bad_override = Overrides {
            ntp_servers: Some(vec!["ntp with a space".to_string()]),
            ..Overrides::default()
        };
        assert!(matches!(
            resolve_ntp_servers(&good_base, &bad_override),
            Err(ConfigError::InvalidField {
                what: "NTP server",
                ..
            })
        ));
    }

    #[test]
    fn validate_timezone_rejects_anything_that_escapes_the_zone_database() {
        for ok in [
            "UTC",
            "America/New_York",
            "Etc/GMT+5",
            "America/Argentina/Buenos_Aires",
        ] {
            assert!(validate_timezone(ok).is_ok(), "{ok} should be a valid zone");
        }
        for bad in [
            "",                         // empty
            "/etc/shadow",              // absolute: escapes /usr/share/zoneinfo
            "../../../etc/shadow",      // traversal: /etc/localtime would point at it
            "America/../../etc/shadow", // traversal mid-path
            "Europe/",                  // trailing separator
            "Europe/Ber lin",           // space
            "Europe/Berlin;id",         // shell metacharacter
        ] {
            assert!(
                matches!(
                    validate_timezone(bad),
                    Err(ConfigError::InvalidField {
                        what: "timezone",
                        ..
                    })
                ),
                "{bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn validate_keymap_rejects_what_a_sourced_shell_file_cannot_hold() {
        assert!(validate_keymap(&Keymap::from_layout("us")).is_ok());
        assert!(validate_keymap(&Keymap {
            layout: "us,de".into(), // XKB takes a layout list
            model: "pc105".into(),
            variant: "nodeadkeys".into(),
            options: "ctrl:nocaps,grp:alt_shift_toggle".into(),
        })
        .is_ok());

        // /etc/default/keyboard is sourced by console-setup, so a quote closes the
        // string and what follows runs as code on the target.
        let injected = Keymap {
            layout: "us\"; id #".into(),
            ..Keymap::from_layout("us")
        };
        assert!(matches!(
            validate_keymap(&injected),
            Err(ConfigError::InvalidField {
                what: "keymap layout",
                ..
            })
        ));
        let subst = Keymap {
            options: "$(id)".into(),
            ..Keymap::from_layout("us")
        };
        assert!(matches!(
            validate_keymap(&subst),
            Err(ConfigError::InvalidField {
                what: "keymap options",
                ..
            })
        ));
        assert!(matches!(
            validate_keymap(&Keymap::from_layout("")),
            Err(ConfigError::InvalidField {
                what: "keymap layout",
                ..
            })
        ));
    }

    #[test]
    fn validate_board_profile_rejects_what_its_config_file_cannot_express() {
        // The shipped profiles — the shapes this has to keep accepting.
        for ok in ["speedy", "speedy-libreboot", "veyron_speedy", "jerry.v2"] {
            validate_board_profile(ok).unwrap();
        }
        // The value is one setting of an INI file and the name of a profile, so a
        // newline would add a setting and a path would leave the profile database.
        for bad in [
            "speedy\nenable-system-hooks = False",
            "speedy; id",
            "speedy $(id)",
            "../../etc/passwd",
            "",
            "..",
        ] {
            assert!(
                matches!(
                    validate_board_profile(bad),
                    Err(ConfigError::InvalidField {
                        what: "board profile",
                        ..
                    })
                ),
                "accepted {bad:?}"
            );
        }
        // Every shipped depthcharge board resolves, so the rule is not narrower than
        // the config it has to admit.
        let root = repo_root();
        for device in ["asus-c201", "asus-c100p", "asus-chromebit-cs10"] {
            resolve_device(&root, device, &Overrides::default()).unwrap();
        }
    }

    /// The shape itself is `hostname::check`'s to test; what matters here is that a
    /// device having a bad one fails *resolution*, with the typed error naming the
    /// value — rather than reaching the image writer, which would render it verbatim.
    #[test]
    fn a_bad_hostname_is_a_typed_resolve_error() {
        validate_hostname("turing-rk1").unwrap();
        for bad in [
            "rk1\n10.0.0.1 deb.debian.org",
            "rk1 deb.debian.org",
            "rk_1",
            "",
        ] {
            match validate_hostname(bad) {
                Err(ConfigError::InvalidField { value, .. }) => assert_eq!(value, bad),
                other => panic!("{bad:?}: expected InvalidHostname, got {other:?}"),
            }
        }
    }

    /// The rule is not narrower than the config it has to admit: every shipped board
    /// resolves, on the image path and on the u-boot-only path that returns before
    /// the rootfs axes are touched.
    #[test]
    fn every_shipped_device_has_a_valid_hostname() {
        let root = repo_root();
        for device in root.list("devices").unwrap() {
            let build = resolve_device(&root, &device, &Overrides::default())
                .unwrap_or_else(|e| panic!("{device}: {e}"));
            validate_hostname(&image_of(&build).hostname)
                .unwrap_or_else(|e| panic!("{device} resolved an invalid hostname: {e}"));
        }
    }

    #[test]
    fn a_keymap_parses_from_a_bare_layout_or_a_table() {
        #[derive(serde::Deserialize)]
        struct Holder {
            keymap: Keymap,
        }

        // The common case: a layout code, everything else Debian's default.
        let bare: Holder = toml::from_str("keymap = \"us\"").unwrap();
        assert_eq!(bare.keymap, Keymap::from_layout("us"));

        // The full case: a table, with the unstated fields still defaulted.
        let table: Holder =
            toml::from_str("[keymap]\nlayout = \"gb\"\noptions = \"ctrl:nocaps\"\n").unwrap();
        assert_eq!(table.keymap.layout, "gb");
        assert_eq!(table.keymap.model, "pc105");
        assert_eq!(table.keymap.options, "ctrl:nocaps");

        // A typo in the table is an error, not a silently dropped field — which is the
        // whole reason this type has a hand-written Deserialize.
        let typo = toml::from_str::<Holder>("[keymap]\nlayout = \"gb\"\nvarient = \"extd\"\n");
        assert!(typo.is_err(), "an unknown keymap field must be rejected");
    }

    #[test]
    fn rk1_media_accel_recipe_resolves_expected_axes() {
        let root = repo_root();
        let b =
            resolve_recipe(&root, "turing-rk1/media-accel-forky", &Overrides::default()).unwrap();
        assert_eq!(b.arch, Arch::Arm64);
        assert_eq!(b.soc, Soc::Rk3588);
        assert_eq!(b.boot_method, BootMethod::RockchipRkbin);
        assert_eq!(image_of(&b).suite, "forky");
        assert_eq!(b.layout, Layout::Combined);
        // Both of the recipe's features resolve + pass the SoC/arch gates: the
        // capability, and the GPU userspace its Vulkan filter path needs.
        assert_eq!(
            image_of(&b).features,
            vec!["media-accel-rockchip", "vulkan"]
        );
        assert!(image_of(&b)
            .rootfs_packages
            .contains(&"mesa-vulkan-drivers".to_string()));
        // The shipped default is redistributable; no feature here asks otherwise.
        assert!(!image_of(&b).ffmpeg_nonfree);
        // media-accel-rockchip declares `requires_media_accel`, so the resolved
        // build contains the SoC's userspace + ffmpeg source trees (built as a unit).
        assert!(
            !image_of(&b).userspace.is_empty(),
            "media-accel build contains userspace sources"
        );
        assert!(
            image_of(&b).ffmpeg.is_some(),
            "media-accel build contains ffmpeg sources"
        );
        // The shipped media-accel-rockchip feature adds no third-party apt source.
        assert!(image_of(&b).apt_sources.is_empty());
        // Merged rootfs set: base packages + the feature's packages, base excludes.
        assert!(image_of(&b)
            .rootfs_packages
            .contains(&"openssh-server".to_string()));
        assert!(image_of(&b)
            .rootfs_packages
            .contains(&"ffmpeg-rk".to_string()));
        assert_eq!(image_of(&b).rootfs_exclude, vec!["isc-dhcp-client"]);
        assert_eq!(image_of(&b).kernel.id(), "rk3588-mainline-7.4");
        assert_eq!(b.kernel_dtb, "rockchip/rk3588-turing-rk1.dtb");
        // kernel fragments precede device fragments in apply order; the generated
        // baseline is first, then the hardening and the curated rockchip slices.
        let kernel = image_of(&b)
            .kernel
            .compiled()
            .expect("the RK1 compiles its kernel");
        assert_eq!(
            kernel.config_fragments,
            vec![
                "base/debian-arm64-7.4",
                "base/hardening-arm64",
                "soc/rk3588",
                "accel/full",
                "device/turing-rk1"
            ]
        );
        // The boot half resolves as the rkbin variant, containing the u-boot source,
        // the raw-gap offsets, and the SoC-inherited blob set.
        let boot = b.rkbin_boot().expect("the RK1 boots via rockchip-rkbin");
        assert_eq!(boot.uboot_ref, "v2026.10");
        assert_eq!(boot.uboot_defconfig, "turing-rk1-rk3588_defconfig");
        assert_eq!(boot.offsets.idbloader, "32KiB");
        assert_eq!(boot.offsets.uboot_itb, "8MiB");
        assert_eq!(boot.offsets.partitions, "16MiB");
        assert_eq!(boot.bl31.rkbin_file(), Some("rk3588_bl31_v1.56.elf"));
        assert!(b.depthcharge_boot().is_none());
    }

    /// The hardening options are a fragment of their own so that no kernel can lack them
    /// unnoticed, and no later fragment may take one back.
    #[test]
    fn every_compiled_arm64_kernel_is_hardened() {
        let root = repo_root();
        let read = |name: &str| {
            let path = root.path().join(format!("fragments/{name}.config"));
            crate::kconfig::KernelConfig::parse(&std::fs::read_to_string(path).unwrap())
        };
        let hardening = read("base/hardening-arm64");
        for recipe in [
            "turing-rk1/forky",
            "nanopi-r6s/forky",
            "h96-max-m9/media-accel",
            "rk3576-evb1-v10/forky",
            "radxa-zero-3e/forky",
            "eaidk-310/forky",
        ] {
            let build = resolve_recipe(&root, recipe, &Overrides::default()).unwrap();
            let fragments = image_of(&build)
                .kernel
                .compiled()
                .unwrap()
                .config_fragments
                .clone();
            let at = fragments
                .iter()
                .position(|f| f == "base/hardening-arm64")
                .unwrap_or_else(|| panic!("{recipe} has no hardening fragment"));
            for later in &fragments[at + 1..] {
                let later_config = read(later);
                let both: Vec<_> = hardening
                    .iter()
                    .filter(|(symbol, _)| later_config.iter().any(|(s, _)| s == *symbol))
                    .collect();
                assert!(both.is_empty(), "{recipe}: {later} sets {both:?}");
            }
        }
    }

    #[test]
    fn rk1_base_recipe_keeps_the_accel_kernel_but_no_media_userspace() {
        // The base image is the media-accel build minus the Rockchip userspace: the
        // capability still ships, because the accel patch series and the accel/full
        // kconfig live on the kernel axis, not the feature. A base build has the
        // same kernel (VEPU/VDPU/RGA + NPU drivers) and only omits the ffmpeg-rk / MPP
        // / RGA userspace, which installs later from the media-accel debs.
        let root = repo_root();
        let b = resolve_recipe(&root, "turing-rk1/forky", &Overrides::default()).unwrap();
        assert_eq!(image_of(&b).suite, "forky");
        assert!(
            image_of(&b).features.is_empty(),
            "a base recipe selects no features"
        );
        // No feature sets `requires_media_accel`, so no userspace/ffmpeg source trees
        // are scheduled and no media userspace is installed in the rootfs.
        assert!(
            image_of(&b).userspace.is_empty(),
            "base contains no userspace sources"
        );
        assert!(
            image_of(&b).ffmpeg.is_none(),
            "base contains no ffmpeg sources"
        );
        assert!(!image_of(&b)
            .rootfs_packages
            .contains(&"ffmpeg-rk".to_string()));
        assert!(image_of(&b)
            .rootfs_packages
            .contains(&"openssh-server".to_string()));
        // The kernel is the accel kernel: accel/full is present exactly as on the
        // media-accel build. This split — capability in the kernel, userspace in the
        // feature — is what lets a base image light up transcode later.
        let kernel = image_of(&b)
            .kernel
            .compiled()
            .expect("the RK1 compiles its kernel");
        assert!(kernel.config_fragments.contains(&"accel/full".to_string()));
        assert_eq!(image_of(&b).kernel.id(), "rk3588-mainline-7.4");
    }

    #[test]
    fn a_capability_feature_contributes_its_kernel_patch_series_and_fragment() {
        // The whole point of the feature reaching the kernel: `media-accel-v4l2` needs
        // an out-of-tree RGA driver, so it includes both the series that adds the source
        // and the fragment that compiles it. Neither is on the RK3576 kernel or the
        // board, so a build that does not select the capability gets neither — even
        // though this board does have a kernel series and an accel fragment of its
        // own, which is what makes the RGA pair's absence meaningful.
        let root = repo_root();
        let base = resolve_recipe(&root, "h96-max-m9/forky", &Overrides::default()).unwrap();
        let base_k = image_of(&base).kernel.compiled().unwrap();
        assert_eq!(
            base_k.patch_series,
            vec!["rk3576-fixes".to_string(), "rk3576-npu".to_string()]
        );
        assert!(!base_k
            .config_fragments
            .contains(&"accel/rk3576-rga".to_string()));

        let accel = resolve_recipe(
            &root,
            "h96-max-m9/forky",
            &Overrides {
                features: Some(vec!["media-accel-v4l2".into()]),
                ..Overrides::default()
            },
        )
        .unwrap();
        let k = image_of(&accel).kernel.compiled().unwrap();
        // Composed last: after the kernel's own series, then the device's, then the
        // feature's — the same low-to-high order the fragments follow. The feature
        // contributes two: the RGA driver's series and the ffmpeg-scope one, in the
        // order it lists them.
        assert_eq!(
            k.patch_series,
            vec![
                "rk3576-fixes".to_string(),
                "rk3576-npu".to_string(),
                "rk3576-rga".to_string(),
                "rk3576-media".to_string()
            ]
        );
        assert_eq!(
            k.config_fragments,
            vec![
                "base/debian-arm64-7.4".to_string(),
                "base/hardening-arm64".to_string(),
                "soc/rk3576".to_string(),
                "device/h96-max-m9".to_string(),
                "accel/rk3576-npu".to_string(),
                "accel/rk3576-rga".to_string(),
            ]
        );
    }

    #[test]
    fn a_soc_declaring_only_some_userspace_trees_resolves_just_those() {
        // The SoC's declared trees are its capability statement, and an absent tree is
        // a fact about the hardware: RK3576 has no vendor `mpp_service` for MPP to bind
        // and a panfrost GPU that takes Mesa rather than libmali, so it declares
        // neither — and no graft applies to its ffmpeg either.
        let root = repo_root();
        let b = resolve_recipe(
            &root,
            "h96-max-m9/forky",
            &Overrides {
                features: Some(vec!["media-accel-v4l2".into()]),
                ..Overrides::default()
            },
        )
        .unwrap();
        let us = &image_of(&b).userspace;
        let has = |name: &str| us.iter().any(|t| t.name == name);
        assert!(!has("mpp"), "no vendor mpp_service on this SoC");
        assert!(
            !has("libmali"),
            "the GPU userspace is Mesa, from the mirror"
        );
        assert!(has("librga"), "RGA is the one vendor tree this SoC builds");
        let ff = image_of(&b)
            .ffmpeg
            .as_ref()
            .expect("the capability builds ffmpeg");
        assert!(ff.rockchip.is_none(), "the base tree builds unmodified");
    }

    #[test]
    fn a_feature_needing_a_compiled_kernel_is_rejected_against_a_distro_one() {
        // A distro-package kernel merges no kconfig and applies no series, so the
        // capability's driver would never be built — the feature would install its
        // userspace against hardware support that is not there. Named for the feature,
        // since the fix is to drop it or change kernel, not to edit the device.
        let feature = crate::feature::Feature {
            description: "test".into(),
            packages: vec![],
            exclude: vec![],
            requires_soc: vec![],
            requires_arch: vec![],
            apt_sources: vec![],
            extra_debs: vec![],
            ffmpeg_libs: vec![],
            apps: vec![],
            conflicts: vec![],
            provides: vec![],
            requires_capability: vec![],
            requires_media_accel: false,
            ffmpeg_nonfree: false,
            config_fragments: vec!["accel/whatever".into()],
            patch_series: vec![],
            caveats: vec![],
            expect: vec![],
        };
        let selected = [("cap".to_string(), feature)];
        let (frags, series) = crate::feature::kernel_contributions(&selected);
        assert_eq!(frags, vec!["accel/whatever".to_string()]);
        assert!(series.is_empty());
        assert_eq!(
            crate::feature::first_contributing_kernel_input(&selected),
            Some(("cap", "config_fragments"))
        );
        // And the resolve-time rejection, on a synthetic config: a distro kernel plus a
        // feature that contributes a fragment. The feature has no SoC gate, so the
        // failure is unambiguously this one and not an earlier gate.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        for sub in [
            "arches",
            "socs",
            "boot-methods",
            "devices",
            "kernels",
            "features",
        ] {
            std::fs::create_dir_all(p.join(sub)).unwrap();
        }
        std::fs::write(
            p.join("arches/armv7.toml"),
            "kernel_arch = \"arm\"\n\
             kbuild_image = \"arch/arm/boot/zImage\"\ncross_compile = \"\"\n",
        )
        .unwrap();
        std::fs::write(p.join("base.toml"), "packages = []\nexclude = []\n").unwrap();
        crate::distro::write_test_distro(p);
        std::fs::write(
            p.join("socs/rk3288.toml"),
            "description = \"soc\"\narch = \"armv7\"\ndt_dir = \"rockchip\"\n",
        )
        .unwrap();
        std::fs::write(
            p.join("boot-methods/depthcharge.toml"),
            "description = \"dc\"\nsupported_socs = [\"rk3288\"]\nkpart_offset = \"12MiB\"\nkpart_size = \"16MiB\"\n\
             kpart_slots = 2\nkpart_priority = 10\n\
             kpart_tries = 5\nkpart_successful = true\ncmdline = \"ro\"\n",
        )
        .unwrap();
        std::fs::write(
            p.join("kernels/k.toml"),
            "flavor = \"distro-package\"\npackage = \"linux-image-armmp\"\n\
             supported_socs = [\"rk3288\"]\n",
        )
        .unwrap();
        std::fs::write(
            p.join("features/cap.toml"),
            "description = \"a capability whose driver is out-of-tree\"\n\
             config_fragments = [\"accel/whatever\"]\n",
        )
        .unwrap();
        std::fs::write(
            p.join("devices/dev.toml"),
            "description = \"d\"\nsoc = \"rk3288\"\nboot_method = \"depthcharge\"\n\
             supported_boot_methods = [\"depthcharge\"]\nkernel_dtb = \"rockchip/d.dtb\"\n\
             device_config_fragments = []\nsupported_kernels = [\"k\"]\n\
             default_kernel = \"k\"\nsupported_suites = [\"*\"]\n\
             default_suite = \"forky\"\ndefault_layout = \"combined\"\n\
             hostname = \"d\"\nimage_size = \"4G\"\n\n[depthcharge]\nboard = \"d\"\n\
             supported_boards = [\"d\"]\n",
        )
        .unwrap();
        let synthetic = ConfigRoot::new(p);
        let err = resolve_device(
            &synthetic,
            "dev",
            &Overrides {
                features: Some(vec!["cap".into()]),
                ..Overrides::default()
            },
        )
        .unwrap_err();
        match err {
            ConfigError::FeatureNeedsCompiledKernel {
                feature,
                kernel,
                what,
            } => {
                assert_eq!(feature, "cap");
                assert_eq!(kernel, "k");
                assert_eq!(what, "config_fragments");
            }
            other => panic!("expected FeatureNeedsCompiledKernel, got {other:?}"),
        }
    }

    #[test]
    fn rk1_trixie_variants_resolve_the_accel_kernel_over_trixie() {
        // The forky/trixie split is purely the Debian userland: every source pin
        // (kernel, u-boot, userspace, ffmpeg, blobs) is suite-independent, so only the
        // rootfs suite changes. Both trixie variants resolve, have the accel kernel,
        // and differ from their forky siblings only in `suite`.
        let root = repo_root();

        let base = resolve_recipe(&root, "turing-rk1/trixie", &Overrides::default()).unwrap();
        assert_eq!(image_of(&base).suite, "trixie");
        // The suite that archives the build's `.deb`s follows the image's own, so this
        // image's u-boot deb is produced by trixie's `dpkg` rather than by whatever the
        // device happens to default to — the board's default is forky.
        assert_eq!(base.packaging_suite, "trixie");
        assert_eq!(
            root.device("turing-rk1").unwrap().default_suite,
            "forky",
            "the assertion above only distinguishes the two while these differ"
        );
        assert!(image_of(&base).features.is_empty());
        assert!(image_of(&base).userspace.is_empty());
        assert!(image_of(&base)
            .kernel
            .compiled()
            .unwrap()
            .config_fragments
            .contains(&"accel/full".to_string()));

        let accel = resolve_recipe(
            &root,
            "turing-rk1/media-accel-trixie",
            &Overrides::default(),
        )
        .unwrap();
        assert_eq!(image_of(&accel).suite, "trixie");
        // The same feature pair as the forky sibling — the media-accel recipes include
        // the GPU userspace on both suites.
        assert_eq!(
            image_of(&accel).features,
            vec!["media-accel-rockchip", "vulkan"]
        );
        assert!(
            !image_of(&accel).userspace.is_empty(),
            "the media-accel variant contains userspace"
        );
        assert!(image_of(&accel).ffmpeg.is_some());
    }

    #[test]
    fn cli_override_beats_device_default() {
        let root = repo_root();
        let ov = Overrides {
            suite: Some("trixie".to_string()),
            layout: Some(Layout::Split),
            ..Default::default()
        };
        let b = resolve_device(&root, "turing-rk1", &ov).unwrap();
        assert_eq!(image_of(&b).suite, "trixie");
        assert_eq!(b.layout, Layout::Split);
    }

    #[test]
    fn c201_recipe_resolves_a_depthcharge_board_with_a_distro_kernel() {
        let root = repo_root();
        let b = resolve_recipe(&root, "asus-c201/forky", &Overrides::default()).unwrap();
        assert_eq!(b.arch, Arch::Armv7);
        assert_eq!(b.arch.debian_arch(), "armhf");
        assert_eq!(b.soc, Soc::Rk3288);
        assert_eq!(b.boot_method, BootMethod::Depthcharge);
        assert_eq!(image_of(&b).suite, "forky");

        // The kernel is Debian's: no source, no fragments, no patches — and the
        // package joins the rootfs set, which is how it gets installed and pinned.
        assert!(!b.compiles_kernel());
        let k = &image_of(&b).kernel;
        assert_eq!(k.id(), "debian-armmp");
        assert!(k.patch_series().is_empty());
        assert!(k.compiled().is_none());
        assert!(image_of(&b)
            .rootfs_packages
            .contains(&"linux-image-armmp".to_string()));

        // The boot half is the kernel slots, with the bits that make the firmware boot
        // one of them. These are the values read back off the image that boots the unit.
        assert!(b.rkbin_boot().is_none(), "this board has no rkbin chain");
        let boot = b.depthcharge_boot().expect("a depthcharge board");
        assert_eq!(
            boot.board, "speedy",
            "the stock profile, which boots both firmwares"
        );
        assert_eq!(boot.kpart.offset, "12MiB");
        assert_eq!(boot.kpart.size, "16MiB");
        assert_eq!(boot.kpart.flags, 0x015A_0000_0000_0000);
        // Two slots, and this is the assertion that keeps kernel upgrades survivable:
        // `depthchargectl` writes the slot it is NOT booted from, so a kernel that fails
        // to come up leaves the previous one intact for the firmware to fall back to. At
        // one slot it would have to overwrite the running kernel in place, and a bad
        // upgrade would need external media to recover.
        assert_eq!(
            boot.kpart.slots, 2,
            "an A/B pair — the spare is the rollback"
        );
        assert_eq!(
            boot.rootfs_offset, "44MiB",
            "derived: behind both 16 MiB slots (12 + 16 + 16), not behind one"
        );
        assert!(
            !boot.cmdline.contains("root="),
            "root= is depthchargectl's to derive"
        );
        // The console gate is signed in with the rest of the cmdline. It has to be:
        // this value lives inside the vboot signature, so it cannot be edited on the
        // device — a board that shipped a verbose console would need a reflash.
        assert!(
            boot.cmdline.contains(CONSOLE_LOGLEVEL_ARG),
            "the console gate reaches a signed cmdline too: {}",
            boot.cmdline
        );

        // A laptop whose primary link is wifi: NetworkManager manages the interfaces, so
        // the base layer's dhcpcd is dropped rather than left to fight it.
        assert!(image_of(&b)
            .rootfs_packages
            .contains(&"network-manager".to_string()));
        assert!(!image_of(&b).rootfs_packages.contains(&"dhcpcd".to_string()));
        assert!(image_of(&b).rootfs_exclude.contains(&"dhcpcd".to_string()));
        // The boot method brings the tool that signs the kernel, on the build host and
        // on the running board alike.
        assert!(image_of(&b)
            .rootfs_packages
            .contains(&"depthcharge-tools".to_string()));

        // The RK3288 has no Rockchip media-accel stack, so nothing pulls those sources.
        assert!(image_of(&b).userspace.is_empty());
        assert!(image_of(&b).ffmpeg.is_none());
    }

    #[test]
    fn compiling_from_source_is_the_union_of_the_three_things_a_build_can_compile() {
        // The predicate the host preflight is driven by, asserted over the shipped
        // recipes rather than a fixture — the three shapes it has to separate all exist.
        let root = repo_root();
        let compile = |r: &str| {
            resolve_recipe(&root, r, &Overrides::default())
                .unwrap()
                .compiles_from_source()
        };

        // A kernel and a bootloader and the accel stack: every clause true.
        assert!(compile("turing-rk1/media-accel-forky"));
        // No image at all, so no kernel and no userspace — but a bootloader is compiled,
        // which is why this is a union rather than `compiles_kernel`. Getting it wrong
        // here would tell a `deliverable = uboot` operator that their host needs nothing
        // while the build reached for `git` and an overlay.
        let loader = resolve_recipe(&root, "rk3576-generic/loader", &Overrides::default()).unwrap();
        assert!(!loader.compiles_kernel());
        assert!(
            loader.image.is_none(),
            "a bootloader deliverable has no image axis"
        );
        assert!(loader.compiles_from_source());
        // Debian's kernel, the board's own firmware, no accel stack: the one shape that
        // asks its host for neither `git` nor an unprivileged overlay.
        assert!(!compile("asus-c201/forky"));
    }

    #[test]
    fn the_libreboot_variant_pairs_its_profile_with_the_slot_that_profile_needs() {
        // A board profile bounds the payload the *firmware* accepts; the slot bounds
        // what the *image* can contain. Selecting the 32 MiB profile without the 32 MiB
        // slot gains nothing, so the two travel together on one device — and the rootfs
        // offset follows the slots rather than being authored beside them.
        let root = repo_root();
        let b = resolve_recipe(&root, "asus-c201-libreboot/forky", &Overrides::default()).unwrap();
        let boot = b.depthcharge_boot().expect("a depthcharge board");
        assert_eq!(boot.board, "speedy-libreboot");
        assert_eq!(
            boot.kpart.size, "32MiB",
            "the device overrides the method's"
        );
        assert_eq!(boot.kpart.offset, "12MiB", "inherited from the method");
        assert_eq!(
            boot.rootfs_offset, "76MiB",
            "derived from the wider slots: 12 + 32 + 32"
        );
        // And the slot is put to use: the wider budget is what lets the initramfs take
        // the compressor that costs bytes and saves boot time.
        assert_eq!(boot.initramfs_compress, InitramfsCompress::Zstd);

        // Everything the variant does not restate is the C201's, including the DTB and
        // the keymap — the point of extending rather than copying.
        let stock = resolve_recipe(&root, "asus-c201/forky", &Overrides::default()).unwrap();
        assert_eq!(
            stock.depthcharge_boot().unwrap().initramfs_compress,
            InitramfsCompress::Xz,
            "a 16 MiB slot still has to trade boot time for margin"
        );
        assert_eq!(b.kernel_dtb, stock.kernel_dtb);
        assert_eq!(b.arch, stock.arch);
        assert_eq!(
            image_of(&b).rootfs_packages,
            image_of(&stock).rootfs_packages
        );
    }

    #[test]
    fn a_recipe_selects_a_board_profile_the_device_offers() {
        // The recipe axis A3 added: a profile that needs no geometry of its own is a
        // recipe field, checked against the device's `supported_boards` like a `--board`
        // override. The stock C201 offers both profiles, so it can be asked for either.
        let root = repo_root();
        let recipe: Recipe = toml::from_str(
            "device = \"asus-c201\"\nkernel = \"debian-armmp\"\nsuite = \"forky\"\n\
             board = \"speedy-libreboot\"\nlayout = \"combined\"\nimage_size = \"2G\"\n",
        )
        .unwrap();
        assert_eq!(recipe.board.as_deref(), Some("speedy-libreboot"));

        // And a profile the device does not offer is refused rather than passed to
        // depthchargectl to fail against its own database.
        let ov = Overrides {
            board: Some("mickey".into()),
            ..Default::default()
        };
        match resolve_device(&root, "asus-c201", &ov).unwrap_err() {
            ConfigError::UnknownBoardProfile { board, .. } => assert_eq!(board, "mickey"),
            other => panic!("expected UnknownBoardProfile, got {other}"),
        }
    }

    #[test]
    fn the_trixie_recipe_differs_only_in_the_suite() {
        // One distro-kernel definition serves both releases: the *suite* picks the
        // version (forky 7.1.x, trixie 6.12.x), which is the whole point of not
        // authoring a kernel per release.
        let root = repo_root();
        let b = resolve_recipe(&root, "asus-c201/trixie", &Overrides::default()).unwrap();
        assert_eq!(image_of(&b).suite, "trixie");
        assert_eq!(image_of(&b).kernel.id(), "debian-armmp");
        assert_eq!(b.device, "asus-c201");
    }

    #[test]
    fn a_veyron_sibling_is_a_device_file_and_nothing_else() {
        // The claim the SoC layer exists to make. The Veyron boards share a radio, an
        // initramfs, a network stack and an audio codec; they differ in a DTB, a
        // depthcharge profile, and a hostname. So a new board in the family must resolve
        // to the *same* rootfs as the board that was validated on hardware — if a
        // sibling needed packages of its own, the family layer would be a fiction.
        let root = repo_root();
        let c201 = resolve_recipe(&root, "asus-c201/forky", &Overrides::default()).unwrap();
        let c100p = resolve_recipe(&root, "asus-c100p/forky", &Overrides::default()).unwrap();
        let cs10 =
            resolve_recipe(&root, "asus-chromebit-cs10/forky", &Overrides::default()).unwrap();

        for b in [&c100p, &cs10] {
            assert_eq!(image_of(b).rootfs_packages, image_of(&c201).rootfs_packages);
            assert_eq!(image_of(b).rootfs_exclude, image_of(&c201).rootfs_exclude);
            assert_eq!(b.arch, Arch::Armv7);
            assert_eq!(b.soc, Soc::Rk3288);
            assert_eq!(b.boot_method, BootMethod::Depthcharge);
            // Debian's kernel, so nothing is compiled and no DTB is built: the board's
            // device tree is already upstream.
            assert!(!b.compiles_kernel());
            assert_eq!(image_of(b).kernel.id(), "debian-armmp");
            // Same kernel-partition geometry and cmdline — those are the boot method's,
            // not the board's.
            let boot = b.depthcharge_boot().expect("a depthcharge board");
            let c201_boot = c201.depthcharge_boot().unwrap();
            assert_eq!(boot.kpart.offset, c201_boot.kpart.offset);
            assert_eq!(boot.kpart.flags, c201_boot.kpart.flags);
            assert_eq!(boot.cmdline, c201_boot.cmdline);
        }

        // And the deltas are exactly the three that make it a different board.
        assert_eq!(c100p.kernel_dtb, "rockchip/rk3288-veyron-minnie.dtb");
        assert_eq!(c100p.depthcharge_boot().unwrap().board, "minnie");
        assert_eq!(image_of(&c100p).hostname, "asus-c100p");

        assert_eq!(cs10.kernel_dtb, "rockchip/rk3288-veyron-mickey.dtb");
        assert_eq!(cs10.depthcharge_boot().unwrap().board, "mickey");
        assert_eq!(image_of(&cs10).hostname, "asus-chromebit-cs10");
    }

    #[test]
    fn the_chromebit_declares_a_keymap_despite_having_no_keyboard() {
        // Not an oversight, and the reason is the distinction `keymap` is *for*. The
        // field asks "does a console keymap configure anything on this board?", not
        // "does the board ship a keyboard". The Chromebit drives an HDMI console that a
        // USB keyboard is the only way to type at — so a layout is as meaningful there
        // as on a laptop. A headless board (the RK1) is the case that declares none.
        let root = repo_root();
        let cs10 = resolve_device(&root, "asus-chromebit-cs10", &Overrides::default()).unwrap();
        assert_eq!(
            image_of(&cs10).keymap.as_ref().map(|k| k.layout.as_str()),
            Some("us")
        );

        let rk1 = resolve_device(&root, "turing-rk1", &Overrides::default()).unwrap();
        assert!(
            image_of(&rk1).keymap.is_none(),
            "a headless board defaults no layout"
        );
    }

    #[test]
    fn a_stock_only_board_offers_exactly_one_profile() {
        // depthcharge-tools ships a libreboot profile for `speedy` and for no other
        // Veyron. The two new boards therefore support one profile each, and asking for
        // the C201's is rejected here rather than by firmware that silently declines to
        // boot the image.
        let root = repo_root();
        for (device, profile) in [("asus-c100p", "minnie"), ("asus-chromebit-cs10", "mickey")] {
            let b = resolve_device(&root, device, &Overrides::default()).unwrap();
            assert_eq!(b.depthcharge_boot().unwrap().board, profile);

            let ov = Overrides {
                board: Some("speedy-libreboot".to_string()),
                ..Default::default()
            };
            match resolve_device(&root, device, &ov).unwrap_err() {
                ConfigError::UnknownBoardProfile { supported, .. } => {
                    assert!(supported.contains(profile));
                }
                other => panic!("expected UnknownBoardProfile, got {other:?}"),
            }
        }
    }

    #[test]
    fn the_board_profile_is_selectable_and_validated() {
        let root = repo_root();
        // A unit running libreboot takes the other profile.
        let ov = Overrides {
            board: Some("speedy-libreboot".to_string()),
            ..Default::default()
        };
        let b = resolve_device(&root, "asus-c201", &ov).unwrap();
        assert_eq!(b.depthcharge_boot().unwrap().board, "speedy-libreboot");

        // A profile the device does not support is rejected here rather than producing
        // an image the firmware silently refuses to boot.
        let ov = Overrides {
            board: Some("kevin".to_string()),
            ..Default::default()
        };
        match resolve_device(&root, "asus-c201", &ov).unwrap_err() {
            ConfigError::UnknownBoardProfile {
                device,
                board,
                supported,
            } => {
                assert_eq!(device, "asus-c201");
                assert_eq!(board, "kevin");
                assert!(supported.contains("speedy"));
            }
            other => panic!("expected UnknownBoardProfile, got {other:?}"),
        }
    }

    #[test]
    fn a_depthcharge_board_cannot_split_its_bootloader_off() {
        // `split` puts the bootloader on a different medium from the rootfs. This board
        // has no bootloader boot2deb builds, and the firmware finds its kernel by scanning the
        // GPT of the disk it will root from — so there is nothing to split.
        let root = repo_root();
        let ov = Overrides {
            layout: Some(Layout::Split),
            ..Default::default()
        };
        match resolve_device(&root, "asus-c201", &ov).unwrap_err() {
            ConfigError::UnsupportedLayout {
                boot_method,
                layout,
                ..
            } => {
                assert_eq!(boot_method, "depthcharge");
                assert_eq!(layout, "split");
            }
            other => panic!("expected UnsupportedLayout, got {other:?}"),
        }
    }

    #[test]
    fn a_depthcharge_board_has_no_loader_to_select() {
        // The firmware loads the signed kernel itself, so the image has no loader, and a
        // selection is named rather than ignored.
        let root = repo_root();
        let b = resolve_device(&root, "asus-c201", &Overrides::default()).unwrap();
        assert_eq!(b.image.unwrap().loader, None);
        let ov = Overrides {
            loader: Some(Loader::Efi),
            ..Default::default()
        };
        match resolve_device(&root, "asus-c201", &ov).unwrap_err() {
            ConfigError::LoaderWithoutChoice {
                boot_method,
                loader,
                ..
            } => {
                assert_eq!(boot_method, "depthcharge");
                assert_eq!(loader, "efi");
            }
            other => panic!("expected LoaderWithoutChoice, got {other:?}"),
        }
    }

    /// The shipped rkbin boards default to extlinux, and every one of them resolves
    /// the efi loader with the shipped loader layer.
    #[test]
    fn a_shipped_rkbin_board_defaults_to_extlinux_and_resolves_efi() {
        let root = repo_root();
        let b = resolve_device(&root, "turing-rk1", &Overrides::default()).unwrap();
        // extlinux reads its menu off the rootfs, so the image has no boot volume.
        assert_eq!(b.as_image().unwrap().boot_volume(), None);
        assert_eq!(b.image.unwrap().loader, Some(ResolvedLoader::Extlinux));
        let ov = Overrides {
            loader: Some(Loader::Efi),
            ..Default::default()
        };
        let b = resolve_device(&root, "turing-rk1", &ov).unwrap();
        let (kind, size) = b.as_image().unwrap().boot_volume().expect("efi has an ESP");
        assert_eq!(kind, BootVolume::Esp);
        assert_eq!(kind.mount_point(), ESP_MOUNT_POINT);
        assert_eq!(kind.describe(), "EFI system partition");
        assert!(size.ends_with("MiB"), "{size}");
        assert_eq!(b.boot.partition_table().to_string(), "GPT");
        let image = b.image.unwrap();
        let Some(ResolvedLoader::Efi(efi)) = &image.loader else {
            panic!("efi was selected");
        };
        assert_eq!(efi.arch.grub_package, "grub-efi-arm64");
        assert!(image
            .rootfs_packages
            .contains(&"grub-efi-arm64".to_string()));
        assert!(image
            .expectations
            .iter()
            .any(|g| g.scope == ExpectScope::Loader && g.name == "efi"));
    }

    #[test]
    fn a_depthcharge_cmdline_may_not_contain_a_percent_or_a_root() {
        // Both rules are the hardware talking. depthchargectl round-trips the computed
        // cmdline through a ConfigParser that rejects a raw `%` outright — no escaping
        // works — and it derives root from /etc/fstab, stripping any root that
        // disagrees. Either mistake yields an image that boots and finds no disk.
        for bad in [
            "console=tty1 root=PARTUUID=%U/PARTNROFF=1",
            "console=tty1 ro root=PARTUUID=1234",
            "console=tty1 kern_guid=%U",
        ] {
            assert!(
                matches!(
                    validate_depthcharge_cmdline(bad),
                    Err(ConfigError::InvalidField {
                        what: "kernel cmdline",
                        ..
                    })
                ),
                "{bad:?} must be rejected"
            );
        }
        // What the shipped board actually has.
        assert!(
            validate_depthcharge_cmdline("console=tty1 rootwait ro sysctl.kernel.panic=30").is_ok()
        );
    }

    #[test]
    fn a_device_kernel_cmdline_is_trimmed_and_shell_safe() {
        // Absent and blank both resolve to empty — the generated cmdline stands alone.
        assert_eq!(validate_kernel_cmdline(None).unwrap(), "");
        assert_eq!(validate_kernel_cmdline(Some("  ")).unwrap(), "");
        // A real value is trimmed and passed through.
        assert_eq!(
            validate_kernel_cmdline(Some(" video=HDMI-A-1:d cpuidle.off=1 ")).unwrap(),
            "video=HDMI-A-1:d cpuidle.off=1"
        );
        // The value is written inside a double-quoted assignment in a shell-sourced file
        // (board.conf), so shell-active characters, control characters, and a
        // second `root=` source of truth are all typed errors at resolve time.
        for bad in [
            "quiet \"splash\"",
            "arg=$(reboot)",
            "arg=`id`",
            "path=a\\b",
            "line1\nline2",
            "ro root=LABEL=other",
        ] {
            assert!(
                matches!(
                    validate_kernel_cmdline(Some(bad)),
                    Err(ConfigError::InvalidField {
                        what: "kernel cmdline",
                        ..
                    })
                ),
                "{bad:?} must be rejected"
            );
        }
    }

    #[test]
    fn a_device_kernel_cmdline_reaches_the_resolved_build() {
        // The shipped boards declare no extra arguments, so the resolved value is
        // empty — the field's default must not invent one.
        let root = repo_root();
        let b = resolve_device(&root, "turing-rk1", &Overrides::default()).unwrap();
        assert_eq!(b.kernel_cmdline, "");
    }

    #[test]
    fn unknown_kernel_is_rejected() {
        let root = repo_root();
        let ov = Overrides {
            kernel: Some("rk3588-mainline-9.9".to_string()),
            ..Default::default()
        };
        let err = resolve_device(&root, "turing-rk1", &ov).unwrap_err();
        assert!(matches!(err, ConfigError::UnknownKernelForDevice { .. }));
    }

    #[test]
    fn unsupported_boot_method_is_rejected() {
        let root = repo_root();
        let ov = Overrides {
            boot_method: Some(BootMethod::Depthcharge),
            ..Default::default()
        };
        let err = resolve_device(&root, "turing-rk1", &ov).unwrap_err();
        assert!(matches!(err, ConfigError::UnsupportedBootMethod { .. }));
    }

    #[test]
    fn invalid_image_size_is_rejected_at_resolve() {
        let root = repo_root();
        // A typo'd size fails at resolve, not deep in the image stage.
        let ov = Overrides {
            image_size: Some("2GB!".to_string()),
            ..Default::default()
        };
        assert!(matches!(
            resolve_device(&root, "turing-rk1", &ov).unwrap_err(),
            ConfigError::InvalidSize { .. }
        ));
        // A zero-size image is not buildable.
        let ov = Overrides {
            image_size: Some("0".to_string()),
            ..Default::default()
        };
        assert!(matches!(
            resolve_device(&root, "turing-rk1", &ov).unwrap_err(),
            ConfigError::InvalidSize { .. }
        ));
    }

    #[test]
    fn duplicate_feature_is_rejected() {
        let root = repo_root();
        let ov = Overrides {
            features: Some(vec![
                "media-accel-rockchip".to_string(),
                "media-accel-rockchip".to_string(),
            ]),
            ..Default::default()
        };
        assert!(matches!(
            resolve_device(&root, "turing-rk1", &ov).unwrap_err(),
            ConfigError::DuplicateFeature { .. }
        ));
    }

    #[test]
    fn missing_device_is_not_found() {
        let root = repo_root();
        let err = resolve_device(&root, "no-such-device", &Overrides::default()).unwrap_err();
        assert!(matches!(err, ConfigError::NotFound { kind: "device", .. }));
    }

    #[test]
    fn each_boot_method_requires_only_its_own_fields() {
        // The whole point of the tagged layer: a board is asked for what its boot
        // method reads, and nothing else. The RK1 must supply a u-boot defconfig and an
        // rkbin blob set; the C201 must supply neither, and supplies a board profile
        // instead. Resolving both proves each requirement is scoped, and the reverse —
        // omitting a *required* field — is covered by MissingBootField below.
        let root = repo_root();
        let rk1 = resolve_device(&root, "turing-rk1", &Overrides::default()).unwrap();
        let rk1_boot = rk1.rkbin_boot().unwrap();
        assert!(!rk1_boot.uboot_defconfig.is_empty());
        assert!(rk1_boot.bl31.rkbin_file().is_some_and(|f| !f.is_empty()));

        let c201 = resolve_device(&root, "asus-c201", &Overrides::default()).unwrap();
        assert!(c201.depthcharge_boot().is_some());
        // And the C201's device file genuinely contains neither — this is not an
        // inherited default quietly filling in.
        let device = root.device("asus-c201").unwrap();
        assert!(device.uboot_defconfig.is_none());
        assert_eq!(device.rkbin, RkbinLayer::default());
    }

    #[test]
    fn a_board_missing_its_boot_methods_required_field_is_a_typed_error() {
        // The error gives the method that wants the field, not "every device needs
        // this" — because it does not.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        for sub in ["arches", "socs", "boot-methods", "devices", "kernels"] {
            std::fs::create_dir_all(p.join(sub)).unwrap();
        }
        std::fs::write(
            p.join("arches/armv7.toml"),
            "kernel_arch = \"arm\"\n\
             kbuild_image = \"arch/arm/boot/zImage\"\ncross_compile = \"\"\n",
        )
        .unwrap();
        std::fs::write(p.join("base.toml"), "packages = []\nexclude = []\n").unwrap();
        crate::distro::write_test_distro(p);
        std::fs::write(
            p.join("socs/rk3288.toml"),
            "description = \"soc\"\narch = \"armv7\"\ndt_dir = \"rockchip\"\n",
        )
        .unwrap();
        std::fs::write(
            p.join("boot-methods/depthcharge.toml"),
            "description = \"dc\"\nsupported_socs = [\"rk3288\"]\nkpart_offset = \"12MiB\"\nkpart_size = \"16MiB\"\n\
             kpart_slots = 2\nkpart_priority = 10\n\
             kpart_tries = 5\nkpart_successful = true\ncmdline = \"ro\"\n",
        )
        .unwrap();
        std::fs::write(
            p.join("kernels/k.toml"),
            "flavor = \"distro-package\"\npackage = \"linux-image-armmp\"\n\
             supported_socs = [\"rk3288\"]\n",
        )
        .unwrap();
        // A depthcharge board with no [depthcharge] block: nothing would know which
        // firmware to sign for.
        std::fs::write(
            p.join("devices/dev.toml"),
            "description = \"d\"\nsoc = \"rk3288\"\nboot_method = \"depthcharge\"\n\
             supported_boot_methods = [\"depthcharge\"]\nkernel_dtb = \"rockchip/d.dtb\"\n\
             device_config_fragments = []\nsupported_kernels = [\"k\"]\ndefault_kernel = \"k\"\n\
             supported_suites = [\"*\"]\ndefault_suite = \"forky\"\ndefault_layout = \"combined\"\nhostname = \"d\"\n\
             image_size = \"4G\"\n",
        )
        .unwrap();
        let root = ConfigRoot::new(p);
        match resolve_device(&root, "dev", &Overrides::default()).unwrap_err() {
            ConfigError::MissingBootField {
                device,
                boot_method,
                what,
            } => {
                assert_eq!(device, "dev");
                assert_eq!(boot_method, "depthcharge");
                assert!(what.contains("depthcharge"));
            }
            other => panic!("expected MissingBootField, got {other:?}"),
        }
    }

    #[test]
    fn a_distro_kernel_rejects_the_device_inputs_it_could_never_compile() {
        // A board device tree and board kconfig fragments are compile inputs. Paired
        // with a kernel that compiles nothing, they are not merely redundant — the DTB
        // would never be built, and the board would read as configured and boot as
        // broken. So it is an error, naming the field.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        for sub in ["arches", "socs", "boot-methods", "devices", "kernels"] {
            std::fs::create_dir_all(p.join(sub)).unwrap();
        }
        std::fs::write(
            p.join("arches/armv7.toml"),
            "kernel_arch = \"arm\"\n\
             kbuild_image = \"arch/arm/boot/zImage\"\ncross_compile = \"\"\n",
        )
        .unwrap();
        std::fs::write(p.join("base.toml"), "packages = []\nexclude = []\n").unwrap();
        crate::distro::write_test_distro(p);
        std::fs::write(
            p.join("socs/rk3288.toml"),
            "description = \"soc\"\narch = \"armv7\"\ndt_dir = \"rockchip\"\n",
        )
        .unwrap();
        std::fs::write(
            p.join("boot-methods/depthcharge.toml"),
            "description = \"dc\"\nsupported_socs = [\"rk3288\"]\nkpart_offset = \"12MiB\"\nkpart_size = \"16MiB\"\n\
             kpart_slots = 2\nkpart_priority = 10\n\
             kpart_tries = 5\nkpart_successful = true\ncmdline = \"ro\"\n",
        )
        .unwrap();
        std::fs::write(
            p.join("kernels/k.toml"),
            "flavor = \"distro-package\"\npackage = \"linux-image-armmp\"\n\
             supported_socs = [\"rk3288\"]\n",
        )
        .unwrap();
        std::fs::write(
            p.join("devices/dev.toml"),
            "description = \"d\"\nsoc = \"rk3288\"\nboot_method = \"depthcharge\"\n\
             supported_boot_methods = [\"depthcharge\"]\nkernel_dtb = \"rockchip/d.dtb\"\n\
             device_config_fragments = [\"device/d\"]\nsupported_kernels = [\"k\"]\n\
             default_kernel = \"k\"\nsupported_suites = [\"*\"]\n\
             default_suite = \"forky\"\ndefault_layout = \"combined\"\n\
             hostname = \"d\"\nimage_size = \"4G\"\n\n[depthcharge]\nboard = \"d\"\n\
             supported_boards = [\"d\"]\n",
        )
        .unwrap();
        let root = ConfigRoot::new(p);
        match resolve_device(&root, "dev", &Overrides::default()).unwrap_err() {
            ConfigError::DistroKernelCompilesNothing {
                device,
                kernel,
                what,
            } => {
                assert_eq!(device, "dev");
                assert_eq!(kernel, "k");
                assert_eq!(what, "device_config_fragments");
            }
            other => panic!("expected DistroKernelCompilesNothing, got {other:?}"),
        }
    }

    /// A valid `kmods/<name>.toml`, mutated per case in the rejection tests below.
    fn valid_kmod() -> KmodLayer {
        KmodLayer {
            description: "AIC8800 SDIO Wi-Fi".into(),
            git: "https://github.com/radxa-pkg/aic8800.git".into(),
            git_ref: "main".into(),
            subdir: "src/SDIO/driver_fw/driver/aic8800".into(),
            patch_dir: "debian/patches".into(),
            repo_patches: vec!["fix-sdio-firmware-path.patch".into()],
            local_patches: vec!["0001-sdio-linux-7.1.patch".into()],
            make_args: vec!["CONFIG_FDRV_NO_REG_SDIO=y".into()],
            modules: vec!["aic8800_bsp".into(), "aic8800_fdrv".into()],
            firmware: Some(KmodFirmware {
                subdir: "src/SDIO/driver_fw/fw/aic8800D80".into(),
                install: "usr/lib/firmware/aic8800_fw/SDIO/aic8800D80".into(),
            }),
            expect: vec![],
        }
    }

    #[test]
    fn validate_kmod_accepts_a_well_formed_layer() {
        validate_kmod(&valid_kmod(), "aic8800").unwrap();
    }

    #[test]
    fn validate_kmod_rejects_malformed_layers() {
        // Each mutation trips exactly one rule; the error gives the offending kmod file.
        let escaping_subdir = KmodLayer {
            subdir: "../evil".into(),
            ..valid_kmod()
        };
        let non_bare_patch = KmodLayer {
            repo_patches: vec!["sub/dir.patch".into()],
            ..valid_kmod()
        };
        // A local patch is joined under `kmods/<name>/patches/`, so it is bare too — an
        // absolute path would reach a file outside the kmod's own directory.
        let escaping_local = KmodLayer {
            local_patches: vec!["/etc/shadow".into()],
            ..valid_kmod()
        };
        let bad_make_arg = KmodLayer {
            make_args: vec!["rm -rf /".into()],
            ..valid_kmod()
        };
        // An option-shaped entry is refused for the same reason a defconfig name is:
        // make parses it as an option rather than as a variable assignment, and `-f`
        // would point the build at a makefile of the author's choosing.
        let option_make_arg = KmodLayer {
            make_args: vec!["-f/tmp/evil.mk=1".into()],
            ..valid_kmod()
        };
        let escaping_fw = KmodLayer {
            firmware: Some(KmodFirmware {
                subdir: "../fw".into(),
                install: "usr/lib/firmware".into(),
            }),
            ..valid_kmod()
        };
        let absolute_fw_install = KmodLayer {
            firmware: Some(KmodFirmware {
                subdir: "fw".into(),
                install: "/usr/lib/firmware".into(),
            }),
            ..valid_kmod()
        };

        for kmod in [
            &escaping_subdir,
            &non_bare_patch,
            &escaping_local,
            &bad_make_arg,
            &option_make_arg,
            &escaping_fw,
            &absolute_fw_install,
        ] {
            match validate_kmod(kmod, "aic8800").unwrap_err() {
                ConfigError::InvalidKmod { kmod, .. } => assert_eq!(kmod, "aic8800"),
                other => panic!("expected InvalidKmod, got {other:?}"),
            }
        }

        // The name is the file stem, and it becomes a deb name — an overlay shipping
        // `kmods/Bad_Name.toml` is caught here rather than at `dpkg-deb`.
        match validate_kmod(&valid_kmod(), "Bad_Name").unwrap_err() {
            ConfigError::InvalidKmod { kmod, why } => {
                assert_eq!(kmod, "Bad_Name");
                assert!(why.contains("dpkg-package-safe"), "{why}");
            }
            other => panic!("expected InvalidKmod, got {other:?}"),
        }
    }

    /// The smallest config root that resolves a kmod: one `kmods/<name>.toml` per entry.
    fn kmod_root(files: &[(&str, &str)]) -> (tempfile::TempDir, ConfigRoot) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("kmods")).unwrap();
        for (name, body) in files {
            std::fs::write(dir.path().join(format!("kmods/{name}.toml")), body).unwrap();
        }
        let root = ConfigRoot::new(dir.path());
        (dir, root)
    }

    /// A minimal kmod layer whose only variable is the git ref, so two entries are
    /// distinguishable in the resolved order.
    fn kmod_toml(git_ref: &str) -> String {
        format!(
            "description = \"d\"\ngit = \"https://example.invalid/d.git\"\n\
             ref = \"{git_ref}\"\nsubdir = \"src\"\n"
        )
    }

    #[test]
    fn kmods_resolve_in_the_order_the_device_named_them() {
        // The device supplies only the order and the names; every field comes from the
        // kmod's own layer, and the stem is set on the resolved struct as its identity.
        let (_d, root) = kmod_root(&[("beta", &kmod_toml("v2")), ("alpha", &kmod_toml("v1"))]);
        let names = ["beta".to_string(), "alpha".to_string()];
        let (resolved, _) = resolve_kmods(&root, &names, "dev").unwrap();
        assert_eq!(
            resolved.iter().map(|k| k.name.as_str()).collect::<Vec<_>>(),
            ["beta", "alpha"]
        );
        assert_eq!(resolved[0].git_ref, "v2");
        assert_eq!(resolved[1].git_ref, "v1");
        // `patch_dir` defaults rather than being restated in every kmod file.
        assert_eq!(resolved[0].patch_dir, "debian/patches");

        // An empty list is always fine — the board has no out-of-tree module.
        assert!(resolve_kmods(&root, &[], "dev").unwrap().0.is_empty());
    }

    #[test]
    fn a_kmod_named_twice_is_rejected() {
        // One kmod is one build node, one deb, and one lock pin, so a repeat has no
        // meaning to honor.
        let (_d, root) = kmod_root(&[("alpha", &kmod_toml("v1"))]);
        let names = ["alpha".to_string(), "alpha".to_string()];
        match resolve_kmods(&root, &names, "dev").unwrap_err() {
            ConfigError::DuplicateKmod { device, kmod } => {
                assert_eq!(device, "dev");
                assert_eq!(kmod, "alpha");
            }
            other => panic!("expected DuplicateKmod, got {other:?}"),
        }
    }

    #[test]
    fn an_unknown_kmod_names_the_kmod_it_could_not_find() {
        // The fault is a device naming a driver that does not exist, so the error says
        // which kmod — not which device file mentioned it.
        let (_d, root) = kmod_root(&[("alpha", &kmod_toml("v1"))]);
        match resolve_kmods(&root, &["nope".to_string()], "dev").unwrap_err() {
            ConfigError::NotFound { kind, name, .. } => {
                assert_eq!(kind, "kmod");
                assert_eq!(name, "nope");
            }
            other => panic!("expected NotFound, got {other:?}"),
        }
        // A traversing name never becomes a path join.
        match resolve_kmods(&root, &["../../etc/passwd".to_string()], "dev").unwrap_err() {
            ConfigError::InvalidName { kind, .. } => assert_eq!(kind, "kmod"),
            other => panic!("expected InvalidName, got {other:?}"),
        }
    }

    /// A slot count outside `1..=MAX_KPART_SLOTS` is a typed error, not a clamp. Zero
    /// slots would leave the firmware nothing to boot at all; past the cap is a typo,
    /// and the slots run back to back, so a large one would quietly march into the
    /// rootfs. Neither should be silently repaired into something that builds.
    #[test]
    fn a_kernel_slot_count_out_of_range_is_a_typed_error() {
        for bad in [0, crate::model::MAX_KPART_SLOTS + 1] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path();
            write_minimal_depthcharge_root(p, bad);
            match resolve_device(&ConfigRoot::new(p), "dev", &Overrides::default()).unwrap_err() {
                ConfigError::InvalidKpartSlots { value, max } => {
                    assert_eq!(value, bad);
                    assert_eq!(max, crate::model::MAX_KPART_SLOTS);
                }
                other => panic!("expected InvalidKpartSlots for {bad}, got {other:?}"),
            }
        }
        // The bounds themselves resolve: one slot (no spare) and the cap both build.
        for ok in [1, crate::model::MAX_KPART_SLOTS] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path();
            write_minimal_depthcharge_root(p, ok);
            let b = resolve_device(&ConfigRoot::new(p), "dev", &Overrides::default())
                .unwrap_or_else(|e| panic!("{ok} slots should resolve, got {e:?}"));
            assert_eq!(b.depthcharge_boot().unwrap().kpart.slots, ok);
        }
    }

    /// The smallest config tree that resolves a depthcharge board, parameterized on the
    /// slot count — enough layers for `resolve_device` to reach the boot method.
    fn write_minimal_depthcharge_root(p: &std::path::Path, slots: u8) {
        for sub in ["arches", "socs", "boot-methods", "devices", "kernels"] {
            std::fs::create_dir_all(p.join(sub)).unwrap();
        }
        std::fs::write(
            p.join("arches/armv7.toml"),
            "kernel_arch = \"arm\"\n\
             kbuild_image = \"arch/arm/boot/zImage\"\ncross_compile = \"\"\n",
        )
        .unwrap();
        std::fs::write(p.join("base.toml"), "packages = []\nexclude = []\n").unwrap();
        crate::distro::write_test_distro(p);
        std::fs::write(
            p.join("socs/rk3288.toml"),
            "description = \"soc\"\narch = \"armv7\"\ndt_dir = \"rockchip\"\n",
        )
        .unwrap();
        std::fs::write(
            p.join("boot-methods/depthcharge.toml"),
            format!(
                "description = \"dc\"\nsupported_socs = [\"rk3288\"]\nkpart_offset = \"12MiB\"\nkpart_size = \"16MiB\"\n\
                 kpart_slots = {slots}\nkpart_priority = 10\n\
                 kpart_tries = 5\nkpart_successful = true\ncmdline = \"ro\"\n"
            ),
        )
        .unwrap();
        std::fs::write(
            p.join("kernels/k.toml"),
            "flavor = \"distro-package\"\npackage = \"linux-image-armmp\"\n\
             supported_socs = [\"rk3288\"]\n",
        )
        .unwrap();
        std::fs::write(
            p.join("devices/dev.toml"),
            "description = \"d\"\nsoc = \"rk3288\"\nboot_method = \"depthcharge\"\n\
             supported_boot_methods = [\"depthcharge\"]\nkernel_dtb = \"rockchip/d.dtb\"\n\
             device_config_fragments = []\nsupported_kernels = [\"k\"]\ndefault_kernel = \"k\"\n\
             supported_suites = [\"*\"]\ndefault_suite = \"forky\"\ndefault_layout = \"combined\"\nhostname = \"d\"\n\
             image_size = \"4G\"\n\n[depthcharge]\nboard = \"speedy\"\n\
             supported_boards = [\"speedy\"]\n",
        )
        .unwrap();
    }

    #[test]
    fn a_boot_method_layer_rejects_another_methods_fields() {
        // The variant is chosen by the filename, so a raw-gap offset in the depthcharge
        // layer is an *unknown field* — a parse error naming the file, not a value
        // silently passed into a build with no raw gap to write it to.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        std::fs::create_dir_all(p.join("boot-methods")).unwrap();
        std::fs::write(
            p.join("boot-methods/depthcharge.toml"),
            "description = \"dc\"\nsupported_socs = [\"rk3288\"]\nkpart_offset = \"12MiB\"\nkpart_size = \"16MiB\"\n\
             kpart_slots = 2\nkpart_priority = 10\n\
             kpart_tries = 5\nkpart_successful = true\ncmdline = \"ro\"\n\
             idbloader_offset = \"32KiB\"\n",
        )
        .unwrap();
        let root = ConfigRoot::new(p);
        let err = root.boot_method(BootMethod::Depthcharge).unwrap_err();
        assert!(
            matches!(err, ConfigError::Parse { .. })
                && err.to_string().contains("idbloader_offset"),
            "expected a parse error naming the stray field, got: {err}"
        );
    }

    #[test]
    fn base_resolution_selects_no_media_accel_sources() {
        // A plain device resolution (no recipe, hence no features) builds no
        // transcode stack, so it contains neither userspace nor ffmpeg sources even
        // though the RK3588 SoC layer supplies them — sources come with the feature, not
        // the SoC.
        let root = repo_root();
        let b = resolve_device(&root, "turing-rk1", &Overrides::default()).unwrap();
        assert!(image_of(&b).features.is_empty());
        assert!(image_of(&b).userspace.is_empty());
        assert!(image_of(&b).ffmpeg.is_none());
    }

    /// Build a feature containing a set of apt sources, for the merge tests.
    fn feat_with_sources(sources: Vec<AptSource>) -> crate::feature::Feature {
        crate::feature::Feature {
            config_fragments: vec![],
            patch_series: vec![],
            description: "t".into(),
            packages: vec![],
            exclude: vec![],
            requires_soc: vec![],
            requires_arch: vec![],
            apt_sources: sources,
            extra_debs: vec![],
            ffmpeg_libs: vec![],
            apps: vec![],
            conflicts: vec![],
            provides: vec![],
            requires_capability: vec![],
            requires_media_accel: false,
            ffmpeg_nonfree: false,
            caveats: vec![],
            expect: vec![],
        }
    }

    fn src(name: &str, host: &str) -> AptSource {
        AptSource {
            name: name.into(),
            uri: format!("https://{host}.example/debian"),
            suite: "trixie".into(),
            components: vec!["main".into()],
            signed_by: "k.gpg".into(),
        }
    }

    #[test]
    fn apt_sources_reject_line_structure_injection() {
        // The rendered `deb [signed-by=…] <uri> <suite> <components…>` line is
        // positional, so whitespace / brackets / newlines in a line field — or a
        // non-http(s) transport — must fail at resolve time, with the field. The
        // two fields that become *file names* follow a tighter rule still; see
        // `apt_sources_reject_names_that_are_not_portable_file_stems`.
        let with = |mutate: &dyn Fn(&mut AptSource)| {
            let mut s = src("vendor", "repo");
            mutate(&mut s);
            s
        };
        for (field, source) in [
            ("uri", with(&|s| s.uri = "https://repo.example/a b".into())),
            ("uri", with(&|s| s.uri = "file:///etc/apt".into())),
            ("suite", with(&|s| s.suite = "tri xie".into())),
            ("suite", with(&|s| s.suite = "trixie] [trusted=yes".into())),
            ("suite", with(&|s| s.suite = "trixie\nmain".into())),
            ("components", with(&|s| s.components = vec![])),
            ("components", with(&|s| s.components = vec!["ma in".into()])),
        ] {
            let feat = ("app".to_string(), feat_with_sources(vec![source]));
            match merge_apt_sources(&[feat]).unwrap_err() {
                ConfigError::AptSourceBadField { field: f, .. } => {
                    assert_eq!(f, field, "wrong field named");
                }
                other => panic!("{field}: expected AptSourceBadField, got {other:?}"),
            }
        }
        // An exact-path repo (suite ending in `/`) legitimately has no components.
        let exact = with(&|s| {
            s.suite = "./".into();
            s.components = vec![];
        });
        let feat = ("app".to_string(), feat_with_sources(vec![exact]));
        assert_eq!(merge_apt_sources(&[feat]).unwrap().len(), 1);
    }

    /// `name` and `signed_by` become file names, so both are limited to the portable
    /// stem set rather than only to the line grammar: a separator or dot segment in
    /// either would place a `sources.list.d` entry, or read a trust anchor, outside
    /// the directory that contains it.
    #[test]
    fn apt_sources_reject_names_that_are_not_portable_file_stems() {
        let with = |mutate: &dyn Fn(&mut AptSource)| {
            let mut s = src("vendor", "repo");
            mutate(&mut s);
            s
        };
        for (field, source) in [
            ("name", with(&|s| s.name = "je/llyfin".into())),
            ("name", with(&|s| s.name = "..".into())),
            ("name", with(&|s| s.name = ".".into())),
            ("name", with(&|s| s.name = String::new())),
            // Accepted by the line grammar (no whitespace, no brackets) but not a
            // portable stem — and `a:b` is exactly the shape that a sanitizing map
            // would fold onto `a-b`.
            ("name", with(&|s| s.name = "a:b".into())),
            ("name", with(&|s| s.name = "vendor+extra".into())),
            (
                "signed_by",
                with(&|s| s.signed_by = "../../etc/host.gpg".into()),
            ),
            (
                "signed_by",
                with(&|s| s.signed_by = "/etc/ssl/host.gpg".into()),
            ),
            ("signed_by", with(&|s| s.signed_by = "sub/k.gpg".into())),
            ("signed_by", with(&|s| s.signed_by = "..".into())),
            ("signed_by", with(&|s| s.signed_by = String::new())),
        ] {
            let feat = ("app".to_string(), feat_with_sources(vec![source.clone()]));
            match merge_apt_sources(&[feat]).unwrap_err() {
                ConfigError::AptSourceBadField { field: f, .. } => {
                    assert_eq!(f, field, "wrong field named for {source:?}");
                }
                other => panic!("{field}: expected AptSourceBadField, got {other:?}"),
            }
        }
    }

    /// With `name` limited to the stem set, two sources that a sanitizing map would
    /// collapse onto one file cannot both resolve — the one that is not a stem is
    /// rejected where it is authored, so the dedup key and the file it is written as
    /// stay the same string.
    #[test]
    fn apt_source_names_that_would_collide_as_file_stems_cannot_both_resolve() {
        let legal = (
            "app-a".to_string(),
            feat_with_sources(vec![src("a-b", "u1")]),
        );
        let folds_onto_it = (
            "app-b".to_string(),
            feat_with_sources(vec![src("a:b", "u2")]),
        );
        // On its own, the portable one resolves.
        assert_eq!(
            merge_apt_sources(std::slice::from_ref(&legal))
                .unwrap()
                .len(),
            1
        );
        // Its would-be twin never joins it under a different key.
        assert!(matches!(
            merge_apt_sources(&[legal, folds_onto_it]).unwrap_err(),
            ConfigError::AptSourceBadField { field: "name", .. }
        ));
    }

    #[test]
    fn apt_sources_dedup_identical_and_reject_clashes() {
        let a = (
            "app-a".to_string(),
            feat_with_sources(vec![src("jellyfin", "u1")]),
        );
        // Identical duplicate collapses to one entry.
        let a2 = (
            "app-a2".to_string(),
            feat_with_sources(vec![src("jellyfin", "u1")]),
        );
        let merged = merge_apt_sources(&[a.clone(), a2]).unwrap();
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].name, "jellyfin");

        // Same name, different URI is a hard clash.
        let b = (
            "app-b".to_string(),
            feat_with_sources(vec![src("jellyfin", "u2")]),
        );
        assert!(matches!(
            merge_apt_sources(&[a, b]).unwrap_err(),
            ConfigError::ConflictingAptSource { .. }
        ));
    }

    #[test]
    fn apt_sources_union_preserves_first_appearance_order() {
        let a = (
            "app-a".to_string(),
            feat_with_sources(vec![src("one", "u1")]),
        );
        let b = (
            "app-b".to_string(),
            feat_with_sources(vec![src("two", "u2")]),
        );
        let merged = merge_apt_sources(&[a, b]).unwrap();
        assert_eq!(
            merged.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            vec!["one", "two"]
        );
    }

    /// The three scopes join in order of increasing specificity, tagged with the
    /// layer that stated each — checked against the shipped config, so the ordering
    /// rule is verified against real caveats rather than a fixture that agrees with
    /// it by construction.
    #[test]
    fn caveats_join_silicon_then_board_then_build_point() {
        let root = repo_root();
        // A libre C201: the SoC states an HDMI limit, the board a display-controller
        // one, and the recipe both the firmware it is untested on and the radio that
        // linux-libre cannot use.
        let build = resolve_recipe(&root, "asus-c201/libre-forky", &Overrides::default()).unwrap();
        let scopes: Vec<CaveatScope> = build.caveats.iter().map(|c| c.scope).collect();
        assert_eq!(
            scopes,
            [
                CaveatScope::Soc,
                CaveatScope::Device,
                CaveatScope::Recipe,
                CaveatScope::Recipe
            ],
            "{:#?}",
            build.caveats
        );
        // Sorted by scope is the same as the order they are in, which is what makes
        // "silicon first" a property of the join and not of how these files happen to
        // be written.
        let mut sorted = scopes.clone();
        sorted.sort();
        assert_eq!(scopes, sorted);

        // The recipe's own caveat is the recipe's, and no sibling recipe on the same
        // board picks it up.
        let sibling =
            resolve_recipe(&root, "asus-c201/mainline-forky", &Overrides::default()).unwrap();
        let radio = |b: &ResolvedBuild| b.caveats.iter().any(|c| c.text.contains("BCM4354"));
        assert!(radio(&build), "{:#?}", build.caveats);
        assert!(!radio(&sibling), "{:#?}", sibling.caveats);
        // ...while the hardware's are kept unchanged, because they are the board's.
        let hardware = |b: &ResolvedBuild| {
            b.caveats
                .iter()
                .filter(|c| c.scope != CaveatScope::Recipe)
                .map(|c| c.text.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(hardware(&sibling), hardware(&build));
    }
}

/// Fixture-based resolution tests: a minimal config root written to a
/// tempdir so the pure merge/precedence/exclude algebra is exercised directly,
/// not through the shipped layers (whose edits would otherwise break these
/// tests). `soc = rk3588`, `arch = arm64`, `boot-method = rockchip-rkbin` are the
/// only enum-constrained names; everything else is synthetic.
#[cfg(test)]
mod fixture_tests {

    /// The image half of a resolved fixture — see the sibling in [`tests`].
    fn image_of(build: &ResolvedBuild) -> &crate::model::ResolvedImage {
        build
            .image
            .as_ref()
            .expect("this fixture resolves an image deliverable")
    }
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    /// One synthetic feature: name plus its package and exclude sets.
    struct Feat {
        name: &'static str,
        packages: &'static [&'static str],
        exclude: &'static [&'static str],
    }

    /// A recipe's authored axes (each `Some` becomes a TOML key); drives the
    /// CLI-beats-recipe precedence tests through [`resolve_recipe`].
    #[derive(Default)]
    struct RecipeSpec {
        kernel: Option<&'static str>,
        suite: Option<&'static str>,
        layout: Option<&'static str>,
        features: &'static [&'static str],
        image_size: Option<&'static str>,
        /// Raw TOML appended to the recipe verbatim, for the blocks a test writes as
        /// TOML rather than as fixture fields — the `[[data_volumes]]` table array and
        /// the `[support]` claim.
        extra_toml: &'static str,
    }

    /// A complete config tree with buildable defaults; a test sets only the axes
    /// it exercises via struct-update syntax.
    struct Tree {
        base_packages: &'static [&'static str],
        base_exclude: &'static [&'static str],
        soc_packages: &'static [&'static str],
        soc_exclude: &'static [&'static str],
        /// Nonfree firmware the SoC declares, which only a non-libre build merges.
        soc_nonfree: &'static [&'static str],
        bm_packages: &'static [&'static str],
        bm_exclude: &'static [&'static str],
        /// The boot method's `loaders` and `default_loader`.
        bm_loaders: &'static [&'static str],
        bm_default_loader: &'static str,
        /// The efi loader layer's `esp_size`.
        esp_size: &'static str,
        device_packages: &'static [&'static str],
        device_exclude: &'static [&'static str],
        /// Nonfree firmware the device declares, under the same gate.
        device_nonfree: &'static [&'static str],
        /// Write `libre = true` on every kernel definition this tree offers.
        libre: bool,
        supported_kernels: &'static [&'static str],
        default_kernel: &'static str,
        /// Defaults to the `*` wildcard so a test exercising some other axis need not
        /// restate the suite list; the suite-axis tests set it explicitly.
        supported_suites: &'static [&'static str],
        default_suite: &'static str,
        default_layout: &'static str,
        image_size: &'static str,
        features: Vec<Feat>,
        recipe: Option<RecipeSpec>,
        /// Raw TOML appended verbatim to the SoC / boot-method / device / kernel /
        /// every feature file, for table arrays like `[[expect]]` the fixture does
        /// not model as fields (the `RecipeSpec::extra_toml` precedent).
        soc_extra: &'static str,
        bm_extra: &'static str,
        device_extra: &'static str,
        kernel_extra: &'static str,
        feature_extra: &'static str,
    }

    impl Default for Tree {
        fn default() -> Self {
            Tree {
                base_packages: &[],
                base_exclude: &[],
                soc_packages: &[],
                soc_exclude: &[],
                soc_nonfree: &[],
                bm_packages: &[],
                bm_exclude: &[],
                bm_loaders: &["extlinux", "efi"],
                bm_default_loader: "extlinux",
                esp_size: "128MiB",
                device_packages: &[],
                device_exclude: &[],
                device_nonfree: &[],
                libre: false,
                supported_kernels: &["k1"],
                default_kernel: "k1",
                supported_suites: &["*"],
                default_suite: "forky",
                default_layout: "combined",
                image_size: "2G",
                features: Vec::new(),
                recipe: None,
                soc_extra: "",
                bm_extra: "",
                device_extra: "",
                kernel_extra: "",
                feature_extra: "",
            }
        }
    }

    /// Format string slices as a TOML array literal (`["a", "b"]`).
    /// A TOML array of the items, quoting each as a string — except one already
    /// written as an inline table, which is emitted verbatim.
    ///
    /// The exception is what lets a package list hold a conditional
    /// [`PackageEntry`](crate::model::PackageEntry) without the fixture growing a second
    /// representation for package lists: a test writes the table it wants to see parsed.
    fn arr(items: &[&str]) -> String {
        let inner = items
            .iter()
            .map(|s| match s.trim_start().starts_with('{') {
                true => s.to_string(),
                false => format!("{s:?}"),
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!("[{inner}]")
    }

    impl Tree {
        /// Materialize the tree into a fresh tempdir and return it (kept alive by
        /// the caller so the files outlive resolution).
        fn write(&self) -> TempDir {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path();
            for sub in [
                "arches",
                "socs",
                "boot-methods",
                "devices",
                "kernels",
                "features",
                "recipes",
            ] {
                fs::create_dir_all(p.join(sub)).unwrap();
            }

            fs::write(
                p.join("arches/arm64.toml"),
                "kernel_arch = \"arm64\"\n\
                 kbuild_image = \"arch/arm64/boot/Image\"\ncross_compile = \"\"\n",
            )
            .unwrap();

            fs::write(
                p.join("base.toml"),
                format!(
                    "packages = {}\nexclude = {}\n",
                    arr(self.base_packages),
                    arr(self.base_exclude)
                ),
            )
            .unwrap();
            crate::distro::write_test_distro(p);

            let src = "[[userspace]]\nname = \"mpp\"\ngit = \"x\"\nref = \"y\"\n\
                       debs = [\"libmpp\"]\n\
                       [[userspace]]\nname = \"librga\"\ngit = \"x\"\nref = \"y\"\n\
                       debs = [\"librga2\"]\n\
                       [ffmpeg.base]\ngit = \"x\"\nref = \"y\"\n\
                       [ffmpeg.rockchip]\ngit = \"x\"\nref = \"y\"\n";
            fs::write(
                p.join("socs/rk3588.toml"),
                format!(
                    "description = \"soc\"\narch = \"arm64\"\ndt_dir = \"rockchip\"\n\
                     packages = {}\nexclude = {}\n\
                     nonfree_firmware_packages = {}\n{src}{}",
                    arr(self.soc_packages),
                    arr(self.soc_exclude),
                    arr(self.soc_nonfree),
                    self.soc_extra
                ),
            )
            .unwrap();

            fs::write(
                p.join("boot-methods/rockchip-rkbin.toml"),
                format!(
                    "description = \"bm\"\nsupported_socs = [\"rk3588\"]\nuboot_source = \"x\"\nuboot_ref = \"v1\"\n\
                     idbloader_offset = \"32KiB\"\nuboot_itb_offset = \"8MiB\"\npartition_offset = \"16MiB\"\n\
                     loaders = {}\ndefault_loader = \"{}\"\n\
                     packages = {}\nexclude = {}\n{}",
                    arr(self.bm_loaders),
                    self.bm_default_loader,
                    arr(self.bm_packages),
                    arr(self.bm_exclude),
                    self.bm_extra
                ),
            )
            .unwrap();

            // The loader layers the boot method lists. The fixture's builds take the
            // default, extlinux, unless a test selects efi.
            fs::create_dir_all(p.join("loaders")).unwrap();
            fs::write(
                p.join("loaders/extlinux.toml"),
                "description = \"extlinux\"\n",
            )
            .unwrap();
            fs::write(
                p.join("loaders/efi.toml"),
                format!(
                    "description = \"efi\"\nesp_size = \"{}\"\npackages = [\"dosfstools\"]\n\
                     [[expect]]\ncheck = \"file\"\npath = \"/boot/grub/grub.cfg\"\n",
                    self.esp_size
                ),
            )
            .unwrap();

            fs::write(
                p.join("devices/dev.toml"),
                format!(
                    "description = \"dev\"\nsoc = \"rk3588\"\nboot_method = \"rockchip-rkbin\"\n\
                     supported_boot_methods = [\"rockchip-rkbin\"]\nuboot_defconfig = \"d_defconfig\"\n\
                     kernel_dtb = \"rockchip/d.dtb\"\ndevice_config_fragments = []\n\
                     supported_kernels = {}\ndefault_kernel = {:?}\n\
                     supported_suites = {}\ndefault_suite = {:?}\n\
                     default_layout = {:?}\nhostname = \"dev\"\nimage_size = {:?}\n\
                     packages = {}\nexclude = {}\nnonfree_firmware_packages = {}\n{}\
                     \n[rkbin]\natf = \"atf.elf\"\ntpl = \"tpl.bin\"\n\
                     [rkbin.upstream]\ngit = \"https://example.invalid/rkbin.git\"\n\
                     ref = \"master\"\ndir = \"bin\"\n",
                    arr(self.supported_kernels),
                    self.default_kernel,
                    arr(self.supported_suites),
                    self.default_suite,
                    self.default_layout,
                    self.image_size,
                    arr(self.device_packages),
                    arr(self.device_exclude),
                    arr(self.device_nonfree),
                    self.device_extra
                ),
            )
            .unwrap();

            for k in self.supported_kernels {
                fs::write(
                    p.join(format!("kernels/{k}.toml")),
                    format!(
                        "flavor = \"mainline\"\nsource = \"linux-stable\"\nbase_defconfig = \"defconfig\"\n\
                         config_fragments = []\npatch_series = []\nsupported_socs = [\"rk3588\"]\n\
                         libre = {}\n{}",
                        self.libre, self.kernel_extra
                    ),
                )
                .unwrap();
            }

            for f in &self.features {
                fs::write(
                    p.join(format!("features/{}.toml", f.name)),
                    format!(
                        "description = \"feat\"\npackages = {}\nexclude = {}\nrequires_soc = [\"rk3588\"]\n{}",
                        arr(f.packages),
                        arr(f.exclude),
                        self.feature_extra
                    ),
                )
                .unwrap();
            }

            if let Some(r) = &self.recipe {
                let mut body = String::from("device = \"dev\"\n");
                if let Some(k) = r.kernel {
                    body.push_str(&format!("kernel = {k:?}\n"));
                }
                if let Some(s) = r.suite {
                    body.push_str(&format!("suite = {s:?}\n"));
                }
                if let Some(l) = r.layout {
                    body.push_str(&format!("layout = {l:?}\n"));
                }
                if let Some(sz) = r.image_size {
                    body.push_str(&format!("image_size = {sz:?}\n"));
                }
                body.push_str(&format!("features = {}\n", arr(r.features)));
                // Appended verbatim: `[[data_volumes]]` is a table array, so a test
                // writes the TOML it means rather than the fixture modelling every
                // field of a type whose validation is what is under test.
                body.push_str(r.extra_toml);
                fs::write(p.join("recipes/rec.toml"), body).unwrap();
            }

            dir
        }
    }

    #[test]
    fn a_board_with_an_open_bl31_and_ddr_init_consumes_no_rkbin_file() {
        let tree = Tree {
            soc_extra: "[tfa]\ngit = \"https://example.invalid/tf-a.git\"\n\
                        ref = \"v2.16.0\"\nplat = \"rk3588\"\n",
            device_extra: "supported_bl31 = [\"rkbin\", \"tfa\"]\ndefault_bl31 = \"rkbin\"\n\
                           ddr_init = \"u-boot\"\n",
            ..Default::default()
        };
        let dir = tree.write();
        let device = dir.path().join("devices/dev.toml");
        let text = fs::read_to_string(&device).unwrap();
        fs::write(&device, text.replace("tpl = \"tpl.bin\"\n", "")).unwrap();
        let root = ConfigRoot::new(dir.path());
        let b = resolve_device(&root, "dev", &Overrides::default()).unwrap();
        let boot = b.rkbin_boot().unwrap();
        assert_eq!(boot.ddr_init(), DdrInit::UBoot);
        assert_eq!(boot.rkbin_files(), ["atf.elf"]);
        let tfa = Overrides {
            bl31: Some(Bl31Provider::Tfa),
            ..Default::default()
        };
        let b = resolve_device(&root, "dev", &tfa).unwrap();
        assert!(b.rkbin_boot().unwrap().rkbin_files().is_empty());
    }

    #[test]
    fn the_bl31_axis_takes_the_recipe_over_the_device_and_the_flag_over_both() {
        let tree = Tree {
            soc_extra: "[tfa]\ngit = \"https://example.invalid/tf-a.git\"\n\
                        ref = \"v2.16.0\"\nplat = \"rk3588\"\n",
            device_extra: "supported_bl31 = [\"rkbin\", \"tfa\"]\ndefault_bl31 = \"rkbin\"\n",
            recipe: Some(RecipeSpec {
                extra_toml: "bl31 = \"tfa\"\n",
                ..Default::default()
            }),
            ..Default::default()
        };
        let dir = tree.write();
        let root = ConfigRoot::new(dir.path());
        let bl31 = |b: &ResolvedBuild| b.rkbin_boot().unwrap().bl31.clone();
        // The device default, for a direct device build.
        let b = resolve_device(&root, "dev", &Overrides::default()).unwrap();
        assert_eq!(
            bl31(&b),
            Bl31::Rkbin {
                file: "atf.elf".into()
            }
        );
        // The recipe's selection over it, with the SoC's source.
        let b = resolve_recipe(&root, "rec", &Overrides::default()).unwrap();
        let Bl31::Tfa(src) = bl31(&b) else {
            panic!("the recipe selects tfa");
        };
        assert_eq!(
            (src.git_ref.as_str(), src.plat.as_str()),
            ("v2.16.0", "rk3588")
        );
        // A flag over the recipe.
        let cli = Overrides {
            bl31: Some(Bl31Provider::Rkbin),
            ..Default::default()
        };
        let b = resolve_recipe(&root, "rec", &cli).unwrap();
        assert_eq!(bl31(&b).provider(), Bl31Provider::Rkbin);
    }

    /// The loader axis: the boot method's default, a recipe's selection over it, a flag
    /// over the recipe. The efi loader brings the architecture's GRUB package, its
    /// layer's packages, its partition size and names, and its checks, filed under the
    /// loader between the boot method's and the device's.
    #[test]
    fn the_loader_axis_takes_the_recipe_over_the_boot_method_and_the_flag_over_both() {
        let tree = Tree {
            recipe: Some(RecipeSpec {
                extra_toml: "loader = \"efi\"\n",
                ..Default::default()
            }),
            ..Default::default()
        };
        let dir = tree.write();
        let root = ConfigRoot::new(dir.path());
        let loader = |b: &ResolvedBuild| b.image.as_ref().unwrap().loader.clone().unwrap();

        let b = resolve_device(&root, "dev", &Overrides::default()).unwrap();
        assert_eq!(loader(&b), ResolvedLoader::Extlinux);
        assert!(!image_of(&b)
            .rootfs_packages
            .contains(&"grub-efi-arm64".to_string()));

        let b = resolve_recipe(&root, "rec", &Overrides::default()).unwrap();
        let ResolvedLoader::Efi(efi) = loader(&b) else {
            panic!("the recipe selects efi");
        };
        assert_eq!(efi.esp_size, "128MiB");
        assert_eq!(
            efi.dtb, "rockchip/d.dtb",
            "the kernel's DTB where u-boot's is unnamed"
        );
        assert_eq!(efi.arch, Arch::Arm64.efi());
        assert_eq!(efi.arch.removable_file, "BOOTAA64.EFI");
        let packages = &image_of(&b).rootfs_packages;
        assert!(
            packages.contains(&"grub-efi-arm64".to_string()),
            "{packages:?}"
        );
        assert!(packages.contains(&"dosfstools".to_string()), "{packages:?}");
        let scopes: Vec<_> = image_of(&b)
            .expectations
            .iter()
            .map(|g| (g.scope, g.name.as_str()))
            .collect();
        assert_eq!(scopes, [(ExpectScope::Loader, "efi")]);

        let cli = Overrides {
            loader: Some(Loader::Extlinux),
            ..Default::default()
        };
        let b = resolve_recipe(&root, "rec", &cli).unwrap();
        assert_eq!(loader(&b), ResolvedLoader::Extlinux);
    }

    /// A loader the boot method does not list, a default it does not list, and a
    /// partition size off a MiB boundary are each refused by name.
    #[test]
    fn a_loader_the_boot_method_cannot_start_is_refused() {
        let only_extlinux = Tree {
            bm_loaders: &["extlinux"],
            ..Default::default()
        };
        let dir = only_extlinux.write();
        let root = ConfigRoot::new(dir.path());
        let efi = Overrides {
            loader: Some(Loader::Efi),
            ..Default::default()
        };
        assert!(matches!(
            resolve_device(&root, "dev", &efi),
            Err(ConfigError::UnsupportedLoader { ref loader, .. }) if loader == "efi"
        ));

        let bad_default = Tree {
            bm_loaders: &["efi"],
            ..Default::default()
        };
        let dir = bad_default.write();
        let root = ConfigRoot::new(dir.path());
        assert!(matches!(
            resolve_device(&root, "dev", &Overrides::default()),
            Err(ConfigError::DefaultLoaderNotListed { .. })
        ));

        let ragged = Tree {
            esp_size: "100000KiB",
            ..Default::default()
        };
        let dir = ragged.write();
        let root = ConfigRoot::new(dir.path());
        assert!(matches!(
            resolve_device(&root, "dev", &efi),
            Err(ConfigError::InvalidEspSize { .. })
        ));
    }

    /// Under efi the DTB goes where the board's u-boot looks: its `uboot_fdtfile` where
    /// the device sets one, which is refused when it is not a plain relative `.dtb` path.
    #[test]
    fn the_esp_dtb_takes_the_name_u_boot_loads_by() {
        let efi = Overrides {
            loader: Some(Loader::Efi),
            ..Default::default()
        };
        let generic = Tree {
            device_extra: "uboot_fdtfile = \"rockchip/generic.dtb\"\n",
            ..Default::default()
        };
        let dir = generic.write();
        let root = ConfigRoot::new(dir.path());
        let b = resolve_device(&root, "dev", &efi).unwrap();
        let Some(ResolvedLoader::Efi(e)) = &image_of(&b).loader else {
            panic!("efi was selected");
        };
        assert_eq!(e.dtb, "rockchip/generic.dtb");
        // The extlinux loader gives the kernel's DTB to u-boot itself, so the key
        // changes nothing there.
        let b = resolve_device(&root, "dev", &Overrides::default()).unwrap();
        assert_eq!(image_of(&b).loader, Some(ResolvedLoader::Extlinux));

        for bad in [
            "../x.dtb",
            "/rockchip/x.dtb",
            "rockchip/x.dts",
            "rock chip/x.dtb",
        ] {
            assert!(validate_dtb_path("uboot_fdtfile", bad).is_err(), "{bad}");
        }
        assert!(validate_dtb_path("uboot_fdtfile", "rockchip/rk3576-generic.dtb").is_ok());
    }

    /// A u-boot-only build has no image to put a loader in, and says so.
    #[test]
    fn a_loader_on_a_u_boot_only_build_is_refused() {
        let tree = Tree::default();
        let dir = tree.write();
        let root = ConfigRoot::new(dir.path());
        let overrides = Overrides {
            deliverable: Deliverable::Uboot,
            loader: Some(Loader::Efi),
            ..Default::default()
        };
        assert!(matches!(
            resolve_device(&root, "dev", &overrides),
            Err(ConfigError::OverrideNotApplicable {
                flag: "--loader",
                ..
            })
        ));
    }

    /// Every layer's `[[expect]]` appears in the resolved build as its own group,
    /// tagged with the declaring layer and in merge order — SoC, boot method,
    /// device, kernel, then the selected feature. Layers declaring nothing (the
    /// second feature) contribute no group rather than an empty one.
    #[test]
    fn expectations_group_per_layer_in_merge_order() {
        let tree = Tree {
            features: vec![
                Feat {
                    name: "accel",
                    packages: &[],
                    exclude: &[],
                },
                Feat {
                    name: "plain",
                    packages: &[],
                    exclude: &[],
                },
            ],
            soc_extra: "[[expect]]\ncheck = \"firmware\"\npath = \"arm/mali/arch10.8/mali_csffw.bin\"\n",
            bm_extra: "[[expect]]\ncheck = \"file\"\npath = \"/boot/extlinux/extlinux.conf\"\n",
            device_extra: "[[expect]]\ncheck = \"sound-card\"\nname = \"H96 Analog\"\n",
            kernel_extra: "[[expect]]\ncheck = \"driver-bound\"\ndevice = \"fb000000.gpu\"\ndriver = \"panthor\"\n",
            feature_extra: "[[expect]]\ncheck = \"devnode\"\npath = \"/dev/dri/renderD128\"\n",
            ..Default::default()
        };
        let dir = tree.write();
        let root = ConfigRoot::new(dir.path());
        let b = resolve_device(
            &root,
            "dev",
            &Overrides {
                features: Some(vec!["accel".into()]),
                ..Default::default()
            },
        )
        .unwrap();
        let ids: Vec<(crate::expect::ExpectScope, &str)> = image_of(&b)
            .expectations
            .iter()
            .map(|g| (g.scope, g.name.as_str()))
            .collect();
        use crate::expect::ExpectScope::*;
        assert_eq!(
            ids,
            vec![
                (Soc, "rk3588"),
                (BootMethod, "rockchip-rkbin"),
                (Device, "dev"),
                (Kernel, "k1"),
                (Feature, "accel"),
            ]
        );
        // The group renders as the file the rootfs stage will write.
        assert_eq!(
            image_of(&b).expectations[0].file_name(),
            "soc-rk3588.checks"
        );
        assert!(image_of(&b).expectations[0]
            .render()
            .contains("firmware          arm/mali/arch10.8/mali_csffw.bin\n"));

        // A malformed expectation fails at load, naming the field. The device file
        // is the one containing it here, and the error is a parse error on that file.
        let bad = Tree {
            device_extra: "[[expect]]\ncheck = \"firmware\"\ndriver = \"panthor\"\n",
            ..Default::default()
        };
        let dir = bad.write();
        let err = resolve_device(&ConfigRoot::new(dir.path()), "dev", &Overrides::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("does not take `driver`"), "{err}");
        assert!(err.contains("devices/dev.toml"), "{err}");
    }

    /// The nonfree-firmware axis, both ways round, on one tree.
    ///
    /// The two hardware layers declare blobs; nothing else changes between the runs
    /// but the kernel's `libre`. Asserting the *whole* package list each way is the
    /// point: it shows both that the blobs leave on a libre build and that nothing
    /// else does, which a `!contains` on the firmware names alone would not.
    #[test]
    fn a_libre_kernel_drops_the_hardware_layers_nonfree_firmware() {
        let blobbed = Tree {
            base_packages: &["base-pkg"],
            soc_packages: &["soc-pkg"],
            soc_nonfree: &["firmware-soc"],
            device_packages: &["device-pkg"],
            device_nonfree: &["firmware-board"],
            ..Default::default()
        };
        let dir = blobbed.write();
        let b = resolve_device(&ConfigRoot::new(dir.path()), "dev", &Overrides::default()).unwrap();
        assert!(!image_of(&b).libre);
        // Each layer's firmware merges directly after that layer's own packages.
        assert_eq!(
            image_of(&b).rootfs_packages,
            vec![
                "base-pkg",
                "initramfs-tools",
                "systemd-timesyncd",
                "soc-pkg",
                "firmware-soc",
                "device-pkg",
                "firmware-board"
            ]
        );

        let libre = Tree {
            libre: true,
            ..blobbed
        };
        let dir = libre.write();
        let b = resolve_device(&ConfigRoot::new(dir.path()), "dev", &Overrides::default()).unwrap();
        assert!(image_of(&b).libre);
        assert_eq!(
            image_of(&b).rootfs_packages,
            vec![
                "base-pkg",
                "initramfs-tools",
                "systemd-timesyncd",
                "soc-pkg",
                "device-pkg"
            ]
        );
        // Dropped from the include set, not pushed onto the exclude set: the blob is
        // unreachable, not unwanted, and excluding it would also forbid apt from
        // pulling it in as some other package's dependency.
        assert!(image_of(&b).rootfs_exclude.is_empty());
    }

    #[test]
    fn exclude_unions_across_layers_and_wins() {
        // base adds a/b/shared; soc drops b; device drops soc's c; the feature
        // drops base's a. The exclude set is the union (base→soc→bm→device→feat
        // order); the include set is the merge minus that union.
        let tree = Tree {
            base_packages: &["a", "b", "shared"],
            soc_packages: &["c"],
            soc_exclude: &["b"],
            bm_packages: &["d"],
            device_packages: &["e"],
            device_exclude: &["c"],
            features: vec![Feat {
                name: "f1",
                packages: &["g"],
                exclude: &["a"],
            }],
            ..Default::default()
        };
        let dir = tree.write();
        let root = ConfigRoot::new(dir.path());
        let ov = Overrides {
            features: Some(vec!["f1".into()]),
            ..Default::default()
        };
        let b = resolve_device(&root, "dev", &ov).unwrap();

        assert_eq!(image_of(&b).rootfs_exclude, vec!["b", "c", "a"]);
        // The generator's and the time client's packages follow the base and distro
        // layers' own.
        assert_eq!(
            image_of(&b).rootfs_packages,
            vec![
                "shared",
                "initramfs-tools",
                "systemd-timesyncd",
                "d",
                "e",
                "g"
            ]
        );
        // No name is both included and excluded — what the reconciliation guarantees.
        for x in &image_of(&b).rootfs_exclude {
            assert!(
                !image_of(&b).rootfs_packages.contains(x),
                "{x} leaked into the include set"
            );
        }
    }

    #[test]
    fn cli_override_beats_recipe_each_axis() {
        let tree = Tree {
            supported_kernels: &["k1", "k2"],
            features: vec![
                Feat {
                    name: "f1",
                    packages: &["p1"],
                    exclude: &[],
                },
                Feat {
                    name: "f2",
                    packages: &["p2"],
                    exclude: &[],
                },
            ],
            recipe: Some(RecipeSpec {
                kernel: Some("k1"),
                suite: Some("bookworm"),
                layout: Some("combined"),
                features: &["f1"],
                image_size: Some("1G"),
                extra_toml: "",
            }),
            ..Default::default()
        };
        let dir = tree.write();
        let root = ConfigRoot::new(dir.path());
        let cli = Overrides {
            kernel: Some("k2".into()),
            suite: Some("sid".into()),
            layout: Some(Layout::Split),
            features: Some(vec!["f2".into()]),
            image_size: Some("4G".into()),
            ..Default::default()
        };
        let b = resolve_recipe(&root, "rec", &cli).unwrap();
        assert_eq!(image_of(&b).kernel.id(), "k2");
        assert_eq!(image_of(&b).suite, "sid");
        assert_eq!(b.layout, Layout::Split);
        assert_eq!(image_of(&b).features, vec!["f2"]);
        assert_eq!(image_of(&b).image_size, "4G");
        assert!(image_of(&b).rootfs_packages.contains(&"p2".to_string()));
        assert!(!image_of(&b).rootfs_packages.contains(&"p1".to_string()));
    }

    #[test]
    fn recipe_axes_apply_when_cli_unset() {
        let tree = Tree {
            supported_kernels: &["k1", "k2"],
            features: vec![Feat {
                name: "f1",
                packages: &["p1"],
                exclude: &[],
            }],
            recipe: Some(RecipeSpec {
                kernel: Some("k2"),
                suite: Some("bookworm"),
                layout: Some("split"),
                features: &["f1"],
                image_size: Some("1G"),
                extra_toml: "",
            }),
            ..Default::default()
        };
        let dir = tree.write();
        let root = ConfigRoot::new(dir.path());
        let b = resolve_recipe(&root, "rec", &Overrides::default()).unwrap();
        assert_eq!(image_of(&b).kernel.id(), "k2");
        assert_eq!(image_of(&b).suite, "bookworm");
        assert_eq!(b.layout, Layout::Split);
        assert_eq!(image_of(&b).features, vec!["f1"]);
        assert_eq!(image_of(&b).image_size, "1G");
    }

    #[test]
    fn cli_some_empty_clears_recipe_features() {
        // `Some(vec![])` is an explicit "no features", distinct from `None`
        // (defer to the recipe). It must clear the recipe's feature set.
        let tree = Tree {
            features: vec![Feat {
                name: "f1",
                packages: &["p1"],
                exclude: &[],
            }],
            recipe: Some(RecipeSpec {
                features: &["f1"],
                ..Default::default()
            }),
            ..Default::default()
        };
        let dir = tree.write();
        let root = ConfigRoot::new(dir.path());
        let cli = Overrides {
            features: Some(vec![]),
            ..Default::default()
        };
        let b = resolve_recipe(&root, "rec", &cli).unwrap();
        assert!(image_of(&b).features.is_empty());
        assert!(!image_of(&b).rootfs_packages.contains(&"p1".to_string()));
    }

    /// A tree whose only feature is `data-volume`, with the recipe selecting the
    /// features given and appending `volumes` as raw TOML.
    fn data_volume_tree(features: &'static [&'static str], volumes: &'static str) -> Tree {
        Tree {
            features: vec![Feat {
                name: "data-volume",
                packages: &["e2fsprogs"],
                exclude: &[],
            }],
            recipe: Some(RecipeSpec {
                features,
                extra_toml: volumes,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    const ONE_VOLUME: &str = "\n[[data_volumes]]\nmatch = { kind = \"nvme\" }\n\
                              label = \"b2d-data\"\nmount = \"/srv\"\n";

    #[test]
    fn a_data_volume_resolves_with_its_feature() {
        let dir = data_volume_tree(&["data-volume"], ONE_VOLUME).write();
        let root = ConfigRoot::new(dir.path());
        let b = resolve_recipe(&root, "rec", &Overrides::default()).unwrap();
        assert_eq!(image_of(&b).data_volumes.len(), 1);
        assert_eq!(image_of(&b).data_volumes[0].label, "b2d-data");
        assert_eq!(image_of(&b).data_volumes[0].mount, "/srv");
        // Defaults fill in rather than being restated in every recipe.
        assert_eq!(
            image_of(&b).data_volumes[0].fstype,
            crate::datavolume::VolumeFs::Ext4
        );
        assert_eq!(
            image_of(&b).data_volumes[0].create,
            crate::datavolume::CreatePolicy::IfBlank
        );
    }

    #[test]
    fn each_half_of_the_data_volume_axis_is_useless_without_the_other() {
        // Declarations with no hook to act on them, and a hook with nothing to act
        // on: both are inert, and an image that silently came up without the disk
        // its recipe names is worse than a resolution error.
        let dir = data_volume_tree(&[], ONE_VOLUME).write();
        let err =
            resolve_recipe(&ConfigRoot::new(dir.path()), "rec", &Overrides::default()).unwrap_err();
        assert!(
            matches!(err, ConfigError::DataVolumeFeatureMismatch { .. }),
            "{err}"
        );

        let dir = data_volume_tree(&["data-volume"], "").write();
        let err =
            resolve_recipe(&ConfigRoot::new(dir.path()), "rec", &Overrides::default()).unwrap_err();
        assert!(
            matches!(err, ConfigError::DataVolumeFeatureMismatch { .. }),
            "{err}"
        );
    }

    #[test]
    fn an_ill_formed_data_volume_is_refused_at_resolution() {
        // The per-entry checks run through resolution, not only in the unit tests
        // of the type — a bad mount must never reach a rootfs.
        let bad = "\n[[data_volumes]]\nmatch = { kind = \"nvme\" }\n\
                   label = \"b2d-data\"\nmount = \"/\"\n";
        let dir = data_volume_tree(&["data-volume"], bad).write();
        let err =
            resolve_recipe(&ConfigRoot::new(dir.path()), "rec", &Overrides::default()).unwrap_err();
        assert!(matches!(err, ConfigError::DataVolumeMount { .. }), "{err}");
    }

    /// A 64-char lowercase-hex sha (all `seed`) — a well-formed content pin for the
    /// resolution tests, which validate + dedup but never fetch bytes.
    fn sha(seed: char) -> String {
        seed.to_string().repeat(64)
    }

    #[test]
    fn extra_debs_union_dedups_by_sha256() {
        // base pulls deb A; feature f1 pulls deb B and a byte-identical copy of A
        // (same sha256, different locator). The union is [A, B] — A dedups by
        // content and keeps base's locator (first appearance).
        let sha_a = sha('a');
        let sha_b = sha('b');
        let tree = Tree {
            features: vec![Feat {
                name: "f1",
                packages: &["p1"],
                exclude: &[],
            }],
            ..Default::default()
        };
        let dir = tree.write();
        let p = dir.path();
        fs::write(
            p.join("base.toml"),
            format!(
                "packages = []\nexclude = []\n\
                 extra_debs = [{{ path = \"vendor/a.deb\", sha256 = \"{sha_a}\" }}]\n"
            ),
        )
        .unwrap();
        fs::write(
            p.join("features/f1.toml"),
            format!(
                "description = \"f\"\npackages = [\"p1\"]\nrequires_soc = [\"rk3588\"]\n\
                 extra_debs = [{{ path = \"vendor/b.deb\", sha256 = \"{sha_b}\" }}, \
                 {{ url = \"https://x/a.deb\", sha256 = \"{sha_a}\" }}]\n"
            ),
        )
        .unwrap();
        let root = ConfigRoot::new(p);
        let ov = Overrides {
            features: Some(vec!["f1".into()]),
            ..Default::default()
        };
        let b = resolve_device(&root, "dev", &ov).unwrap();

        assert_eq!(
            image_of(&b).extra_debs.len(),
            2,
            "the A-copy dedups by sha256"
        );
        assert_eq!(image_of(&b).extra_debs[0].sha256, sha_a);
        // First appearance wins: base's `path` locator, not the feature's `url` copy.
        assert_eq!(
            image_of(&b).extra_debs[0].path.as_deref(),
            Some("vendor/a.deb")
        );
        assert!(image_of(&b).extra_debs[0].url.is_none());
        assert_eq!(image_of(&b).extra_debs[1].sha256, sha_b);
    }

    #[test]
    fn extra_debs_default_to_the_image_and_a_stage_is_named_explicitly() {
        // An entry that says nothing goes to the image, which is what every existing
        // pin means; naming a stage is what routes bytes to a build root.
        let sha_a = sha('a');
        let sha_b = sha('b');
        let tree = Tree::default().write();
        let p = tree.path();
        fs::write(
            p.join("base.toml"),
            format!(
                "packages = []\nexclude = []\n\
                 extra_debs = [{{ path = \"vendor/a.deb\", sha256 = \"{sha_a}\" }}, \
                 {{ path = \"vendor/b.deb\", sha256 = \"{sha_b}\", targets = [\"ffmpeg\"] }}]\n"
            ),
        )
        .unwrap();
        let root = ConfigRoot::new(p);
        let b = resolve_device(&root, "dev", &Overrides::default()).unwrap();
        let debs = &image_of(&b).extra_debs;
        assert!(debs[0].wanted_at(crate::model::ExtraDebTarget::Image));
        assert!(!debs[0].wanted_at(crate::model::ExtraDebTarget::Ffmpeg));
        assert!(debs[1].wanted_at(crate::model::ExtraDebTarget::Ffmpeg));
        assert!(
            !debs[1].wanted_at(crate::model::ExtraDebTarget::Image),
            "naming a stage replaces the default rather than adding to it"
        );
    }

    #[test]
    fn an_extra_deb_with_no_target_is_rejected_at_resolve() {
        // Config that can never take effect is a mistake, not a no-op.
        let tree = Tree::default().write();
        let p = tree.path();
        fs::write(
            p.join("base.toml"),
            format!(
                "packages = []\nexclude = []\n\
                 extra_debs = [{{ path = \"vendor/a.deb\", sha256 = \"{}\", targets = [] }}]\n",
                sha('a')
            ),
        )
        .unwrap();
        let root = ConfigRoot::new(p);
        assert!(matches!(
            resolve_device(&ConfigRoot::new(root.path()), "dev", &Overrides::default())
                .unwrap_err(),
            ConfigError::ExtraDebNoTarget { .. }
        ));
    }

    #[test]
    fn ffmpeg_libs_union_across_features_and_dedup_by_flag() {
        // Two features listing the same library contribute one flag: the flag is what
        // is passed to ./configure, and passing it twice is not a second library.
        let tree = Tree {
            features: vec![
                Feat {
                    name: "f1",
                    packages: &["p1"],
                    exclude: &[],
                },
                Feat {
                    name: "f2",
                    packages: &["p2"],
                    exclude: &[],
                },
            ],
            ..Default::default()
        };
        let dir = tree.write();
        let p = dir.path();
        fs::write(
            p.join("features/f1.toml"),
            "description = \"f\"\npackages = [\"p1\"]\nrequires_soc = [\"rk3588\"]\n\
             ffmpeg_libs = [{ flag = \"--enable-libdavs2\", links = [\"libdavs2-16\", \"libdavs2-dev\"] }]\n",
        )
        .unwrap();
        fs::write(
            p.join("features/f2.toml"),
            "description = \"f\"\npackages = [\"p2\"]\nrequires_soc = [\"rk3588\"]\n\
             ffmpeg_libs = [{ flag = \"--enable-libdavs2\", links = [\"libdavs2-16\", \"libdavs2-dev\"] }, \
             { flag = \"--enable-libuavs3d\", links = [\"libuavs3d1\", \"libuavs3d-dev\"] }]\n",
        )
        .unwrap();
        let root = ConfigRoot::new(p);
        let ov = Overrides {
            features: Some(vec!["f1".into(), "f2".into()]),
            ..Default::default()
        };
        let b = resolve_device(&root, "dev", &ov).unwrap();
        let flags: Vec<&str> = image_of(&b)
            .ffmpeg_libs
            .iter()
            .map(|l| l.flag.as_str())
            .collect();
        assert_eq!(flags, ["--enable-libdavs2", "--enable-libuavs3d"]);
    }

    /// A `dotnet-deb` app declaration as a feature file writes it, with `edit`
    /// applied to the field set first. The fields are the ones a real declaration
    /// contains, so a test changes only what it is about.
    fn dotnet_app_toml(edit: impl FnOnce(&mut std::collections::BTreeMap<&str, String>)) -> String {
        let mut f: std::collections::BTreeMap<&str, String> = [
            ("name", "\"jellyfin\"".to_string()),
            ("git", "\"https://x/jellyfin.git\"".to_string()),
            ("ref", "\"v12.1\"".to_string()),
            ("deb", "\"jellyfin-server\"".to_string()),
            ("patch_series", "[\"jellyfin\"]".to_string()),
            ("patches_url", "\"https://x/patches.git\"".to_string()),
            ("kind", "\"dotnet-deb\"".to_string()),
            (
                "packaging",
                "{ git = \"https://x/jellyfin-packaging.git\", ref = \"v12.1-1\" }".to_string(),
            ),
            ("source_dir", "\"jellyfin-server\"".to_string()),
            ("project", "\"Jellyfin.Server\"".to_string()),
            ("sdk_version", "\"10.0.401\"".to_string()),
            ("sha512", format!("{{ amd64 = \"{}\" }}", "a".repeat(128))),
        ]
        .into_iter()
        .collect();
        edit(&mut f);
        let top = [
            "name",
            "git",
            "ref",
            "deb",
            "patch_series",
            "patches_url",
            "patches_ref",
        ];
        let mut out = String::from("[[apps]]\n");
        for key in top {
            if let Some(v) = f.get(key) {
                out.push_str(&format!("{key} = {v}\n"));
            }
        }
        out.push_str("[apps.build]\n");
        for key in ["kind", "packaging", "source_dir", "project"] {
            if let Some(v) = f.get(key) {
                out.push_str(&format!("{key} = {v}\n"));
            }
        }
        out.push_str("[apps.build.sdk]\n");
        if let Some(v) = f.get("sdk_version") {
            out.push_str(&format!("version = {v}\n"));
        }
        if let Some(v) = f.get("sha512") {
            out.push_str(&format!("sha512 = {v}\n"));
        }
        out
    }

    /// Write `features/<name>.toml` declaring `apps` (already-rendered TOML) into a
    /// one-feature-per-name tree, and resolve the device with those features selected.
    fn resolve_with_app_features(
        features: &[(&'static str, String)],
    ) -> Result<ResolvedBuild, ConfigError> {
        let tree = Tree {
            features: features
                .iter()
                .map(|(name, _)| Feat {
                    name,
                    packages: &["p1"],
                    exclude: &[],
                })
                .collect(),
            ..Default::default()
        };
        let dir = tree.write();
        let p = dir.path();
        for (name, apps) in features {
            fs::write(
                p.join(format!("features/{name}.toml")),
                format!(
                    "description = \"f\"\npackages = [\"p1\"]\nrequires_soc = [\"rk3588\"]\n{apps}"
                ),
            )
            .unwrap();
        }
        let root = ConfigRoot::new(p);
        let ov = Overrides {
            features: Some(features.iter().map(|(n, _)| n.to_string()).collect()),
            ..Default::default()
        };
        resolve_device(&root, "dev", &ov)
    }

    /// The same app declared twice is one app. Two features can both want a server
    /// without the selection having to know which of them is "the" declaration.
    #[test]
    fn apps_union_across_features_and_dedup_by_name() {
        let app = dotnet_app_toml(|_| {});
        let b = resolve_with_app_features(&[("f1", app.clone()), ("f2", app)]).unwrap();
        let apps = &image_of(&b).apps;
        assert_eq!(apps.len(), 1, "the second declaration is the same app");
        assert_eq!(apps[0].name, "jellyfin");
        assert_eq!(apps[0].deb, "jellyfin-server");
        let AppBuild::DotnetDeb(d) = &apps[0].build;
        assert_eq!(d.source_dir, "jellyfin-server");
        assert_eq!(d.sdk.version, "10.0.401");
    }

    /// An app's deb is installed whether or not its feature also lists it: the build
    /// produced it for this image, and a feature should not have to say it twice.
    #[test]
    fn an_apps_deb_is_in_the_image_package_set() {
        let b = resolve_with_app_features(&[("f1", dotnet_app_toml(|_| {}))]).unwrap();
        let pkgs = &image_of(&b).rootfs_packages;
        assert_eq!(
            pkgs.iter().filter(|p| *p == "jellyfin-server").count(),
            1,
            "added once: {pkgs:?}"
        );
        assert!(b.compiles_from_source(), "an app is compiled from source");
    }

    /// Two features naming one app at different refs is refused rather than silently
    /// resolved to whichever was selected first — a build would otherwise contain a
    /// version neither feature asked for.
    #[test]
    fn apps_that_disagree_are_a_resolve_error() {
        let a = dotnet_app_toml(|_| {});
        let b = dotnet_app_toml(|f| {
            f.insert("ref", "\"v12.0\"".into());
        });
        assert!(matches!(
            resolve_with_app_features(&[("f1", a), ("f2", b)]),
            Err(ConfigError::ConflictingApp { .. })
        ));
    }

    /// The default patches ref is filled in at resolution, so a declaration that
    /// states it and one that omits it are the same app rather than a conflict.
    #[test]
    fn the_default_patches_ref_is_filled_before_apps_are_compared() {
        let spelled = dotnet_app_toml(|f| {
            f.insert("patches_ref", "\"main\"".into());
        });
        let b =
            resolve_with_app_features(&[("f1", dotnet_app_toml(|_| {})), ("f2", spelled)]).unwrap();
        assert_eq!(image_of(&b).apps[0].patches_ref.as_deref(), Some("main"));

        let unpatched = dotnet_app_toml(|f| {
            f.remove("patch_series");
            f.insert("patches_ref", "\"main\"".into());
        });
        let b = resolve_with_app_features(&[("f1", unpatched)]).unwrap();
        assert_eq!(
            image_of(&b).apps[0].patches_ref,
            None,
            "a ref with no series to pin is dropped"
        );
    }

    /// Every field the stage turns into a path, a URL or a cache key is checked at
    /// resolve rather than discovered mid-build.
    #[test]
    fn an_app_the_stage_could_not_build_is_refused() {
        type Edit = fn(&mut std::collections::BTreeMap<&str, String>);
        let cases: &[(&str, Edit)] = &[
            ("path-escaping name", |f| {
                f.insert("name", "\"../escape\"".into());
            }),
            ("non-dpkg deb", |f| {
                f.insert("deb", "\"JELLYFIN_SERVER\"".into());
            }),
            ("absolute source_dir", |f| {
                f.insert("source_dir", "\"/jellyfin-server\"".into());
            }),
            ("parent in project", |f| {
                f.insert("project", "\"../Jellyfin.Server\"".into());
            }),
            ("sdk version with a slash", |f| {
                f.insert("sdk_version", "\"10.0/401\"".into());
            }),
            ("short sha512", |f| {
                f.insert("sha512", "{ amd64 = \"abc\" }".into());
            }),
            ("host .NET has no SDK for", |f| {
                f.insert("sha512", format!("{{ riscv64 = \"{}\" }}", "a".repeat(128)));
            }),
            ("series without a patches_url", |f| {
                f.remove("patches_url");
            }),
            ("unknown build kind", |f| {
                f.insert("kind", "\"meson\"".into());
            }),
        ];
        for (what, edit) in cases {
            let app = dotnet_app_toml(*edit);
            assert!(
                resolve_with_app_features(&[("f1", app)]).is_err(),
                "accepted an app with a {what}"
            );
        }
        let no_url = dotnet_app_toml(|f| {
            f.remove("patches_url");
        });
        assert!(matches!(
            resolve_with_app_features(&[("f1", no_url)]),
            Err(ConfigError::MissingAppPatchesUrl { .. })
        ));
    }

    #[test]
    fn extra_deb_malformed_pin_is_rejected_at_resolve() {
        // A bad sha256 fails at resolve, not deep in the fetch/verify at build.
        let tree = Tree::default().write();
        let p = tree.path();
        fs::write(
            p.join("base.toml"),
            "packages = []\nexclude = []\n\
             extra_debs = [{ path = \"vendor/a.deb\", sha256 = \"not-hex\" }]\n",
        )
        .unwrap();
        let root = ConfigRoot::new(p);
        assert!(matches!(
            resolve_device(&root, "dev", &Overrides::default()).unwrap_err(),
            ConfigError::ExtraDebBadHash { .. }
        ));

        // A missing locator is likewise a resolve-time error.
        let sha_a = sha('a');
        fs::write(
            p.join("base.toml"),
            format!("packages = []\nexclude = []\nextra_debs = [{{ sha256 = \"{sha_a}\" }}]\n"),
        )
        .unwrap();
        assert!(matches!(
            resolve_device(&ConfigRoot::new(p), "dev", &Overrides::default()).unwrap_err(),
            ConfigError::ExtraDebLocator { .. }
        ));
    }

    /// A tree whose `nonfree` feature sets `ffmpeg_nonfree`, with a recipe that
    /// selects nothing — so a test picks the feature through an override or a variant
    /// reference and can append its own `[support]` block.
    fn nonfree_tree(recipe_features: &'static [&'static str], extra_toml: &'static str) -> TempDir {
        let tree = Tree {
            features: vec![Feat {
                name: "nonfree",
                packages: &[],
                exclude: &[],
            }],
            recipe: Some(RecipeSpec {
                features: recipe_features,
                extra_toml,
                ..Default::default()
            }),
            ..Default::default()
        };
        let dir = tree.write();
        fs::write(
            dir.path().join("features/nonfree.toml"),
            "description = \"nonfree ffmpeg\"\nffmpeg_nonfree = true\n",
        )
        .unwrap();
        dir
    }

    #[test]
    fn the_license_flavor_is_free_unless_a_feature_asks_otherwise() {
        // The default across every build: no feature sets it, so nothing ships an
        // undistributable FFmpeg by accident.
        let dir = nonfree_tree(&[], "");
        let root = ConfigRoot::new(dir.path());
        let plain = resolve_device(&root, "dev", &Overrides::default()).unwrap();
        assert!(!image_of(&plain).ffmpeg_nonfree);

        // And it takes exactly one selected feature to change it.
        let ov = Overrides {
            features: Some(vec!["nonfree".into()]),
            ..Default::default()
        };
        assert!(image_of(&resolve_device(&root, "dev", &ov).unwrap()).ffmpeg_nonfree);
    }

    #[test]
    fn a_nonfree_variant_reference_resolves_but_a_claimed_recipe_does_not() {
        // The intended path: reach the flavor as `<recipe>+<feature>`. The base
        // recipe's claim describes the point it authored, not this one, so the variant
        // resolves — and has no claim of its own, since a claim lives on a recipe
        // and there is no recipe here.
        let dir = nonfree_tree(
            &[],
            "[support]\nstatus = \"expected\"\ndate = \"2026-08-11\"\n",
        );
        let root = ConfigRoot::new(dir.path());
        let variant = resolve_recipe(&root, "rec+nonfree", &Overrides::default()).unwrap();
        assert!(image_of(&variant).ffmpeg_nonfree);

        // Authoring the same point as a recipe *with* a claim is the thing that must
        // not stand: a claim says a configuration is fit to publish, and this one may
        // not be published at all.
        let dir = nonfree_tree(
            &["nonfree"],
            "[support]\nstatus = \"expected\"\ndate = \"2026-08-11\"\n",
        );
        let root = ConfigRoot::new(dir.path());
        match resolve_recipe(&root, "rec", &Overrides::default()).unwrap_err() {
            ConfigError::NonfreeSupportClaim { recipe, feature } => {
                assert_eq!(recipe, "rec");
                assert_eq!(feature, "nonfree");
            }
            other => panic!("expected NonfreeSupportClaim, got {other:?}"),
        }

        // Without the claim the same authored recipe is fine — the gate is on the
        // pairing, not on the flavor, which is buildable by design.
        let dir = nonfree_tree(&["nonfree"], "");
        let root = ConfigRoot::new(dir.path());
        assert!(
            image_of(&resolve_recipe(&root, "rec", &Overrides::default()).unwrap()).ffmpeg_nonfree
        );
    }

    #[test]
    fn media_accel_feature_on_a_sourceless_soc_is_rejected() {
        // A feature that builds the media-accel stack requires the SoC to supply the
        // `[userspace]`/`[ffmpeg]` sources. Rewrite the synthetic SoC to omit them
        // and mark the feature `requires_media_accel`: resolution must fail with the
        // dedicated error naming the feature, not build a stack with no
        // sources.
        let tree = Tree {
            features: vec![Feat {
                name: "accel",
                packages: &["p1"],
                exclude: &[],
            }],
            ..Default::default()
        };
        let dir = tree.write();
        let p = dir.path();
        // SoC layer with no media-accel source stanzas.
        fs::write(
            p.join("socs/rk3588.toml"),
            "description = \"soc\"\narch = \"arm64\"\ndt_dir = \"rockchip\"\n",
        )
        .unwrap();
        // The feature opts into the media-accel build.
        fs::write(
            p.join("features/accel.toml"),
            "description = \"accel\"\npackages = [\"p1\"]\nrequires_soc = [\"rk3588\"]\n\
             requires_media_accel = true\n",
        )
        .unwrap();
        let root = ConfigRoot::new(p);
        let cli = Overrides {
            features: Some(vec!["accel".into()]),
            ..Default::default()
        };
        match resolve_device(&root, "dev", &cli).unwrap_err() {
            ConfigError::FeatureRequiresMediaAccel { feature, soc } => {
                assert_eq!(feature, "accel");
                assert_eq!(soc, "rk3588");
            }
            other => panic!("expected FeatureRequiresMediaAccel, got {other:?}"),
        }
    }

    /// A package that exists only in some suites is contributed only there.
    ///
    /// The worked case is `nmtui`: it left `network-manager` for a package of its own
    /// at 1.56.0-4, so a layer that wants the tool has to name a different package
    /// depending on which suite the recipe picked.
    #[test]
    fn a_conditional_package_is_installed_only_on_the_suites_it_names() {
        let tree = |suite| Tree {
            soc_packages: &[
                "network-manager",
                r#"{ name = "network-manager-tui", suites = ["forky", "sid"] }"#,
            ],
            recipe: Some(RecipeSpec {
                suite: Some(suite),
                ..Default::default()
            }),
            ..Default::default()
        };

        let dir = tree("forky").write();
        let b = resolve_recipe(&ConfigRoot::new(dir.path()), "rec", &Overrides::default())
            .expect("the forky recipe resolves");
        assert_eq!(
            image_of(&b).rootfs_packages,
            vec![
                "initramfs-tools",
                "systemd-timesyncd",
                "network-manager",
                "network-manager-tui"
            ],
            "forky includes the split-out package",
        );

        let dir = tree("trixie").write();
        let b = resolve_recipe(&ConfigRoot::new(dir.path()), "rec", &Overrides::default())
            .expect("the trixie recipe resolves");
        assert_eq!(
            image_of(&b).rootfs_packages,
            vec!["initramfs-tools", "systemd-timesyncd", "network-manager"],
            "trixie does not, and the entry contributes nothing there",
        );
    }

    /// A rename is two entries over disjoint suites, and exactly one applies to any
    /// build. A conditional entry that does not apply must not reserve its slot, or the
    /// second of the pair would be de-duplicated against a package that was never added.
    #[test]
    fn a_renamed_package_resolves_to_one_name_per_suite() {
        let tree = |suite| Tree {
            soc_packages: &[
                r#"{ name = "libv4l-0", suites = ["bookworm"] }"#,
                r#"{ name = "libv4l-0t64", suites = ["trixie", "forky"] }"#,
            ],
            recipe: Some(RecipeSpec {
                suite: Some(suite),
                ..Default::default()
            }),
            ..Default::default()
        };

        let dir = tree("bookworm").write();
        let b = resolve_recipe(&ConfigRoot::new(dir.path()), "rec", &Overrides::default())
            .expect("the bookworm recipe resolves");
        assert_eq!(
            image_of(&b).rootfs_packages,
            vec!["initramfs-tools", "systemd-timesyncd", "libv4l-0"]
        );

        let dir = tree("forky").write();
        let b = resolve_recipe(&ConfigRoot::new(dir.path()), "rec", &Overrides::default())
            .expect("the forky recipe resolves");
        assert_eq!(
            image_of(&b).rootfs_packages,
            vec!["initramfs-tools", "systemd-timesyncd", "libv4l-0t64"]
        );
    }

    /// An entry that applies to no suite at all is refused rather than silently
    /// contributing nothing, wherever in the tree it is written.
    #[test]
    fn an_entry_naming_no_suite_fails_the_resolve() {
        let tree = Tree {
            soc_packages: &[r#"{ name = "nmtui", suites = [] }"#],
            ..Default::default()
        };
        let dir = tree.write();
        let err = resolve_device(&ConfigRoot::new(dir.path()), "dev", &Overrides::default())
            .expect_err("an entry applying to nothing is refused");
        assert!(
            matches!(err, ConfigError::PackageCondition { ref package, .. } if package == "nmtui"),
            "{err:?}",
        );
    }

    /// Add the test Ubuntu layer beside the tree's Debian one.
    fn with_ubuntu(dir: &TempDir) {
        fs::write(
            dir.path().join("distros/ubuntu.toml"),
            crate::distro::TEST_UBUNTU,
        )
        .unwrap();
    }

    /// A recipe naming `suite`, over a tree that otherwise takes its defaults.
    fn recipe_on(suite: &'static str) -> Tree {
        Tree {
            recipe: Some(RecipeSpec {
                suite: Some(suite),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// The suite picks the distro layer, and the layer fills in everything about the
    /// image that differs between distributions: its archive, its account, its
    /// initramfs generator, its time client and its own packages.
    #[test]
    fn a_suite_resolves_to_the_distro_layer_that_serves_it() {
        let dir = Tree {
            base_packages: &["shared"],
            ..recipe_on("resolute")
        }
        .write();
        with_ubuntu(&dir);
        let b = resolve_recipe(&ConfigRoot::new(dir.path()), "rec", &Overrides::default())
            .expect("the resolute recipe resolves");
        assert_eq!(b.distro.name, "ubuntu");
        assert_eq!(
            b.distro
                .pockets
                .iter()
                .map(|p| p.suite.as_str())
                .collect::<Vec<_>>(),
            ["resolute", "resolute-updates", "resolute-security"]
        );
        assert_eq!(
            b.distro.pockets[2].mirror,
            "http://security.ubuntu.com/ubuntu"
        );
        let image = image_of(&b);
        assert_eq!(image.user, "ubuntu");
        assert_eq!(
            image.initramfs_generator,
            crate::distro::InitramfsGenerator::Dracut
        );
        assert_eq!(image.time_client, crate::distro::TimeClient::Chrony);
        assert_eq!(image.components.len(), 4);
        // The base layer's, then the distro's, then the generator's and the time
        // client's package.
        assert_eq!(
            image.rootfs_packages,
            ["shared", "ubuntu-only", "dracut", "chrony"]
        );
        assert_eq!(image.rootfs_exclude, ["ubuntu-excluded"]);

        // The same tree's Debian suite takes the Debian layer, which names none of it.
        let dir = Tree {
            base_packages: &["shared"],
            ..recipe_on("forky")
        }
        .write();
        with_ubuntu(&dir);
        let b = resolve_recipe(&ConfigRoot::new(dir.path()), "rec", &Overrides::default())
            .expect("the forky recipe resolves");
        assert_eq!(b.distro.name, "debian");
        assert_eq!(image_of(&b).user, "debian");
        assert_eq!(
            image_of(&b).time_client,
            crate::distro::TimeClient::SystemdTimesyncd
        );
        assert_eq!(
            image_of(&b).rootfs_packages,
            ["shared", "initramfs-tools", "systemd-timesyncd"]
        );
        assert!(image_of(&b).rootfs_exclude.is_empty());
    }

    /// A suite no layer lists has no archive to resolve against, and the refusal says
    /// what each layer does serve.
    #[test]
    fn a_suite_no_distro_layer_serves_is_refused() {
        let dir = recipe_on("noble").write();
        with_ubuntu(&dir);
        match resolve_recipe(&ConfigRoot::new(dir.path()), "rec", &Overrides::default()) {
            Err(ConfigError::UnknownSuite {
                suite,
                arch,
                served,
            }) => {
                assert_eq!(suite, "noble");
                assert_eq!(arch, "arm64");
                assert!(served.contains("ubuntu (arm64): resolute"), "{served}");
                assert!(
                    served.contains("debian (arm64, armv7, riscv64): "),
                    "{served}"
                );
            }
            other => panic!("expected UnknownSuite, got {other:?}"),
        }
    }

    /// Two layers claiming one suite would make the archive depend on which file was
    /// read first, so the claim is refused rather than decided by order.
    #[test]
    fn a_suite_two_distro_layers_claim_is_refused() {
        let dir = recipe_on("forky").write();
        fs::write(
            dir.path().join("distros/ubuntu.toml"),
            crate::distro::TEST_UBUNTU.replace("[\"resolute\"]", "[\"resolute\", \"forky\"]"),
        )
        .unwrap();
        match resolve_recipe(&ConfigRoot::new(dir.path()), "rec", &Overrides::default()) {
            Err(ConfigError::AmbiguousSuite {
                suite,
                arch,
                distros,
            }) => {
                assert_eq!(suite, "forky");
                assert_eq!(arch, "arm64");
                assert_eq!(distros, "debian, ubuntu");
            }
            other => panic!("expected AmbiguousSuite, got {other:?}"),
        }
    }

    /// A Raspbian-shaped layer: ARMv6 only, one suite Debian also serves, and Debian's
    /// archive for the host roots.
    const TEST_RASPBIAN: &str = r#"
description = "Raspbian"
suites = ["forky"]
arches = ["armv6"]
host_distro = "debian"
mirror = "http://archive.raspbian.org/raspbian"
components = ["main", "contrib", "non-free", "rpi"]
free_components = ["main"]
keyring = "raspbian-archive-keyring.gpg"
image_keyring = "/usr/share/keyrings/raspbian-archive-keyring.gpg"
default_user = "debian"
initramfs_generator = "initramfs-tools"
time_client = "systemd-timesyncd"
"#;

    /// The default fixture tree plus an ARMv6 board on `rpi-firmware`: its arch, SoC,
    /// boot method, kernel, device and the Raspbian layer. `bm_extra` and `soc_extra`
    /// are appended to the boot method and SoC as the [`Tree`] fields are.
    fn rpi_tree(bm_extra: &str, soc_extra: &str, device_extra: &str) -> TempDir {
        let dir = Tree::default().write();
        let p = dir.path();
        fs::write(p.join("distros/raspbian.toml"), TEST_RASPBIAN).unwrap();
        fs::write(
            p.join("arches/armv6.toml"),
            "kernel_arch = \"arm\"\nkbuild_image = \"arch/arm/boot/zImage\"\n\
             cross_compile = \"arm-linux-gnueabihf-\"\n",
        )
        .unwrap();
        fs::write(
            p.join("socs/bcm2835.toml"),
            format!("description = \"soc\"\narch = \"armv6\"\ndt_dir = \"broadcom\"\n{soc_extra}"),
        )
        .unwrap();
        fs::write(
            p.join("boot-methods/rpi-firmware.toml"),
            format!(
                "description = \"bm\"\nsupported_socs = [\"bcm2835\"]\npartition_offset = \"4MiB\"\nboot_size = \"256MiB\"\n\
                 config_txt = [\"enable_uart=1\"]\n{bm_extra}"
            ),
        )
        .unwrap();
        fs::write(
            p.join("kernels/kpi.toml"),
            "flavor = \"mainline\"\nsource = \"linux-stable\"\nbase_defconfig = \"defconfig\"\n\
             config_fragments = []\npatch_series = []\nsupported_socs = [\"bcm2835\"]\n",
        )
        .unwrap();
        fs::write(
            p.join("devices/zero.toml"),
            format!(
                "description = \"zero\"\nsoc = \"bcm2835\"\nboot_method = \"rpi-firmware\"\n\
                 supported_boot_methods = [\"rpi-firmware\"]\n\
                 kernel_dtb = \"broadcom/bcm2835-rpi-zero-w.dtb\"\ndevice_config_fragments = []\n\
                 supported_kernels = [\"kpi\"]\ndefault_kernel = \"kpi\"\n\
                 supported_suites = [\"*\"]\ndefault_suite = \"forky\"\n\
                 default_layout = \"combined\"\nhostname = \"zero\"\nimage_size = \"2G\"\n{device_extra}"
            ),
        )
        .unwrap();
        dir
    }

    /// The SoC's GPU firmware, as `socs/bcm2835.toml` states it.
    const GPU_FIRMWARE: &str = "[gpu_firmware]\n\
        files = [\"bootcode.bin\", \"start.elf\", \"fixup.dat\"]\n\
        [gpu_firmware.upstream]\ngit = \"https://example.invalid/firmware.git\"\n\
        ref = \"1.20260915\"\ndir = \"boot\"\n";

    /// One suite, two archives: an ARMv6 board resolves forky to Raspbian and provisions
    /// its host roots from Debian, while an arm64 board on the same tree keeps Debian
    /// for both.
    #[test]
    fn a_suite_resolves_per_architecture_and_a_host_distro_serves_the_host_roots() {
        let dir = rpi_tree("", GPU_FIRMWARE, "");
        let root = ConfigRoot::new(dir.path());
        let b = resolve_device(&root, "zero", &Overrides::default()).unwrap();
        assert_eq!(b.arch, Arch::Armv6);
        assert_eq!(b.distro.name, "raspbian");
        assert_eq!(
            b.distro.release().mirror,
            "http://archive.raspbian.org/raspbian"
        );
        assert_eq!(b.host_distro.name, "debian");
        assert_eq!(b.host_distro.release().suite, "forky");
        assert_eq!(b.host_distro.keyring, "debian-archive-keyring.gpg");

        let b = resolve_device(&root, "dev", &Overrides::default()).unwrap();
        assert_eq!(b.distro.name, "debian");
        assert_eq!(b.host_distro, b.distro);
    }

    /// A host distro has to serve the suite the image is built from, since its roots
    /// compile what the image installs.
    #[test]
    fn a_host_distro_that_lacks_the_suite_is_refused() {
        let dir = rpi_tree("", GPU_FIRMWARE, "");
        fs::write(
            dir.path().join("distros/raspbian.toml"),
            TEST_RASPBIAN.replace("[\"forky\"]", "[\"forky\", \"bullseye\"]"),
        )
        .unwrap();
        let overrides = Overrides {
            suite: Some("bullseye".into()),
            ..Default::default()
        };
        match resolve_device(&ConfigRoot::new(dir.path()), "zero", &overrides) {
            Err(ConfigError::BadHostDistro { distro, host, .. }) => {
                assert_eq!((distro.as_str(), host.as_str()), ("raspbian", "debian"));
            }
            other => panic!("expected BadHostDistro, got {other:?}"),
        }
    }

    #[test]
    fn an_rpi_firmware_build_resolves_its_boot_volume_and_gpu_firmware() {
        let dir = rpi_tree("", GPU_FIRMWARE, "");
        let b =
            resolve_device(&ConfigRoot::new(dir.path()), "zero", &Overrides::default()).unwrap();
        assert_eq!(b.boot.partition_table(), PartitionTable::Mbr);
        assert_eq!(b.boot.partition_offset(), "4MiB");
        let rpi = b.boot.rpi_firmware().expect("the board boots rpi-firmware");
        assert_eq!(rpi.boot_size, "256MiB");
        assert_eq!(rpi.config_txt, ["enable_uart=1"]);
        assert_eq!(
            rpi.gpu_firmware.files,
            ["bootcode.bin", "start.elf", "fixup.dat"]
        );
        assert_eq!(rpi.gpu_firmware.upstream.git_ref, "1.20260915");
        // No loader: the firmware reads config.txt itself, off the boot volume the boot
        // method sizes.
        assert!(image_of(&b).loader.is_none());
        assert_eq!(
            b.as_image().unwrap().boot_volume(),
            Some((BootVolume::Firmware, "256MiB"))
        );
        assert_eq!(BootVolume::Firmware.mount_point(), "/boot/firmware");
        assert_eq!(BootVolume::Firmware.describe(), "boot volume");
        assert_eq!(b.boot.partition_table().to_string(), "MBR");
    }

    #[test]
    fn an_rpi_firmware_build_refuses_what_the_firmware_cannot_act_on() {
        let refused = |bm: &str, soc: &str, overrides: Overrides| {
            let dir = rpi_tree(bm, soc, "");
            resolve_device(&ConfigRoot::new(dir.path()), "zero", &overrides)
                .expect_err("the build is refused")
        };
        let what = |e: ConfigError| match e {
            ConfigError::InvalidField { what, .. } => what,
            other => panic!("expected InvalidField, got {other:?}"),
        };
        // The SoC must name its firmware.
        assert!(matches!(
            refused("", "", Overrides::default()),
            ConfigError::MissingBootField { .. }
        ));
        // A key the hook writes, a quote, and a line that is no directive.
        for line in ["kernel=zImage", "dtparam=\"x\"", "disable_splash"] {
            let bm = format!("config_txt = [\"enable_uart=1\", {line:?}]\n");
            let dir = rpi_tree("", GPU_FIRMWARE, "");
            fs::write(
                dir.path().join("boot-methods/rpi-firmware.toml"),
                format!(
                    "description = \"bm\"\nsupported_socs = [\"bcm2835\"]\npartition_offset = \"4MiB\"\n\
                     boot_size = \"256MiB\"\n{bm}"
                ),
            )
            .unwrap();
            let e = resolve_device(&ConfigRoot::new(dir.path()), "zero", &Overrides::default())
                .expect_err(line);
            assert_eq!(what(e), "config_txt", "{line}");
        }
        // A firmware file that is a path, and one named twice.
        for files in [
            "[\"boot/start.elf\"]",
            "[\"start.elf\", \"start.elf\"]",
            "[]",
        ] {
            let soc =
                GPU_FIRMWARE.replace("[\"bootcode.bin\", \"start.elf\", \"fixup.dat\"]", files);
            assert_eq!(
                what(refused("", &soc, Overrides::default())),
                "gpu_firmware.files",
                "{files}"
            );
        }
        // A blob repository the build could not fetch from.
        let soc = GPU_FIRMWARE.replace("dir = \"boot\"", "dir = \"../boot\"");
        assert!(matches!(
            refused("", &soc, Overrides::default()),
            ConfigError::BadBlobUpstream {
                table: "gpu_firmware.upstream",
                ..
            }
        ));
        // No second medium, no loader to choose, no u-boot to build, and only the
        // generator whose hook the boot volume follows.
        let split = Overrides {
            layout: Some(Layout::Split),
            ..Default::default()
        };
        assert!(matches!(
            refused("", GPU_FIRMWARE, split),
            ConfigError::UnsupportedLayout { .. }
        ));
        let efi = Overrides {
            loader: Some(Loader::Efi),
            ..Default::default()
        };
        assert!(matches!(
            refused("", GPU_FIRMWARE, efi),
            ConfigError::LoaderWithoutChoice { .. }
        ));
        let uboot = Overrides {
            deliverable: Deliverable::Uboot,
            ..Default::default()
        };
        assert!(matches!(
            refused("", GPU_FIRMWARE, uboot),
            ConfigError::UbootOnlyWithoutBootloader { .. }
        ));
        let dracut = Overrides {
            initramfs_generator: Some(crate::distro::InitramfsGenerator::Dracut),
            ..Default::default()
        };
        assert!(matches!(
            refused("", GPU_FIRMWARE, dracut),
            ConfigError::InitramfsGeneratorUnsupported { .. }
        ));
        // A boot volume that is not a whole number of MiB.
        let dir = rpi_tree("", GPU_FIRMWARE, "");
        fs::write(
            dir.path().join("boot-methods/rpi-firmware.toml"),
            "description = \"bm\"\nsupported_socs = [\"bcm2835\"]\npartition_offset = \"4MiB\"\nboot_size = \"1000KiB\"\n",
        )
        .unwrap();
        let e = resolve_device(&ConfigRoot::new(dir.path()), "zero", &Overrides::default())
            .unwrap_err();
        assert_eq!(what(e), "boot_size");
    }

    /// A Linux-libre kernel needs a free-only archive to provision from, and a
    /// distribution that offers none cannot host it.
    #[test]
    fn a_libre_kernel_needs_a_distro_with_a_free_component_set() {
        let dir = Tree {
            libre: true,
            ..recipe_on("resolute")
        }
        .write();
        with_ubuntu(&dir);
        match resolve_recipe(&ConfigRoot::new(dir.path()), "rec", &Overrides::default()) {
            Err(ConfigError::LibreWithoutFreeComponents { distro, .. }) => {
                assert_eq!(distro, "ubuntu")
            }
            other => panic!("expected LibreWithoutFreeComponents, got {other:?}"),
        }
        // Debian's free subset is what a libre image resolves against and offers.
        let dir = Tree {
            libre: true,
            ..recipe_on("forky")
        }
        .write();
        let b = resolve_recipe(&ConfigRoot::new(dir.path()), "rec", &Overrides::default())
            .expect("a libre Debian image resolves");
        assert_eq!(image_of(&b).components, ["main"]);
    }

    /// A recipe may pick the other generator. The axis swaps the package rather than
    /// adding a second one, since the two conflict.
    #[test]
    fn a_recipe_picks_the_initramfs_generator() {
        let dir = Tree {
            recipe: Some(RecipeSpec {
                suite: Some("forky"),
                extra_toml: "initramfs_generator = \"dracut\"\n",
                ..Default::default()
            }),
            ..Default::default()
        }
        .write();
        let b = resolve_recipe(&ConfigRoot::new(dir.path()), "rec", &Overrides::default())
            .expect("the recipe resolves");
        let image = image_of(&b);
        assert_eq!(
            image.initramfs_generator,
            crate::distro::InitramfsGenerator::Dracut
        );
        assert!(image.rootfs_packages.contains(&"dracut".to_string()));
        assert!(!image
            .rootfs_packages
            .contains(&"initramfs-tools".to_string()));
    }

    /// A distro condition applies to every suite of its distribution, and one with a
    /// layer the tree does not have is a typo that would otherwise drop the package
    /// from every image without a word.
    #[test]
    fn a_distro_condition_applies_per_distribution_and_must_name_a_layer() {
        let tree = |suite| Tree {
            soc_packages: &[
                r#"{ name = "fw-debian", distros = ["debian"] }"#,
                r#"{ name = "fw-ubuntu", distros = ["ubuntu"] }"#,
            ],
            ..recipe_on(suite)
        };
        for (suite, wanted, absent) in [
            ("forky", "fw-debian", "fw-ubuntu"),
            ("trixie", "fw-debian", "fw-ubuntu"),
            ("resolute", "fw-ubuntu", "fw-debian"),
        ] {
            let dir = tree(suite).write();
            with_ubuntu(&dir);
            let b = resolve_recipe(&ConfigRoot::new(dir.path()), "rec", &Overrides::default())
                .expect("the recipe resolves");
            let packages = &image_of(&b).rootfs_packages;
            assert!(
                packages.contains(&wanted.to_string()),
                "{suite}: {packages:?}"
            );
            assert!(
                !packages.contains(&absent.to_string()),
                "{suite}: {packages:?}"
            );
        }

        let dir = Tree {
            soc_packages: &[r#"{ name = "fw", distros = ["ubuntoo"] }"#],
            ..recipe_on("forky")
        }
        .write();
        with_ubuntu(&dir);
        match resolve_recipe(&ConfigRoot::new(dir.path()), "rec", &Overrides::default()) {
            Err(ConfigError::UnknownPackageDistro { distro, known, .. }) => {
                assert_eq!(distro, "ubuntoo");
                assert_eq!(known, "debian, ubuntu");
            }
            other => panic!("expected UnknownPackageDistro, got {other:?}"),
        }
    }

    /// A boot method serves the SoCs its layer lists, whatever the device's own list says.
    #[test]
    fn a_boot_method_that_does_not_list_the_soc_is_refused() {
        let dir = Tree::default().write();
        let path = dir.path().join("boot-methods/rockchip-rkbin.toml");
        let layer = fs::read_to_string(&path).unwrap();
        fs::write(
            &path,
            layer.replace("[\"rk3588\"]", "[\"rk3576\", \"rk3566\"]"),
        )
        .unwrap();
        match resolve_device(&ConfigRoot::new(dir.path()), "dev", &Overrides::default()) {
            Err(ConfigError::BootMethodSocMismatch {
                boot_method,
                soc,
                supported,
                ..
            }) => {
                assert_eq!(boot_method, "rockchip-rkbin");
                assert_eq!(soc, "rk3588");
                assert_eq!(supported, "rk3576, rk3566");
            }
            other => panic!("expected BootMethodSocMismatch, got {other:?}"),
        }
    }

    /// The deb of one content pin is staged everywhere any declaration of it asks for.
    #[test]
    fn extra_debs_with_one_hash_go_to_every_target_either_names() {
        let hash = sha('a');
        let dir = Tree {
            features: vec![Feat {
                name: "f1",
                packages: &[],
                exclude: &[],
            }],
            ..Default::default()
        }
        .write();
        fs::write(
            dir.path().join("base.toml"),
            format!(
                "packages = []\nexclude = []\n\
                 extra_debs = [{{ path = \"vendor/a.deb\", sha256 = \"{hash}\" }}]\n"
            ),
        )
        .unwrap();
        fs::write(
            dir.path().join("features/f1.toml"),
            format!(
                "description = \"f\"\npackages = []\nrequires_soc = [\"rk3588\"]\n\
                 extra_debs = [{{ path = \"vendor/a.deb\", sha256 = \"{hash}\", \
                 targets = [\"ffmpeg\", \"image\"] }}]\n"
            ),
        )
        .unwrap();
        let ov = Overrides {
            features: Some(vec!["f1".into()]),
            ..Default::default()
        };
        let b = resolve_device(&ConfigRoot::new(dir.path()), "dev", &ov).unwrap();
        let debs = &image_of(&b).extra_debs;
        assert_eq!(debs.len(), 1);
        assert_eq!(
            debs[0].targets,
            [
                crate::model::ExtraDebTarget::Image,
                crate::model::ExtraDebTarget::Ffmpeg
            ]
        );
    }

    /// One `./configure` flag has one runtime library and one `-dev`, so two features
    /// that disagree on the pair cannot be composed.
    #[test]
    fn ffmpeg_libs_that_disagree_on_a_flags_links_are_refused() {
        let feat = |name| Feat {
            name,
            packages: &[],
            exclude: &[],
        };
        let dir = Tree {
            features: vec![feat("f1"), feat("f2")],
            ..Default::default()
        }
        .write();
        for (name, runtime) in [("f1", "libdavs2-16"), ("f2", "libdavs2-17")] {
            fs::write(
                dir.path().join(format!("features/{name}.toml")),
                format!(
                    "description = \"f\"\npackages = []\nrequires_soc = [\"rk3588\"]\n\
                     ffmpeg_libs = [{{ flag = \"--enable-libdavs2\", \
                     links = [\"{runtime}\", \"libdavs2-dev\"] }}]\n"
                ),
            )
            .unwrap();
        }
        let ov = Overrides {
            features: Some(vec!["f1".into(), "f2".into()]),
            ..Default::default()
        };
        match resolve_device(&ConfigRoot::new(dir.path()), "dev", &ov) {
            Err(ConfigError::ConflictingFfmpegLib { flag, feature }) => {
                assert_eq!(flag, "--enable-libdavs2");
                assert_eq!(feature, "f2");
            }
            other => panic!("expected ConflictingFfmpegLib, got {other:?}"),
        }
    }

    /// The `what` of the [`ConfigError::InvalidField`] that resolving `tree`'s device
    /// gives, or a panic with what it gave instead.
    fn invalid_field(tree: &TempDir) -> &'static str {
        match resolve_device(&ConfigRoot::new(tree.path()), "dev", &Overrides::default()) {
            Err(ConfigError::InvalidField { what, .. }) => what,
            other => panic!("expected InvalidField, got {other:?}"),
        }
    }

    /// Replace `from` with `to` in the file `rel` of a written tree.
    fn edit(tree: &TempDir, rel: &str, from: &str, to: &str) {
        let path = tree.path().join(rel);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains(from), "{rel} has no {from:?}");
        fs::write(path, text.replace(from, to)).unwrap();
    }

    /// A userspace tree's name is a directory the stage deletes and recreates.
    #[test]
    fn a_userspace_name_that_is_a_path_or_a_repeat_is_refused() {
        for bad in ["../../../evil", "/etc", "..", "", "a/b", "MPP", "librga"] {
            let dir = Tree::default().write();
            edit(
                &dir,
                "socs/rk3588.toml",
                "name = \"mpp\"",
                &format!("name = \"{bad}\""),
            );
            assert_eq!(invalid_field(&dir), "userspace name", "{bad:?}");
        }
    }

    /// The DTB names reach a file root sources, and both they and `dt_dir` are joined
    /// onto a tree.
    #[test]
    fn a_dtb_path_with_a_shell_or_traversal_character_is_refused() {
        for bad in [
            "rockchip/$(id).dtb",
            "rockchip/x\\\".dtb",
            "rockchip/`id`.dtb",
            "rockchip/x;id.dtb",
            "rockchip/x\\nid.dtb",
            "../../x.dtb",
            "/rockchip/x.dtb",
            "rockchip/x.dts",
        ] {
            let dir = Tree::default().write();
            edit(&dir, "devices/dev.toml", "rockchip/d.dtb", bad);
            assert_eq!(invalid_field(&dir), "kernel_dtb", "{bad:?}");

            // u-boot's name for it is held to the same rule under every loader.
            let dir = Tree::default().write();
            edit(
                &dir,
                "devices/dev.toml",
                "kernel_dtb = ",
                &format!("uboot_fdtfile = \"{bad}\"\nkernel_dtb = "),
            );
            assert_eq!(invalid_field(&dir), "uboot_fdtfile", "{bad:?}");
        }
        for bad in ["../rockchip", "/rockchip", ""] {
            let dir = Tree::default().write();
            edit(
                &dir,
                "socs/rk3588.toml",
                "dt_dir = \"rockchip\"",
                &format!("dt_dir = \"{bad}\""),
            );
            assert_eq!(invalid_field(&dir), "dt_dir", "{bad:?}");
        }
    }

    /// An rkbin blob is a file of the upstream directory, never a path out of it.
    #[test]
    fn an_rkbin_blob_that_is_a_path_is_refused() {
        for (key, file, what) in [
            ("tpl", "tpl.bin", "rkbin.tpl"),
            ("atf", "atf.elf", "rkbin.atf"),
        ] {
            let dir = Tree::default().write();
            edit(
                &dir,
                "devices/dev.toml",
                &format!("{key} = \"{file}\""),
                &format!("{key} = \"../{file}\""),
            );
            assert_eq!(invalid_field(&dir), what);
        }
        let dir = Tree::default().write();
        edit(
            &dir,
            "devices/dev.toml",
            "tpl = \"tpl.bin\"\n",
            "tpl = \"tpl.bin\"\nbl32 = \"/bl32.bin\"\n",
        );
        assert_eq!(invalid_field(&dir), "rkbin.bl32");
    }

    /// A selection the boot method has nothing to apply to is refused, from a recipe and
    /// from a flag alike.
    #[test]
    fn a_selection_the_boot_method_has_no_use_for_is_refused() {
        // u-boot's own axis under a method that builds no u-boot.
        let dir = rpi_tree("", GPU_FIRMWARE, "");
        let root = ConfigRoot::new(dir.path());
        let ov = Overrides {
            uboot_series: Some("some-series".into()),
            ..Default::default()
        };
        assert!(matches!(
            resolve_device(&root, "zero", &ov),
            Err(ConfigError::SelectionWithoutBootloader {
                what: "uboot_series",
                ..
            })
        ));
        fs::write(
            dir.path().join("recipes/pi.toml"),
            "device = \"zero\"\nfeatures = []\nuboot_series = \"some-series\"\n",
        )
        .unwrap();
        assert!(matches!(
            resolve_recipe(&root, "pi", &Overrides::default()),
            Err(ConfigError::SelectionWithoutBootloader {
                what: "uboot_series",
                ..
            })
        ));
        let dir = rpi_tree("", GPU_FIRMWARE, "default_uboot_series = \"some-series\"\n");
        assert!(matches!(
            resolve_device(&ConfigRoot::new(dir.path()), "zero", &Overrides::default()),
            Err(ConfigError::SelectionWithoutBootloader {
                what: "default_uboot_series",
                ..
            })
        ));

        // A board profile under a method that has none.
        let dir = Tree {
            recipe: Some(RecipeSpec {
                extra_toml: "board = \"speedy\"\n",
                ..Default::default()
            }),
            ..Default::default()
        }
        .write();
        match resolve_recipe(&ConfigRoot::new(dir.path()), "rec", &Overrides::default()) {
            Err(ConfigError::BoardWithoutProfiles {
                boot_method, board, ..
            }) => {
                assert_eq!(boot_method, "rockchip-rkbin");
                assert_eq!(board, "speedy");
            }
            other => panic!("expected BoardWithoutProfiles, got {other:?}"),
        }
    }

    /// A series that the kernel, the board and a feature all list is applied once, where
    /// it is first listed. With no series at all there is no patches repo either.
    #[test]
    fn a_patch_series_two_layers_name_is_applied_once() {
        let dir = Tree {
            kernel_extra: "patches_url = \"https://example.invalid/patches.git\"\n",
            device_extra: "device_patch_series = [\"board\", \"soc\"]\n",
            features: vec![Feat {
                name: "f1",
                packages: &[],
                exclude: &[],
            }],
            feature_extra: "patch_series = [\"board\", \"extra\"]\n",
            ..Default::default()
        }
        .write();
        edit(
            &dir,
            "kernels/k1.toml",
            "patch_series = []",
            "patch_series = [\"soc\"]",
        );
        let root = ConfigRoot::new(dir.path());
        let ov = Overrides {
            features: Some(vec!["f1".into()]),
            ..Default::default()
        };
        let b = resolve_device(&root, "dev", &ov).unwrap();
        let ResolvedKernel::Compiled(k) = &image_of(&b).kernel else {
            panic!("the fixture's kernel is compiled");
        };
        assert_eq!(k.patch_series, ["soc", "board", "extra"]);
        assert!(k.patches_url.is_some() && k.patches_ref.is_some());

        let dir = Tree {
            kernel_extra: "patches_url = \"https://example.invalid/patches.git\"\n",
            ..Default::default()
        }
        .write();
        let b = resolve_device(&ConfigRoot::new(dir.path()), "dev", &Overrides::default()).unwrap();
        let ResolvedKernel::Compiled(k) = &image_of(&b).kernel else {
            panic!("the fixture's kernel is compiled");
        };
        assert_eq!((&k.patches_url, &k.patches_ref), (&None, &None));
    }

    /// A caveat is published as one bullet of the support matrix, so a line break in one
    /// is refused in every layer that has caveats.
    #[test]
    fn a_caveat_of_more_than_one_line_is_refused_in_every_layer() {
        const CAVEAT: &str = "caveats = [\"one line\\n## Support\"]\n";
        let refused = |tree: Tree| {
            let dir = tree.write();
            let ov = Overrides {
                features: Some(vec!["f1".into()]),
                ..Default::default()
            };
            let e = resolve_device(&ConfigRoot::new(dir.path()), "dev", &ov)
                .expect_err("a two-line caveat")
                .to_string();
            assert!(e.contains("line break"), "{e}");
        };
        let base = || Tree {
            features: vec![Feat {
                name: "f1",
                packages: &[],
                exclude: &[],
            }],
            ..Default::default()
        };
        refused(Tree {
            device_extra: CAVEAT,
            ..base()
        });
        refused(Tree {
            feature_extra: CAVEAT,
            ..base()
        });
        // The SoC's is a key of the top-level table, so it goes ahead of the tables the
        // fixture ends the file with.
        let dir = base().write();
        edit(
            &dir,
            "socs/rk3588.toml",
            "dt_dir = \"rockchip\"\n",
            &format!("dt_dir = \"rockchip\"\n{CAVEAT}"),
        );
        let e = resolve_device(&ConfigRoot::new(dir.path()), "dev", &Overrides::default())
            .expect_err("a two-line caveat")
            .to_string();
        assert!(e.contains("line break"), "{e}");
    }

    /// Artifact names flatten a reference's `/`, so two recipes that flatten alike are
    /// refused rather than left to publish over each other.
    #[test]
    fn two_recipes_with_one_artifact_name_are_refused() {
        let dir = Tree::default().write();
        let recipe = "device = \"dev\"\nfeatures = []\n";
        for rel in ["a/b-c", "a-b/c", "a/other"] {
            let path = dir.path().join(format!("recipes/{rel}.toml"));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, recipe).unwrap();
        }
        let root = ConfigRoot::new(dir.path());
        for (one, two) in [("a/b-c", "a-b/c"), ("a-b/c", "a/b-c")] {
            match resolve_recipe(&root, one, &Overrides::default()) {
                Err(ConfigError::ArtifactNameCollision {
                    recipe,
                    other,
                    stem,
                }) => assert_eq!((&*recipe, &*other, &*stem), (one, two, "a-b-c")),
                other => panic!("expected ArtifactNameCollision, got {other:?}"),
            }
        }
        resolve_recipe(&root, "a/other", &Overrides::default()).unwrap();
    }
}
