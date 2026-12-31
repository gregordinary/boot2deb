//! Resolution over a minimal config root written to a tempdir. An edit to a shipped
//! layer does not break a test of the merge, precedence and exclude rules.
//! `soc = rk3588`, `arch = arm64` and `boot-method = rockchip-rkbin` are the only
//! enum-constrained names. Everything else is synthetic.

use super::*;
use crate::testsupport::image_of;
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
        Err(ConfigError::InvalidField {
            what: "esp_size",
            ..
        })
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
        deliverable: Some(Deliverable::Uboot),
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
        image_size: Some("4G".parse().unwrap()),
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
fn a_malformed_size_is_an_error_in_the_file_that_has_it() {
    let tree = Tree {
        image_size: "2GB!",
        ..Default::default()
    };
    let dir = tree.write();
    let root = ConfigRoot::new(dir.path());
    let err = resolve_device(&root, "dev", &Overrides::default()).unwrap_err();
    let text = err.to_string();
    assert!(matches!(err, ConfigError::Parse { .. }), "{text}");
    assert!(text.contains("devices/dev.toml"), "{text}");
    assert!(text.contains("invalid size '2GB!'"), "{text}");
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
    assert!(
        matches!(err, ConfigError::DataVolume { what: "mount", .. }),
        "{err}"
    );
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
    let err =
        resolve_device(&ConfigRoot::new(root.path()), "dev", &Overrides::default()).unwrap_err();
    assert!(err.to_string().contains("lists no `targets`"), "{err}");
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
        Err(ConfigError::ConflictingDeclaration { what: "app", .. })
    ));
}

/// The default patches ref is filled in at resolution, so a declaration that
/// states it and one that omits it are the same app rather than a conflict.
#[test]
fn the_default_patches_ref_is_filled_before_apps_are_compared() {
    let spelled = dotnet_app_toml(|f| {
        f.insert("patches_ref", "\"main\"".into());
    });
    let b = resolve_with_app_features(&[("f1", dotnet_app_toml(|_| {})), ("f2", spelled)]).unwrap();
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
        Err(ConfigError::MissingPatchesUrl { .. })
    ));
}

/// A layer that states no `patches_url` takes the base layer's, and one that states its own
/// keeps it. The same rule serves a kernel, u-boot and an app.
#[test]
fn a_series_comes_from_the_base_layers_repository_by_default() {
    let tree = Tree {
        kernel_extra: "patch_series = [\"k\"]\n",
        device_extra: "supported_uboot_series = [\"u\"]\ndefault_uboot_series = \"u\"\n",
        ..Tree::default()
    }
    .write();
    let kernel = tree.path().join("kernels/k1.toml");
    let text = fs::read_to_string(&kernel).unwrap();
    fs::write(&kernel, text.replacen("patch_series = []\n", "", 1)).unwrap();
    let root = ConfigRoot::new(tree.path());
    let err = resolve_device(&root, "dev", &Overrides::default()).unwrap_err();
    assert!(
        err.to_string().contains("set `patches_url` in base.toml"),
        "{err}"
    );

    let base = "packages = []\nexclude = []\npatches_url = \"https://base/patches.git\"\n";
    fs::write(tree.path().join("base.toml"), base).unwrap();
    let build = resolve_device(&root, "dev", &Overrides::default()).unwrap();
    let k = image_of(&build).kernel.compiled().unwrap();
    assert_eq!(k.patches_url.as_deref(), Some("https://base/patches.git"));
    assert_eq!(k.patches_ref.as_deref(), Some("main"));
    let boot = build.rkbin_boot().unwrap();
    assert_eq!(
        boot.uboot_patches_url.as_deref(),
        Some("https://base/patches.git")
    );

    let own = fs::read_to_string(&kernel).unwrap();
    fs::write(
        &kernel,
        format!("patches_url = \"https://own/patches.git\"\n{own}"),
    )
    .unwrap();
    let build = resolve_device(&root, "dev", &Overrides::default()).unwrap();
    let k = image_of(&build).kernel.compiled().unwrap();
    assert_eq!(k.patches_url.as_deref(), Some("https://own/patches.git"));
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
    let err = resolve_device(&root, "dev", &Overrides::default()).unwrap_err();
    assert!(
        err.to_string().contains("not 64 lowercase hex characters"),
        "{err}"
    );

    // A missing locator is likewise a resolve-time error.
    let sha_a = sha('a');
    fs::write(
        p.join("base.toml"),
        format!("packages = []\nexclude = []\nextra_debs = [{{ sha256 = \"{sha_a}\" }}]\n"),
    )
    .unwrap();
    let err = resolve_device(&ConfigRoot::new(p), "dev", &Overrides::default()).unwrap_err();
    assert!(
        err.to_string().contains("exactly one of `url` or `path`"),
        "{err}"
    );
}

