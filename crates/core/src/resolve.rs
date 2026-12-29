//! Axis resolution: a device (+ optional recipe + CLI overrides) collapses to a
//! fully-validated [`ResolvedBuild`]. Deterministic, no I/O beyond reading the
//! config layers through [`ConfigRoot`].

mod packages;

pub use packages::{unreachable_suites, UnreachableSuite};

use crate::distro::InitramfsGenerator;
use crate::error::ConfigError;
use crate::expect::{ExpectScope, ExpectationGroup};
use crate::loader::ConfigRoot;
use crate::model::*;
use crate::names;
use packages::PackageLayer;

/// Resolve a device directly (device defaults, then `overrides`).
pub fn resolve_device(
    root: &ConfigRoot,
    device_name: &str,
    overrides: &Overrides,
) -> Result<ResolvedBuild, ConfigError> {
    resolve_layers(root, device_name, overrides).map(|(build, _)| build)
}

/// [`resolve_device`], with the package layers the image's package set was merged from:
/// none for a u-boot-only build, which has no rootfs.
///
/// The hardware half is resolved and checked first on both paths, so a mistake in
/// `devices/<name>.toml` is an error on whichever recipe of the board finds it first.
fn resolve_layers(
    root: &ConfigRoot,
    device_name: &str,
    overrides: &Overrides,
) -> Result<(ResolvedBuild, Vec<PackageLayer>), ConfigError> {
    let hw = load_hardware(root, device_name, overrides)?;
    let board = resolve_board(root, &hw, overrides)?;
    let caveats = hardware_caveats(&hw.soc.caveats, &hw.device.caveats);
    let resolved = match overrides.deliverable {
        Deliverable::Image => resolve_image(root, &hw, &board, caveats, overrides)?,
        Deliverable::Uboot => {
            // Refused rather than dropped: this path loads no feature and parses no
            // image size, so a misspelt `--feature` would otherwise be accepted.
            reject_rootfs_overrides(device_name, overrides)?;
            // No image suite, but this deliverable still produces a `.deb`, and the root
            // that archives it is provisioned for some suite. The board's default is the
            // one its image builds use, so they share a packaging root.
            // `supported_suites` is not consulted: it constrains what this board is
            // *imaged* for, and nothing here is imaged.
            ResolvedDeliverable {
                archive: resolve_archive(root, &hw.device.default_suite, hw.soc.arch)?,
                packaging_suite: hw.device.default_suite.clone(),
                caveats,
                image: None,
                packages: Vec::new(),
            }
        }
    };
    let suite = resolved.packaging_suite;
    let build = ResolvedBuild {
        device: device_name.to_string(),
        device_lineage: hw.lineage,
        description: hw.device.description,
        arch: hw.soc.arch,
        soc: hw.device.soc,
        boot_method: hw.bm.method(),
        distro: resolved
            .archive
            .layer
            .resolve(&resolved.archive.name, &suite),
        host_distro: (resolved.archive.host_layer).resolve(&resolved.archive.host_name, &suite),
        packaging_suite: suite,
        layout: board.layout,
        boot: board.boot,
        kernel_dtb: hw.device.kernel_dtb,
        device_dts: hw.device.device_dts,
        kernel_cmdline: board.kernel_cmdline,
        dt_dir: hw.soc.dt_dir,
        kernel_arch: hw.arch.kernel_arch,
        cross_compile: hw.arch.cross_compile,
        kbuild_image: hw.arch.kbuild_image,
        caveats: resolved.caveats,
        image: resolved.image,
    };
    Ok((build, resolved.packages))
}

/// The hardware layers of a build, loaded, with a boot method that the device lists and
/// the SoC can boot by.
struct Hardware<'a> {
    /// The device's file stem, for every error.
    device_name: &'a str,
    /// The device layers the device extends, nearest first.
    lineage: Vec<String>,
    device: DeviceLayer,
    soc: SocLayer,
    arch: ArchLayer,
    bm: BootMethodLayer,
}

/// Load the device, its SoC and architecture, and the boot method `overrides` selects or
/// the device defaults to.
fn load_hardware<'a>(
    root: &ConfigRoot,
    device_name: &'a str,
    overrides: &Overrides,
) -> Result<Hardware<'a>, ConfigError> {
    let (device, lineage) = root.device_with_lineage(device_name)?;
    let soc = root.soc(device.soc)?;
    let arch = root.arch(soc.arch)?;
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
    // A u-boot-only deliverable only exists where the boot method builds a u-boot;
    // boot2deb does not emit a depthcharge board's firmware.
    if overrides.deliverable == Deliverable::Uboot && boot_method != BootMethod::RockchipRkbin {
        return Err(ConfigError::UbootOnlyWithoutBootloader {
            device: device_name.to_string(),
            boot_method: boot_method.to_string(),
        });
    }
    Ok(Hardware {
        device_name,
        lineage,
        device,
        soc,
        arch,
        bm,
    })
}

/// What the hardware layers resolve to on their own, whatever the build produces.
struct Board {
    layout: Layout,
    boot: ResolvedBoot,
    kernel_cmdline: String,
    initramfs_modules: Vec<String>,
    kmods: Vec<ResolvedKmod>,
    /// The kmods' selftest expectations, one group per kmod in the device's order.
    kmod_expectations: Vec<ExpectationGroup>,
}

/// Check the hardware layers' own values and resolve the boot method.
///
/// Every check here runs for a u-boot-only build too, including the ones only an image
/// reads. A device file that cannot produce a valid image is worth failing on whichever
/// recipe finds it first.
fn resolve_board(
    root: &ConfigRoot,
    hw: &Hardware,
    overrides: &Overrides,
) -> Result<Board, ConfigError> {
    let (device, soc, device_name) = (&hw.device, &hw.soc, hw.device_name);
    // Both DTB names and the device-tree directory become paths, and the names become
    // values in the shell-sourced board.conf as well.
    validate_dtb_path("kernel_dtb", &device.kernel_dtb)?;
    if let Some(fdtfile) = &device.uboot_fdtfile {
        validate_dtb_path("uboot_fdtfile", fdtfile)?;
    }
    check_value("dt_dir", &soc.dt_dir, names::plain_relative)?;
    validate_media_sources(soc)?;
    // A board having its own device tree must actually build the DTB it boots. A typo in
    // the file name is otherwise a kernel that builds and then finds no DTB at boot.
    validate_device_dts(&device.device_dts, &device.kernel_dtb, device_name)?;
    // Out-of-tree modules: each name loads its own `kmods/` layer and is shape-checked
    // before any build work. That a distro kernel compiles none is checked in
    // `resolve_kernel`, where the kernel choice is known.
    let (kmods, kmod_expectations) = resolve_kmods(root, &device.device_kmods, device_name)?;
    let kernel_cmdline = validate_kernel_cmdline(device.kernel_cmdline.as_deref())?;
    validate_hostname(&device.hostname)?;
    let initramfs_modules = resolve_initramfs_modules(&soc.initramfs, &device.initramfs)?;
    let layout = overrides.layout.unwrap_or(device.default_layout);
    let boot = resolve_boot(
        &hw.bm,
        device,
        soc,
        &BootPoint {
            device_name,
            layout,
            board: overrides.board.as_deref(),
            kernel_cmdline: &kernel_cmdline,
            uboot_series: overrides.uboot_series.as_deref(),
            bl31: overrides.bl31,
        },
    )?;
    Ok(Board {
        layout,
        boot,
        kernel_cmdline,
        initramfs_modules,
        kmods,
        kmod_expectations,
    })
}

/// What the two deliverables resolve differently.
struct ResolvedDeliverable {
    archive: SuiteArchive,
    /// The suite whose root archives the build's `.deb`s.
    packaging_suite: String,
    caveats: Vec<Caveat>,
    /// `None` for a u-boot-only build: it has no kernel, no rootfs and no image, so the
    /// axis is absent rather than filled with values nothing reads.
    image: Option<ResolvedImage>,
    packages: Vec<PackageLayer>,
}

/// The distro layer that serves a suite, and the one that provisions the build's
/// host-architecture roots, each with its stem.
struct SuiteArchive {
    name: String,
    layer: crate::distro::DistroLayer,
    host_name: String,
    host_layer: crate::distro::DistroLayer,
}

/// The [`SuiteArchive`] of `suite` for `arch` boards.
///
/// The lookup checks the suite's shape first. A leading-`-` suite therefore never
/// reaches the archive tools as a positional, and a malformed one is reported as
/// malformed rather than as absent from a list it could never be in.
fn resolve_archive(
    root: &ConfigRoot,
    suite: &str,
    arch: Arch,
) -> Result<SuiteArchive, ConfigError> {
    let (name, layer) = root.distro_for_suite(suite, arch)?;
    let (host_name, host_layer) = root.host_distro_for(&name, &layer, suite)?;
    Ok(SuiteArchive {
        name,
        layer,
        host_name,
        host_layer,
    })
}