/// The suite, layout and size come from the base layer where the device names none, and
/// from the device where it does. No layer naming a suite is an error that says where to.
#[test]
fn a_device_inherits_the_base_layers_build_defaults() {
    let dir = Tree::default().write();
    let device = dir.path().join("devices/dev.toml");
    let stated = fs::read_to_string(&device).unwrap();
    let inherits = |key: &str| {
        ![
            "default_suite",
            "default_layout",
            "image_size",
            "supported_boot_methods",
        ]
        .contains(&key)
    };
    let deltas: Vec<&str> = stated
        .lines()
        .filter(|l| inherits(l.split(' ').next().unwrap_or_default()))
        .collect();
    fs::write(&device, deltas.join("\n")).unwrap();
    let root = ConfigRoot::new(dir.path());
    let err = resolve_device(&root, "dev", &Overrides::default()).unwrap_err();
    assert!(matches!(err, ConfigError::NoDefaultSuite { .. }), "{err}");

    let base = "packages = []\nexclude = []\ndefault_suite = \"trixie\"\n\
                default_layout = \"split\"\nimage_size = \"3G\"\n";
    fs::write(dir.path().join("base.toml"), base).unwrap();
    let build = resolve_device(&root, "dev", &Overrides::default()).unwrap();
    assert_eq!(image_of(&build).suite, "trixie");
    assert_eq!(image_of(&build).image_size, "3G");
    assert_eq!(build.layout, Layout::Split);
    assert_eq!(build.boot_method, BootMethod::RockchipRkbin);

    fs::write(&device, stated).unwrap();
    let build = resolve_device(&root, "dev", &Overrides::default()).unwrap();
    assert_eq!(image_of(&build).suite, "forky");
    assert_eq!(image_of(&build).image_size, "2G");
    assert_eq!(build.layout, Layout::Combined);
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
    assert!(image_of(&resolve_recipe(&root, "rec", &Overrides::default()).unwrap()).ffmpeg_nonfree);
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
/// boot method, kernel, device and the Raspbian layer. `soc_extra` is appended to the
/// SoC as the [`Tree`] fields are, and `bm_extra` to the boot method's `[gpu_firmware]`
/// table, ahead of its `upstream`.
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
            "{RPI_BOOT_METHOD}boot_size = \"256MiB\"\n[gpu_firmware]\n\
                 config_txt = [\"enable_uart=1\"]\n{bm_extra}{GPU_FIRMWARE_UPSTREAM}"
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
        files = [\"bootcode.bin\", \"start.elf\", \"fixup.dat\"]\n";

/// The repository the boot method fetches every SoC's GPU firmware from.
const GPU_FIRMWARE_UPSTREAM: &str = "[gpu_firmware.upstream]\n\
        git = \"https://example.invalid/firmware.git\"\nref = \"1.20260915\"\ndir = \"boot\"\n";

/// The `rpi-firmware` boot method's keys ahead of its `boot_size`.
const RPI_BOOT_METHOD: &str =
    "description = \"bm\"\nsupported_socs = [\"bcm2835\"]\npartition_offset = \"4MiB\"\n";

/// Replace the fixture's `rpi-firmware` boot method with `boot_size` and `gpu_firmware`,
/// the body of its `[gpu_firmware]` table.
fn write_rpi_boot_method(dir: &TempDir, boot_size: &str, gpu_firmware: &str) {
    fs::write(
        dir.path().join("boot-methods/rpi-firmware.toml"),
        format!("{RPI_BOOT_METHOD}boot_size = {boot_size:?}\n[gpu_firmware]\n{gpu_firmware}"),
    )
    .unwrap();
}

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
    let b = resolve_device(&ConfigRoot::new(dir.path()), "zero", &Overrides::default()).unwrap();
    assert_eq!(b.boot.partition_table(), PartitionTable::Mbr);
    assert_eq!(b.boot.partition_offset().as_str(), "4MiB");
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
        Some((BootVolume::Firmware, 256 << 20))
    );
    assert_eq!(BootVolume::Firmware.mount_point(), "/boot/firmware");
    assert_eq!(BootVolume::Firmware.describe(), "boot volume");
    assert_eq!(b.boot.partition_table().to_string(), "MBR");
}