/// Resolve the image half of a build: the features, the kernel, the suite, the loader,
/// and everything the rootfs is made of.
fn resolve_image(
    root: &ConfigRoot,
    hw: &Hardware,
    board: &Board,
    caveats: Vec<Caveat>,
    overrides: &Overrides,
) -> Result<ResolvedDeliverable, ConfigError> {
    let (device, soc, bm, device_name) = (&hw.device, &hw.soc, &hw.bm, hw.device_name);
    // Features come before the kernel, because they feed it: a capability whose driver is
    // out-of-tree contributes the patch series and kconfig fragment that build it.
    let selected = overrides.features.clone().unwrap_or_default();
    let features = load_features(root, hw, &selected)?;
    let KernelChoice {
        id: kernel_id,
        expect: kernel_expect,
        kernel,
    } = choose_kernel(root, hw, overrides.kernel.as_deref(), &features)?;

    let suite = overrides
        .suite
        .clone()
        .unwrap_or_else(|| device.default_suite.clone());
    let archive = resolve_archive(root, &suite, soc.arch)?;
    check_suite_supported(device_name, &device.supported_suites, &suite)?;
    let distro = &archive.layer;

    let (userspace, ffmpeg) = resolve_media_stack(hw, &features)?;
    // No gate is needed beside this flag: the feature that sets it declares
    // `requires_capability = ["ffmpeg"]`, so a selection asking for the nonfree flavor
    // without a provider has already failed the capability check.
    let ffmpeg_nonfree = crate::feature::first_enabling_ffmpeg_nonfree(&features).is_some();
    let apt_sources = merge_apt_sources(&features)?;

    let loader = resolve_loader(
        root,
        bm,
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

    let base = root.base()?;
    let libre = kernel.libre();
    // The components the image resolves against and offers on the board. A libre kernel
    // narrows them to the distro's free subset, and a distro with none cannot host one:
    // its archive would offer exactly the firmware the image promises not to contain.
    let components = distro
        .image_components(libre)
        .ok_or_else(|| ConfigError::LibreWithoutFreeComponents {
            kernel: kernel_id.clone(),
            distro: archive.name.clone(),
        })?
        .to_vec();
    let initramfs_generator =
        resolve_initramfs_generator(hw, distro, overrides.initramfs_generator)?;
    let apps = merge_apps(&features, soc.arch)?;

    let packages = packages::layers(&packages::Sources {
        base: &base,
        distro: (&archive.name, distro),
        initramfs_generator,
        hw,
        loader: loader.as_ref(),
        kernel: &kernel,
        features: &features,
        apps: &apps,
    });
    // A `distros` condition naming a layer the tree does not have would never apply.
    // The scan reads only the directory listing, which decides whether this build
    // resolves and never what it builds, so it is not recorded as an input.
    let known_distros = root.unprobed(|| root.list("distros"))?;
    let (rootfs_packages, rootfs_exclude) = packages::merge(
        &packages,
        &packages::Target {
            distro: &archive.name,
            suite: &suite,
            known_distros: &known_distros,
        },
    )?;

    let extra_debs = merge_extra_debs(&base, soc, bm, device, &features)?;
    let ffmpeg_libs = merge_ffmpeg_libs(&features)?;
    let image_size = resolve_image_size(device, overrides)?;
    // Validated here so a bad zone or a locale with no codeset is an error at resolution,
    // not a dangling /etc/localtime or an ungenerated LANG found on the booted board.
    let (locale, locales_generate, timezone, keymap) = resolve_l10n(&base, device, overrides)?;
    let ntp_servers = resolve_ntp_servers(&base, overrides)?;
    // Who can log in to the finished image and what reaching root costs them. Validated
    // here for the same reason: a key `sshd` will skip is invisible on a booted board.
    let account = resolve_account(&base, soc, bm, device, overrides)?;

    let expectations = declared_expectations(
        hw,
        loader.as_ref().map(|(loader, layer)| (loader, layer)),
        (kernel_id, kernel_expect),
        &features,
        &board.kmod_expectations,
    );

    let image = ResolvedImage {
        kernel,
        suite: suite.clone(),
        features: selected,
        libre,
        components,
        user: distro.default_user.clone(),
        initramfs_generator,
        time_client: distro.time_client,
        loader: loader.map(|(resolved, _)| resolved),
        image_size,
        hostname: device.hostname.clone(),
        // Filled in by `resolve_recipe`: a direct device build has no recipe and so
        // declares no volumes.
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
        initramfs_modules: board.initramfs_modules.clone(),
        device_kmods: board.kmods.clone(),
        userspace,
        ffmpeg,
        ffmpeg_nonfree,
        apt_sources,
        extra_debs,
        ffmpeg_libs,
        apps,
        expectations,
        // A recipe field; `resolve_recipe` sets it, and a direct device build (no recipe)
        // ships the unit disabled.
        selftest_on_boot: false,
    };
    Ok(ResolvedDeliverable {
        archive,
        // The image's own suite archives the image's own `.deb`s: one `dpkg` for the
        // whole build, so a `--suite sid` image does not contain a u-boot deb that
        // forky's `dpkg` produced.
        packaging_suite: suite,
        caveats: feature_caveats(caveats, &features),
        image: Some(image),
        packages,
    })
}

/// Load the selected features and check the selection: each is named once, exists,
/// supports the SoC and architecture, conflicts with no other, and has every capability
/// it requires provided.
fn load_features(
    root: &ConfigRoot,
    hw: &Hardware,
    selected: &[String],
) -> Result<Vec<(String, crate::Feature)>, ConfigError> {
    let mut features: Vec<(String, crate::Feature)> = Vec::with_capacity(selected.len());
    for name in selected {
        // Selected twice, its overlay and packages would apply twice.
        if features.iter().any(|(loaded, _)| loaded == name) {
            return Err(ConfigError::DuplicateFeature {
                feature: name.clone(),
            });
        }
        let feature = root.feature(name)?;
        feature.ensure_supports_soc(name, hw.device.soc)?;
        feature.ensure_supports_arch(name, hw.soc.arch)?;
        features.push((name.clone(), feature));
    }
    crate::feature::ensure_no_conflicts(&features)?;
    // The scan for providers makes the error name what would fix the composition. It
    // reads nothing the build consumes, so it is not recorded as an input: a capability
    // another feature provides cannot change this build, only whether it resolves.
    crate::feature::ensure_capabilities_satisfied(&features, || {
        root.unprobed(|| {
            // A manifest that does not parse is not this check's business to report:
            // selecting it fails with its own error.
            let names = root.list("features").unwrap_or_default();
            let known = names.into_iter().filter_map(|name| {
                let provides = root.feature(&name).ok()?.provides;
                (!provides.is_empty()).then_some((name, provides))
            });
            known.collect()
        })
    })?;
    Ok(features)
}

/// A build's kernel, with what its definition states about it.
struct KernelChoice {
    id: String,
    /// The definition's `[[expect]]` checks.
    expect: Vec<crate::expect::Expectation>,
    kernel: ResolvedKernel,
}

/// Resolve the kernel axis: `selected` or the device's default, checked against the
/// device's list and the kernel's supported SoCs.
fn choose_kernel(
    root: &ConfigRoot,
    hw: &Hardware,
    selected: Option<&str>,
    features: &[(String, crate::Feature)],
) -> Result<KernelChoice, ConfigError> {
    let device = &hw.device;
    let id = selected.unwrap_or(&device.default_kernel).to_string();
    if !device.supported_kernels.contains(&id) {
        return Err(ConfigError::UnknownKernelForDevice {
            device: hw.device_name.to_string(),
            kernel: id,
            supported: device.supported_kernels.join(", "),
        });
    }
    let kdef = root.kernel(&id)?;
    if !kdef.supported_socs().contains(&device.soc) {
        return Err(ConfigError::SocMismatch {
            kernel: id,
            soc: device.soc.to_string(),
            supported: join(kdef.supported_socs()),
        });
    }
    Ok(KernelChoice {
        expect: kdef.expect().to_vec(),
        kernel: resolve_kernel(kdef, id.clone(), device, hw.device_name, features)?,
        id,
    })
}

/// The media-accel source trees this build compiles: the SoC's `[[userspace]]` and
/// `[ffmpeg]` where a selected feature builds the stack, else none, and the stages that
/// compile them are skipped.
///
/// A feature that builds the stack needs the SoC to supply both, with at least one
/// userspace tree built unasked, so the userspace stage always has a package to publish.
fn resolve_media_stack(
    hw: &Hardware,
    features: &[(String, crate::Feature)],
) -> Result<(Vec<UserspaceTree>, Option<FfmpegSources>), ConfigError> {
    let Some(feature) = crate::feature::first_requiring_media_accel(features) else {
        return Ok((Vec::new(), None));
    };
    let soc = &hw.soc;
    if soc.userspace.iter().all(|t| t.optional) || soc.ffmpeg.is_none() {
        return Err(ConfigError::FeatureRequiresMediaAccel {
            feature: feature.to_string(),
            soc: hw.device.soc.to_string(),
        });
    }
    // Every tree publishes the packages it lists, and the userspace stage collects
    // exactly those.
    if let Some(tree) = soc.userspace.iter().find(|t| t.debs.is_empty()) {
        return Err(ConfigError::InvalidField {
            what: "userspace tree",
            value: tree.name.clone(),
            why: "its `debs` names no package, so the userspace stage would compile it \
                  into nothing the image installs",
        });
    }
    Ok((soc.userspace.clone(), soc.ffmpeg.clone()))
}

/// The initramfs generator: the recipe's pick, else the distro's default.
///
/// Two boot methods work with initramfs-tools alone. A depthcharge board's initramfs
/// settings are written for it, and the rpi-firmware kernel hook copies the initrd from
/// its post-update hook. Another generator would build an initrd that lacks those
/// settings, or one the board never sees.
fn resolve_initramfs_generator(
    hw: &Hardware,
    distro: &crate::distro::DistroLayer,
    selected: Option<InitramfsGenerator>,
) -> Result<InitramfsGenerator, ConfigError> {
    let generator = selected.unwrap_or(distro.initramfs_generator);
    let boot_method = hw.bm.method();
    if matches!(
        boot_method,
        BootMethod::Depthcharge | BootMethod::RpiFirmware
    ) && generator != InitramfsGenerator::InitramfsTools
    {
        return Err(ConfigError::InitramfsGeneratorUnsupported {
            device: hw.device_name.to_string(),
            boot_method: boot_method.to_string(),
            generator: generator.to_string(),
        });
    }
    Ok(generator)
}

/// The authored image size, checked: a typo (`"2GB!"`) fails here, not in the image stage
/// after the whole pipeline has run.
///
/// The resolved build keeps the authored string, and the image node parses it into its
/// geometry. A zero-size image is not buildable. A *fitted* one has no size yet to be
/// zero, since the rootfs decides it several stages later.
fn resolve_image_size(device: &DeviceLayer, overrides: &Overrides) -> Result<String, ConfigError> {
    let size = overrides.image_size.as_ref().unwrap_or(&device.image_size);
    if crate::size::parse_image_size(size)? == crate::size::ImageSize::Fixed(0) {
        return Err(ConfigError::InvalidSize {
            value: size.clone(),
        });
    }
    Ok(size.clone())
}

/// Every layer's `[[expect]]` checks, one [`ExpectationGroup`] per **declaring** layer:
/// SoC, boot method, loader, device, kernel, features in selection order, then each kmod
/// in the device's order.
///
/// Groups are per layer, not flattened, because the layer is both the unit of authorship
/// and the unit a failure has to name: the rootfs stage writes each group as its own
/// `/etc/boot2deb/selftest.d/<scope>-<name>.checks` file, so a check that fails on the
/// board shows the layer whose contract it is.
///
/// A layer that declares nothing has no group. An empty file would say "this layer
/// expects nothing" where the absence of a file says it more clearly.
fn declared_expectations(
    hw: &Hardware,
    loader: Option<(&ResolvedLoader, &LoaderLayer)>,
    (kernel_id, kernel_expect): (String, Vec<crate::expect::Expectation>),
    features: &[(String, crate::Feature)],
    kmods: &[ExpectationGroup],
) -> Vec<ExpectationGroup> {
    let group = |scope, name: String, expect: &[crate::expect::Expectation]| ExpectationGroup {
        scope,
        name,
        expect: expect.to_vec(),
    };
    let mut groups = vec![
        group(ExpectScope::Soc, hw.device.soc.to_string(), &hw.soc.expect),
        group(
            ExpectScope::BootMethod,
            hw.bm.method().to_string(),
            hw.bm.expect(),
        ),
    ];
    groups.extend(loader.map(|(resolved, layer)| {
        group(
            ExpectScope::Loader,
            resolved.loader().to_string(),
            layer.expect(),
        )
    }));
    groups.push(group(
        ExpectScope::Device,
        hw.device_name.to_string(),
        &hw.device.expect,
    ));
    groups.push(group(ExpectScope::Kernel, kernel_id, &kernel_expect));
    groups.extend(
        features
            .iter()
            .map(|(name, feat)| group(ExpectScope::Feature, name.clone(), &feat.expect)),
    );
    groups.extend(kmods.iter().cloned());
    groups.retain(|g| !g.expect.is_empty());
    groups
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
    check_value(what, dtb, |dtb| {
        names::plain_relative(dtb)?;
        if !dtb.ends_with(".dtb") {
            return Err("must be a DT-output-dir-relative path ending in .dtb");
        }
        if !dtb
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '-' | '_' | '+' | ','))
        {
            return Err("may hold letters, digits and `/ . - _ + ,` only");
        }
        Ok(())
    })
}

/// Check a config value by a predicate of [`names`] or one made from them, and report a
/// failure as the axis `what`.
fn check_value(
    what: &'static str,
    value: &str,
    rule: impl Fn(&str) -> Result<(), &'static str>,
) -> Result<(), ConfigError> {
    rule(value).map_err(|why| ConfigError::InvalidField {
        what,
        value: value.to_string(),
        why,
    })
}

/// Check that the build could fetch a `{ git, ref }` source, and report a failure as the
/// axis `what`.
fn check_source(what: &'static str, git: &str, git_ref: &str) -> Result<(), ConfigError> {
    names::check_git_source(git, git_ref).map_err(|why| ConfigError::InvalidField {
        what,
        value: format!("{git} @ {git_ref}"),
        why,
    })
}

/// The `patches` repository a patch series comes from, with the ref defaulted, checked as a
/// source the build could fetch. `what` is the axis in the error.
fn patches_source(
    what: &'static str,
    url: String,
    git_ref: Option<String>,
) -> Result<(String, String), ConfigError> {
    let git_ref = git_ref.unwrap_or_else(|| crate::model::DEFAULT_PATCHES_REF.to_string());
    check_source(what, &url, &git_ref)?;
    Ok((url, git_ref))
}

/// Validate the sources a SoC's media-accel stack is built from: the userspace trees and
/// the FFmpeg pair.
///
/// Each tree's name is a [`stage_name`](names::stage_name), and no two are the same. A name
/// is a directory under the work directory that the stage deletes and recreates, a cache
/// node and a lock key, so a path in one would let the stage delete a directory it does not
/// own.
fn validate_media_sources(soc: &SocLayer) -> Result<(), ConfigError> {
    for (i, tree) in soc.userspace.iter().enumerate() {
        check_value("userspace name", &tree.name, |name| {
            names::stage_name(name)?;
            if soc.userspace[..i].iter().any(|t| t.name == name) {
                return Err("is declared twice");
            }
            Ok(())
        })?;
        check_source("userspace source", &tree.git, &tree.git_ref)?;
    }
    if let Some(ffmpeg) = &soc.ffmpeg {
        check_source("ffmpeg.base source", &ffmpeg.base.git, &ffmpeg.base.git_ref)?;
        if let Some(graft) = &ffmpeg.rockchip {
            check_source("ffmpeg.rockchip source", &graft.git, &graft.git_ref)?;
        }
    }
    Ok(())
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
    if let (Some(board), false) = (point.board, bm.method() == BootMethod::Depthcharge) {
        return Err(ConfigError::BoardWithoutProfiles {
            device: point.device_name.to_string(),
            boot_method: bm.method().to_string(),
            board: board.to_string(),
        });
    }
    match bm {
        BootMethodLayer::RockchipRkbin(l) => Ok(ResolvedBoot::RockchipRkbin(Box::new(
            resolve_rkbin_boot(l, device, soc, point)?,
        ))),
        BootMethodLayer::Depthcharge(l) => Ok(ResolvedBoot::Depthcharge(resolve_depthcharge_boot(
            l, device, point,
        )?)),
        BootMethodLayer::RpiFirmware(l) => Ok(ResolvedBoot::RpiFirmware(resolve_rpi_boot(
            l, device, soc, point,
        )?)),
    }
}