/// The SoC and the boot method each state a part of the GPU firmware. Both lists resolve
/// to the SoC's entries followed by the boot method's, and a repository field the SoC
/// states replaces the boot method's.
#[test]
fn the_soc_and_the_boot_method_share_the_gpu_firmware() {
    let soc = format!(
        "{GPU_FIRMWARE}config_txt = [\"arm_64bit=1\"]\n\
         [gpu_firmware.upstream]\nref = \"1.20261101\"\n"
    );
    let dir = rpi_tree("files = [\"LICENCE.broadcom\"]\n", &soc, "");
    let b = resolve_device(&ConfigRoot::new(dir.path()), "zero", &Overrides::default()).unwrap();
    let rpi = b.boot.rpi_firmware().expect("the board boots rpi-firmware");
    assert_eq!(rpi.config_txt, ["arm_64bit=1", "enable_uart=1"]);
    assert_eq!(
        rpi.gpu_firmware.files,
        ["bootcode.bin", "start.elf", "fixup.dat", "LICENCE.broadcom"]
    );
    let upstream = &rpi.gpu_firmware.upstream;
    assert_eq!(upstream.git, "https://example.invalid/firmware.git");
    assert_eq!(upstream.git_ref, "1.20261101");
    assert_eq!(upstream.dir, "boot");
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
    // The SoC must name its firmware: the boot method's licence file boots nothing.
    for soc in ["", "[gpu_firmware]\nfiles = []\n"] {
        assert!(matches!(
            refused(
                "files = [\"LICENCE.broadcom\"]\n",
                soc,
                Overrides::default()
            ),
            ConfigError::MissingBootField { .. }
        ));
    }
    // A key the hook writes, a quote, a line that is no directive, and a key the
    // boot method sets as well.
    for line in [
        "kernel=zImage",
        "dtparam=\"x\"",
        "disable_splash",
        "enable_uart=0",
    ] {
        let soc = format!("{GPU_FIRMWARE}config_txt = [{line:?}]\n");
        let e = refused("", &soc, Overrides::default());
        assert_eq!(what(e), "gpu_firmware.config_txt", "{line}");
    }
    // A firmware file that is a path, one named twice, and one both layers name.
    for (bm, files) in [
        ("", "[\"boot/start.elf\"]"),
        ("", "[\"start.elf\", \"start.elf\"]"),
        ("files = [\"start.elf\"]\n", "[\"start.elf\"]"),
    ] {
        let soc = GPU_FIRMWARE.replace("[\"bootcode.bin\", \"start.elf\", \"fixup.dat\"]", files);
        assert_eq!(
            what(refused(bm, &soc, Overrides::default())),
            "gpu_firmware.files",
            "{files}"
        );
    }
    // A blob repository the build could not fetch from, and one no layer names in full.
    for upstream in [
        GPU_FIRMWARE_UPSTREAM.replace("dir = \"boot\"", "dir = \"../boot\""),
        GPU_FIRMWARE_UPSTREAM.replace("ref = \"1.20260915\"\n", ""),
    ] {
        let dir = rpi_tree("", GPU_FIRMWARE, "");
        write_rpi_boot_method(&dir, "256MiB", &upstream);
        assert!(matches!(
            resolve_device(&ConfigRoot::new(dir.path()), "zero", &Overrides::default()),
            Err(ConfigError::BadBlobUpstream {
                table: "gpu_firmware.upstream",
                ..
            })
        ));
    }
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
        ConfigError::SelectionNotApplicable { what: "loader", .. }
    ));
    let uboot = Overrides {
        deliverable: Some(Deliverable::Uboot),
        ..Default::default()
    };
    assert!(matches!(
        refused("", GPU_FIRMWARE, uboot),
        ConfigError::SelectionNotApplicable {
            what: "deliverable",
            ..
        }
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
    write_rpi_boot_method(&dir, "1000KiB", GPU_FIRMWARE_UPSTREAM);
    let e =
        resolve_device(&ConfigRoot::new(dir.path()), "zero", &Overrides::default()).unwrap_err();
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
        Err(e @ ConfigError::ConflictingDeclaration { .. }) => assert_eq!(
            e.to_string(),
            "features 'f1' and 'f2' declare ffmpeg lib '--enable-libdavs2' differently"
        ),
        other => panic!("expected ConflictingDeclaration, got {other:?}"),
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

/// Each source a layer names is refused when git could not fetch it, or would read it as an
/// option.
#[test]
fn a_source_git_could_not_fetch_is_refused_wherever_a_layer_names_it() {
    let soc = "socs/rk3588.toml";
    let bm = "boot-methods/rockchip-rkbin.toml";
    let kernel = "kernels/k1.toml";
    let git_table = "source = { git = \"https://example.invalid/linux.git\", ref = \"-x\" }";
    for (rel, from, to, what) in [
        (
            soc,
            "git = \"x\"",
            "git = \"--upload-pack=x\"",
            "userspace source",
        ),
        (soc, "ref = \"y\"", "ref = \" \"", "userspace source"),
        (
            soc,
            "[ffmpeg.base]\ngit = \"x\"",
            "[ffmpeg.base]\ngit = \"\"",
            "ffmpeg.base source",
        ),
        (
            soc,
            "[ffmpeg.rockchip]\ngit = \"x\"",
            "[ffmpeg.rockchip]\ngit = \"-x\"",
            "ffmpeg.rockchip source",
        ),
        (
            bm,
            "uboot_source = \"x\"",
            "uboot_source = \"-x\"",
            "uboot_source",
        ),
        (bm, "uboot_ref = \"v1\"", "uboot_ref = \"\"", "uboot_source"),
        (
            kernel,
            "source = \"linux-stable\"",
            git_table,
            "kernel source",
        ),
        (
            kernel,
            "patch_series = []",
            "patch_series = [\"s\"]\npatches_url = \"-x\"",
            "kernel patches source",
        ),
    ] {
        let dir = Tree::default().write();
        edit(&dir, rel, from, to);
        assert_eq!(invalid_field(&dir), what, "{to}");
    }
}

/// A userspace tree's name is a directory the stage deletes and recreates.
#[test]
fn a_userspace_name_that_is_a_path_or_a_name_in_use_is_refused() {
    for bad in [
        "../../../evil",
        "/etc",
        "..",
        "",
        "a/b",
        "MPP",
        "librga",
        "kernel",
        "tf-a",
    ] {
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
        Err(ConfigError::SelectionNotApplicable {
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
        Err(ConfigError::SelectionNotApplicable {
            what: "uboot_series",
            ..
        })
    ));
    let dir = rpi_tree("", GPU_FIRMWARE, "default_uboot_series = \"some-series\"\n");
    assert!(matches!(
        resolve_device(&ConfigRoot::new(dir.path()), "zero", &Overrides::default()),
        Err(ConfigError::SelectionNotApplicable {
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
        Err(err @ ConfigError::SelectionNotApplicable { .. }) => assert_eq!(
            err.to_string(),
            "device 'dev' boots via 'rockchip-rkbin', which has no board profiles — \
             drop `board = \"speedy\"`"
        ),
        other => panic!("expected SelectionNotApplicable, got {other:?}"),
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

/// A misspelt suite is the one failure enumerating suites can hide: the entry never
/// applies, so the package goes missing from every image with nothing said. It is
/// reported from every kind of layer that contributes packages, with the file to edit.
#[test]
fn a_suite_no_recipe_builds_is_reported_from_every_layer() {
    let typo = "{ name = \"nmtui\", suites = [\"forkey\"] }";
    let dir = Tree {
        base_packages: &[
            "bash",
            "{ name = \"nmtui\", suites = [\"forkey\"] }",
            // `sid` is a permanent archive name, and the recipe builds `forky`.
            "{ name = \"future-pkg\", suites = [\"sid\"] }",
            "{ name = \"real-pkg\", suites = [\"forky\"] }",
        ],
        soc_nonfree: &["{ name = \"nmtui\", suites = [\"forkey\"] }"],
        bm_packages: &["{ name = \"nmtui\", suites = [\"forkey\"] }"],
        device_packages: &["{ name = \"nmtui\", suites = [\"forkey\"] }"],
        features: vec![Feat {
            name: "feat",
            packages: &["{ name = \"nmtui\", suites = [\"forkey\"] }"],
            exclude: &[],
        }],
        recipe: Some(RecipeSpec {
            features: &["feat"],
            extra_toml: "loader = \"efi\"\n",
            ..Default::default()
        }),
        ..Default::default()
    }
    .write();
    edit(
        &dir,
        "loaders/efi.toml",
        "[\"dosfstools\"]",
        &format!("[{typo}]"),
    );
    let debian = dir.path().join("distros/debian.toml");
    let text = fs::read_to_string(&debian).unwrap();
    fs::write(&debian, format!("packages = [{typo}]\n{text}")).unwrap();
    // One that does not resolve does not hide what the others report.
    fs::write(dir.path().join("recipes/broken.toml"), "device = \"no\"\n").unwrap();

    let found = unreachable_suites(&ConfigRoot::new(dir.path())).unwrap();
    let layers: Vec<&str> = found.iter().map(|u| u.layer.as_str()).collect();
    assert_eq!(
        layers,
        [
            "boot method 'rockchip-rkbin'",
            "device 'dev'",
            "distro 'debian'",
            "feature 'feat'",
            "loader 'efi'",
            "soc 'rk3588'",
            "the base layer",
        ]
    );
    assert!(found
        .iter()
        .all(|u| u.package == "nmtui" && u.suite == "forkey"));
}