/// Resolve a `rockchip-rkbin` boot: the u-boot to compile with its patch series, the
/// firmware packed into it, and where the bootloader goes on the medium.
fn resolve_rkbin_boot(
    l: &RockchipRkbinLayer,
    device: &DeviceLayer,
    soc: &SocLayer,
    point: &BootPoint,
) -> Result<ResolvedRkbinBoot, ConfigError> {
    let device_name = point.device_name;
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
        point.bl31,
    )?;
    for s in [
        &l.idbloader_offset,
        &l.uboot_itb_offset,
        &l.partition_offset,
    ] {
        crate::size::parse_size(s)?;
    }
    check_source("uboot_source", &l.uboot_source, &l.uboot_ref)?;
    let (uboot_series, uboot_patches_url, uboot_patches_ref) =
        resolve_uboot_series(l, device, device_name, point.uboot_series)?;
    Ok(ResolvedRkbinBoot {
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
    })
}

/// Resolve a `depthcharge` boot: the board profile, the kernel partitions, and the
/// cmdline that is signed into the payload.
fn resolve_depthcharge_boot(
    l: &DepthchargeLayer,
    device: &DeviceLayer,
    point: &BootPoint,
) -> Result<ResolvedDepthchargeBoot, ConfigError> {
    let &BootPoint {
        device_name,
        kernel_cmdline,
        ..
    } = point;
    // A depthcharge board's firmware is its own coreboot, so there is no BL31
    // and no u-boot series to choose. A selection is a mistake worth naming, not
    // a no-op to absorb.
    reject_uboot_selections(device, BootMethod::Depthcharge, point)?;
    // `split` exists to put the bootloader on a *different* medium from the
    // rootfs. boot2deb builds no bootloader for depthcharge, and the firmware finds
    // the kernel partition by scanning the GPT of the same disk it will root
    // from — so there is nothing to split off.
    if point.layout == Layout::Split {
        return Err(ConfigError::UnsupportedLayout {
            boot_method: BootMethod::Depthcharge.as_str(),
            layout: point.layout.to_string(),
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
    let board = point.board.unwrap_or(&dc.board).to_string();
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
    let flags =
        cros_kpart::SlotAttributes::new(l.kpart_priority, l.kpart_tries, l.kpart_successful)?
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
    Ok(ResolvedDepthchargeBoot {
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
    })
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
    let (url, patches_ref) = patches_source("u-boot patches source", url, l.patches_ref.clone())?;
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
            if let KernelSource::Git { git, git_ref } = &k.source {
                check_source("kernel source", git, git_ref)?;
            }
            // Paired with the series so the three are present together — nothing
            // downstream has to consider a source without a series.
            let (patches_url, patches_ref) = k
                .patches_url
                .filter(|_| !patch_series.is_empty())
                .map(|url| patches_source("kernel patches source", url, k.patches_ref))
                .transpose()?
                .unzip();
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
///  - **Shape**: every entry is a [plain relative path](names::plain_relative) to a
///    `.dts` or `.dtsi`.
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
        names::plain_relative(entry).map_err(|why| invalid(entry, why))?;
        if !matches!(
            std::path::Path::new(entry)
                .extension()
                .and_then(|e| e.to_str()),
            Some("dts" | "dtsi")
        ) {
            return Err(invalid(entry, "is not a .dts or .dtsi"));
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
///  - **name**: a package name — it becomes `<name>-modules-<kver>` and the
///    `kmod:<name>` build/cache node.
///  - **git / ref**: a source git can fetch (the exact commit is pinned in the lock).
///  - **subdir / patch_dir**: a plain relative path in the repo, or `.` for its root (the
///    subdir feeds `make M=`).
///  - **repo_patches**: bare filenames under `patch_dir` (joined as `patch_dir/<file>`).
///  - **local_patches**: bare filenames under `kmods/<name>/patches/` (read along the
///    overlay search path like a fragment).
///  - **make_args**: a bare `KEY=VALUE` — no leading `-`, whitespace, or shell
///    metacharacters. The entry becomes one `make` argv word, and make reads a leading
///    `-` as an option (`-C`, `-f` would redirect the build at another tree).
///  - **modules**: bare `.ko` basenames.
fn validate_kmod(k: &KmodLayer, name: &str) -> Result<(), ConfigError> {
    let invalid = |why: String| ConfigError::InvalidKmod {
        kmod: name.to_string(),
        why,
    };
    // A directory of the fetched repo, whose root is `.`: many drivers are built there.
    let repo_dir = |dir: &str| match dir {
        "." => Ok(()),
        dir => names::plain_relative(dir),
    };
    let field = |field: &str, value: &str, rule: Result<(), &'static str>| {
        rule.map_err(|why| invalid(format!("{field} {value:?} {why}")))
    };
    field("the name", name, names::package_name(name))?;
    names::check_git_source(&k.git, &k.git_ref).map_err(|why| invalid(format!("it {why}")))?;
    field("subdir", &k.subdir, repo_dir(&k.subdir))?;
    field("patch_dir", &k.patch_dir, repo_dir(&k.patch_dir))?;
    // A local patch is looked up at `kmods/<name>/patches/<p>`, and a repo patch under
    // `patch_dir`, so a separator would reach outside the directory the list is of.
    for (list, entries) in [
        ("repo_patches", &k.repo_patches),
        ("local_patches", &k.local_patches),
        ("modules", &k.modules),
    ] {
        for entry in entries {
            field(list, entry, names::bare_file_name(entry))?;
        }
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
            return Err(invalid(format!(
                "make_args {a:?} is not a bare KEY=VALUE (no leading '-', whitespace, or \
                 shell metacharacters)"
            )));
        }
    }
    if let Some(fw) = &k.firmware {
        // The source is under the fetched repo, and the install path under the deb.
        field("firmware.subdir", &fw.subdir, repo_dir(&fw.subdir))?;
        let install = names::plain_relative(&fw.install);
        field("firmware.install", &fw.install, install)?;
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
            check_value("rkbin.tpl", &tpl, names::bare_token)?;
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
        check_value("rkbin.bl32", bl32, names::bare_token)?;
    }
    Ok(Rkbin {
        tpl,
        bl32,
        upstream,
    })
}

/// Refuse a blob repository the build could not fetch from: a source git can fetch, and a
/// `dir` that is a plain path from the repository root. `table` is the TOML table in the
/// error.
fn validate_blob_upstream(
    upstream: &BlobUpstream,
    table: &'static str,
    device_name: &str,
) -> Result<(), ConfigError> {
    let bad = |why: String| ConfigError::BadBlobUpstream {
        device: device_name.to_string(),
        table,
        why,
    };
    names::check_git_source(&upstream.git, &upstream.git_ref)
        .map_err(|why| bad(format!("it {why}")))?;
    names::plain_relative(&upstream.dir)
        .map_err(|why| bad(format!("its dir {:?} {why}", upstream.dir)))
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
        check_value("gpu_firmware.files", file, |file| {
            names::bare_token(file)?;
            if gpu.files[..i].iter().any(|f| f == file) {
                return Err("is listed twice");
            }
            Ok(())
        })?;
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
/// - `tfa` requires the SoC's `[tfa]`, with a source git can fetch and a bare
///   `[a-z0-9_]` `plat`, a [`ConfigError::BadTfaSource`] otherwise.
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
            check_value("rkbin.atf", &file, names::bare_token)?;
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
            names::check_git_source(&src.git, &src.git_ref)
                .map_err(|why| bad(&format!("its SoC layer's [tfa] {why}")))?;
            let plat_ok = !src.plat.is_empty()
                && src
                    .plat
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
            if !plat_ok {
                return Err(bad("[tfa].plat must be a TF-A platform name of [a-z0-9_]"));
            }
            // Each step a bare token: the entries are words of a `git submodule` command.
            if !src
                .submodules
                .iter()
                .all(|p| p.split('/').all(|step| names::bare_token(step).is_ok()))
            {
                return Err(bad(
                    "each [tfa].submodules entry must be a relative path in the tree, of \
                     steps in [A-Za-z0-9._-]",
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
    check_value("app name", &app.name, names::stage_name)?;
    check_value("app deb", &app.deb, names::package_name)?;
    check_source("app source", &app.git, &app.git_ref)?;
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
            let packaging = &d.packaging;
            check_source("app packaging source", &packaging.git, &packaging.git_ref)?;
            check_value("app source_dir", &d.source_dir, names::plain_relative)?;
            check_value("app project", &d.project, names::plain_relative)?;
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
    normalized.patches_ref = match app.patches_url.clone() {
        Some(url) if !app.patch_series.is_empty() => {
            let (_, git_ref) = patches_source("app patches source", url, app.patches_ref.clone())?;
            Some(git_ref)
        }
        _ => None,
    };
    Ok(normalized)
}

/// Validate a feature's [`AptSource`] against the one-line source grammar the
/// bootstrap renders it into: every field a clean token, the URI http(s) (any other
/// transport would sidestep the mirror trust model), and at least one component
/// unless the suite is an exact path (ends in `/`).
///
/// `name` and `signed_by` follow the stricter [`bare_token`](names::bare_token) instead,
/// because each becomes a *file name* rather than a line field:
///
///  - `name` is the dedup key here and the `sources.list.d/<name>.list` and
///    `<name>.gpg` stem in the finished rootfs. Holding it to a file name is what makes the dedup key and the file name the same string: any looser set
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
    if names::bare_token(&src.name).is_err() {
        return Err(bad("name", &src.name));
    }
    if names::apt_token(&src.uri).is_err()
        || !(src.uri.starts_with("https://") || src.uri.starts_with("http://"))
    {
        return Err(bad("uri", &src.uri));
    }
    if names::apt_token(&src.suite).is_err() {
        return Err(bad("suite", &src.suite));
    }
    if src.components.is_empty() && !src.suite.ends_with('/') {
        return Err(bad("components", "(empty)"));
    }
    for component in &src.components {
        if names::apt_token(component).is_err() {
            return Err(bad("components", component));
        }
    }
    if names::bare_token(&src.signed_by).is_err() {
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
    resolve_reference(root, reference, cli).map(|(build, _)| build)
}

/// [`resolve_recipe`], with the package layers the image's package set was merged from.
fn resolve_reference(
    root: &ConfigRoot,
    reference: &str,
    cli: &Overrides,
) -> Result<(ResolvedBuild, Vec<PackageLayer>), ConfigError> {
    let point = crate::buildpoint::BuildPoint::parse(reference)?;
    let recipe = root.recipe(point.recipe())?;
    ensure_own_artifact_name(root, point.recipe())?;
    // Whether the feature selection about to be resolved is the recipe's own. A `+feat`
    // variant reference and an explicit `--feature` both replace it wholesale, and the
    // recipe's `[support]` claim describes the point it authored, not either of those —
    // so the redistributability gate below applies to the authored form alone.
    let authored_features = cli.features.is_none() && point.feature_override().is_none();
    let overrides = recipe_overrides(&recipe, &point, cli);
    let (mut build, packages) = resolve_layers(root, &recipe.device, &overrides)?;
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
    Ok((build, packages))
}

/// The axes `point` builds: `cli`'s where it sets one, then the point's own feature
/// selection, then what the recipe states.
fn recipe_overrides(
    recipe: &Recipe,
    point: &crate::buildpoint::BuildPoint,
    cli: &Overrides,
) -> Overrides {
    Overrides {
        deliverable: recipe.deliverable,
        kernel: cli.kernel.clone().or_else(|| recipe.kernel.clone()),
        uboot_series: cli
            .uboot_series
            .clone()
            .or_else(|| recipe.uboot_series.clone()),
        bl31: cli.bl31.or(recipe.bl31),
        suite: cli.suite.clone().or_else(|| recipe.suite.clone()),
        initramfs_generator: cli.initramfs_generator.or(recipe.initramfs_generator),
        layout: cli.layout.or(recipe.layout),
        loader: cli.loader.or(recipe.loader),
        boot_method: cli.boot_method,
        board: cli.board.clone().or_else(|| recipe.board.clone()),
        features: cli
            .features
            .clone()
            .or_else(|| point.feature_override())
            .or_else(|| (!recipe.features.is_empty()).then(|| recipe.features.clone())),
        image_size: cli.image_size.clone().or_else(|| recipe.image_size.clone()),
        locale: cli.locale.clone().or_else(|| recipe.locale.clone()),
        locales_generate: cli
            .locales_generate
            .clone()
            .or_else(|| recipe.locales_generate.clone()),
        timezone: cli.timezone.clone().or_else(|| recipe.timezone.clone()),
        ntp_servers: cli
            .ntp_servers
            .clone()
            .or_else(|| recipe.ntp_servers.clone()),
        keymap: cli.keymap.clone().or_else(|| recipe.keymap.clone()),
        sudo: cli.sudo.or(recipe.sudo),
        first_boot_password: cli.first_boot_password.or(recipe.first_boot_password),
        first_boot_password_length: cli
            .first_boot_password_length
            .or(recipe.first_boot_password_length),
        first_boot_password_hash: cli
            .first_boot_password_hash
            .clone()
            .or_else(|| recipe.first_boot_password_hash.clone()),
        first_boot_password_expire: cli
            .first_boot_password_expire
            .or(recipe.first_boot_password_expire),
        ssh_authorized_keys: cli
            .ssh_authorized_keys
            .clone()
            .or_else(|| recipe.ssh_authorized_keys.clone()),
        groups: cli.groups.clone().or_else(|| recipe.groups.clone()),
    }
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
        // Whether the group exists is only known once the target's packages have created
        // theirs. The customize program runs `usermod -aG` under `set -e`, so a name no
        // package provides fails the build there.
        check_value("group", group, names::account_name)?;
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
    check_value("timezone", tz, |tz| {
        if names::plain_relative(tz).is_err() {
            return Err(
                "must be a zone name relative to /usr/share/zoneinfo (e.g. 'America/New_York')",
            );
        }
        if !tz
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '+'))
        {
            return Err("zone components are [A-Za-z0-9_+-] (e.g. 'Etc/GMT+5')");
        }
        Ok(())
    })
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
/// Real profile names are bare tokens (`speedy`, `speedy-libreboot`), so the safe
/// set is also the complete one.
fn validate_board_profile(board: &str) -> Result<(), ConfigError> {
    check_value("board profile", board, names::bare_token)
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
mod fixture_tests;
#[cfg(test)]
mod tests;
