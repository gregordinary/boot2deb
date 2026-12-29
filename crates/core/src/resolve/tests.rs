//! Resolution over the shipped config tree, and the rules that need no tree.

use super::*;
use crate::testsupport::{image_of, repo_root};

/// A SoC-shaped rkbin layer: the listed files plus the upstream they come from.
fn layer(atf: Option<&str>, tpl: Option<&str>, bl32: Option<&str>) -> RkbinLayer {
    RkbinLayer {
        atf: atf.map(Into::into),
        tpl: tpl.map(Into::into),
        bl32: bl32.map(Into::into),
        upstream: upstream("bin/rk35"),
    }
}

fn upstream(dir: &str) -> BlobUpstreamLayer {
    BlobUpstreamLayer {
        git: Some("https://example.invalid/rkbin.git".into()),
        git_ref: Some("master".into()),
        dir: Some(dir.into()),
    }
}

/// [`resolve_rkbin`] of a SoC's and a device's `[rkbin]`, over a boot method that states
/// nothing.
fn rkbin_of(
    soc: &RkbinLayer,
    device: &RkbinLayer,
    ddr_init: DdrInit,
) -> Result<Rkbin, ConfigError> {
    resolve_rkbin([device, soc, &RkbinLayer::default()], ddr_init, "h96")
}

#[test]
fn rkbin_upstream_merges_per_field_and_must_be_complete() {
    let method = RkbinLayer {
        upstream: BlobUpstreamLayer {
            dir: None,
            ..upstream("")
        },
        ..RkbinLayer::default()
    };
    let soc = RkbinLayer {
        upstream: BlobUpstreamLayer {
            dir: Some("bin/rk35".into()),
            ..BlobUpstreamLayer::default()
        },
        ..layer(Some("atf.elf"), Some("ddr.bin"), None)
    };
    let none = RkbinLayer::default();
    let r = resolve_rkbin([&none, &soc, &method], DdrInit::Rkbin, "dev").unwrap();
    assert_eq!(r.upstream.git, "https://example.invalid/rkbin.git");
    assert_eq!(
        (r.upstream.git_ref.as_str(), r.upstream.dir.as_str()),
        ("master", "bin/rk35")
    );
    // A device overrides the field it states and inherits the rest.
    let dev = RkbinLayer {
        upstream: BlobUpstreamLayer {
            dir: Some("vendor/blobs".into()),
            ..BlobUpstreamLayer::default()
        },
        ..RkbinLayer::default()
    };
    let r = resolve_rkbin([&dev, &soc, &method], DdrInit::Rkbin, "dev").unwrap();
    assert_eq!(
        (r.upstream.git_ref.as_str(), r.upstream.dir.as_str()),
        ("master", "vendor/blobs")
    );
    // The build fetches every blob from it, so a field no layer sets is an error.
    let err = resolve_rkbin([&none, &soc, &none], DdrInit::Rkbin, "dev").unwrap_err();
    assert!(err.to_string().contains("no layer sets its `git`"), "{err}");
    let with = |edit: &dyn Fn(&mut BlobUpstreamLayer)| {
        let mut bad = layer(Some("atf.elf"), Some("ddr.bin"), None);
        edit(&mut bad.upstream);
        rkbin_of(&bad, &RkbinLayer::default(), DdrInit::Rkbin)
    };
    for bad_ref in ["", " ", "--upload-pack=x"] {
        assert!(
            matches!(
                with(&|u| u.git_ref = Some(bad_ref.into())),
                Err(ConfigError::BadBlobUpstream { .. })
            ),
            "{bad_ref:?}"
        );
    }
    for bad in ["", "/bin/rk35", "bin/../rk35", "./bin"] {
        assert!(
            matches!(
                with(&|u| u.dir = Some(bad.into())),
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
    let r = rkbin_of(&soc, &RkbinLayer::default(), DdrInit::Rkbin).unwrap();
    assert_eq!(r.tpl.as_deref(), Some("ddr.bin"));
    assert_eq!(r.bl32, None);
}

#[test]
fn a_u_boot_ddr_init_takes_no_rkbin_tpl() {
    // The SoC's default serves its other boards, so it is passed over.
    let soc = layer(Some("atf.elf"), Some("ddr.bin"), Some("optee.bin"));
    let none = RkbinLayer::default();
    let r = rkbin_of(&soc, &none, DdrInit::UBoot).unwrap();
    assert_eq!(r.tpl, None);
    assert_eq!(r.bl32.as_deref(), Some("optee.bin"), "BL32 is unaffected");
    // One the device names itself would be read by nothing.
    let dev = layer(None, Some("ddr-board.bin"), None);
    assert!(matches!(
        rkbin_of(&soc, &dev, DdrInit::UBoot),
        Err(ConfigError::InvalidField {
            what: "rkbin.tpl",
            ..
        })
    ));
    // A SoC with no default is then complete too.
    let soc = layer(Some("atf.elf"), None, None);
    assert!(rkbin_of(&soc, &none, DdrInit::UBoot).is_ok());
}

#[test]
fn rkbin_device_overrides_win_per_field() {
    // The device swaps only the DDR TPL (different DRAM).
    let soc = layer(Some("atf.elf"), Some("ddr-lpddr4.bin"), Some("optee.bin"));
    let dev = layer(None, Some("ddr-ddr4.bin"), None);
    let r = rkbin_of(&soc, &dev, DdrInit::Rkbin).unwrap();
    assert_eq!(r.tpl.as_deref(), Some("ddr-ddr4.bin"), "device TPL wins");
    assert_eq!(r.bl32.as_deref(), Some("optee.bin"), "BL32 inherited");
}

#[test]
fn rkbin_bl32_resolves_from_either_layer_and_stays_optional() {
    // BL32 from the SoC (the RK3576 case): inherited onto a board that omits it.
    let soc = layer(Some("atf.elf"), Some("ddr.bin"), Some("optee.bin"));
    let r = rkbin_of(&soc, &RkbinLayer::default(), DdrInit::Rkbin).unwrap();
    assert_eq!(r.bl32.as_deref(), Some("optee.bin"));
    // A device may still override it.
    let dev = layer(None, None, Some("optee-board.bin"));
    let r2 = rkbin_of(&soc, &dev, DdrInit::Rkbin).unwrap();
    assert_eq!(r2.bl32.as_deref(), Some("optee-board.bin"));
}

#[test]
fn rkbin_missing_required_field_is_a_typed_error() {
    // No layer supplies the TPL -> MissingBlob naming the device and field.
    let soc = layer(Some("atf.elf"), None, None);
    let err = rkbin_of(&soc, &RkbinLayer::default(), DdrInit::Rkbin).unwrap_err();
    match err {
        ConfigError::MissingBlob { device, what } => {
            assert_eq!(device, "h96");
            assert_eq!(what, "rkbin.tpl");
        }
        other => panic!("expected MissingBlob, got {other:?}"),
    }
    // A blank override does not mask a good SoC default.
    let soc = layer(Some("atf.elf"), Some("ddr.bin"), None);
    let blanked = rkbin_of(&soc, &layer(None, Some("  "), None), DdrInit::Rkbin).unwrap();
    assert_eq!(blanked.tpl.as_deref(), Some("ddr.bin"));
}

fn tfa() -> TfaLayer {
    TfaLayer {
        git: Some("https://example.invalid/trusted-firmware-a.git".into()),
        git_ref: Some("v2.16.0".into()),
        plat: Some("rk3588".into()),
        submodules: Some(vec!["contrib/dtc".into()]),
    }
}

/// A layer that states nothing.
static NO_RKBIN: RkbinLayer = RkbinLayer {
    atf: None,
    tpl: None,
    bl32: None,
    upstream: BlobUpstreamLayer {
        git: None,
        git_ref: None,
        dir: None,
    },
};
static NO_TFA: TfaLayer = TfaLayer {
    git: None,
    git_ref: None,
    plat: None,
    submodules: None,
};

fn bl31_inputs<'a>(
    soc: &'a RkbinLayer,
    dev: &'a RkbinLayer,
    soc_tfa: Option<&'a TfaLayer>,
    supported: &'a [Bl31Provider],
    default: Option<Bl31Provider>,
) -> Bl31Inputs<'a> {
    Bl31Inputs {
        rkbin: [dev, soc, &NO_RKBIN],
        soc_tfa,
        method_tfa: &NO_TFA,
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
        err @ ConfigError::Unsupported { .. } => assert_eq!(
            err.to_string(),
            "device 'dev' does not support BL31 provider 'tfa' (supported: rkbin)"
        ),
        other => panic!("expected Unsupported, got {other:?}"),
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
    let resolved = r.tfa().unwrap();
    assert_eq!(resolved.plat, "rk3588");
    assert_eq!(resolved.submodules, ["contrib/dtc"]);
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
fn the_boot_method_fills_in_what_the_socs_tfa_leaves_out() {
    let soc = layer(None, Some("ddr.bin"), None);
    let only = [Bl31Provider::Tfa];
    let plat = TfaLayer {
        plat: Some("rk3576".into()),
        ..TfaLayer::default()
    };
    let method = TfaLayer {
        plat: None,
        ..tfa()
    };
    let mut inputs = bl31_inputs(&soc, &NO_RKBIN, Some(&plat), &only, Some(Bl31Provider::Tfa));
    // The method's source alone is no platform, and a platform alone is no source.
    let err = resolve_bl31(&inputs, "dev", None).unwrap_err().to_string();
    assert!(err.contains("no layer sets the `git` of [tfa]"), "{err}");
    inputs.method_tfa = &method;
    let bl31 = resolve_bl31(&inputs, "dev", None).unwrap();
    let src = bl31.tfa().unwrap();
    assert_eq!(
        (src.git_ref.as_str(), src.plat.as_str()),
        ("v2.16.0", "rk3576")
    );
    assert_eq!(src.submodules, ["contrib/dtc"]);
    inputs.soc_tfa = None;
    let err = resolve_bl31(&inputs, "dev", None).unwrap_err().to_string();
    assert!(err.contains("its SoC layer declares no [tfa]"), "{err}");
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
        Err(ConfigError::MissingDefault { what: "bl31", .. })
    ));
    // A selection makes the missing default moot.
    assert!(resolve_bl31(&inputs, "dev", Some(Bl31Provider::Rkbin)).is_ok());
}

#[test]
fn a_tfa_source_is_shape_checked_where_it_is_selected() {
    let soc = layer(Some("atf.elf"), Some("ddr.bin"), None);
    let none = RkbinLayer::default();
    let only = [Bl31Provider::Tfa];
    let tfa_with = |f: &dyn Fn(&mut TfaLayer)| {
        let mut t = tfa();
        f(&mut t);
        t
    };
    let cases = [
        ("no [tfa]", None),
        ("empty git", Some(tfa_with(&|t| t.git = Some(" ".into())))),
        (
            "empty ref",
            Some(tfa_with(&|t| t.git_ref = Some(String::new()))),
        ),
        (
            "option-like ref",
            Some(tfa_with(&|t| t.git_ref = Some("--upload-pack=x".into()))),
        ),
        (
            "plat with a space",
            Some(tfa_with(&|t| t.plat = Some("rk3588 X=1".into()))),
        ),
        (
            "plat with a path",
            Some(tfa_with(&|t| t.plat = Some("../rk3588".into()))),
        ),
        (
            "empty plat",
            Some(tfa_with(&|t| t.plat = Some(String::new()))),
        ),
        (
            "absolute submodule",
            Some(tfa_with(&|t| {
                t.submodules = Some(vec!["/contrib/dtc".into()])
            })),
        ),
        (
            "escaping submodule",
            Some(tfa_with(&|t| {
                t.submodules = Some(vec!["contrib/../..".into()])
            })),
        ),
        (
            "option-like submodule",
            Some(tfa_with(&|t| t.submodules = Some(vec!["--init".into()]))),
        ),
        (
            "empty submodule",
            Some(tfa_with(&|t| t.submodules = Some(vec![String::new()]))),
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
    let bad = tfa_with(&|t| t.plat = Some(String::new()));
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
            Err(ConfigError::SelectionNotApplicable {
                boot_method, what, ..
            }) => {
                assert_eq!((boot_method, what), ("depthcharge", "bl31"));
            }
            other => panic!("expected SelectionNotApplicable, got {other:?}"),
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
        b.packaging_suite.as_str(),
        root.base().unwrap().default_suite.as_deref().unwrap()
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
        ConfigError::Unsupported {
            what: "u-boot series",
            ..
        }
    ));
}

#[test]
fn a_uboot_only_deliverable_needs_a_bootloader_board() {
    // A depthcharge board builds no u-boot, so a u-boot-only deliverable on it has
    // nothing to emit — rejected at resolve.
    let root = repo_root();
    let ov = Overrides {
        deliverable: Some(Deliverable::Uboot),
        ..Default::default()
    };
    let err = resolve_device(&root, "asus-c201", &ov).unwrap_err();
    assert!(matches!(
        err,
        ConfigError::SelectionNotApplicable {
            what: "deliverable",
            ..
        }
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
        deliverable: Some(Deliverable::Uboot),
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
                image_size: Some("1M".parse().unwrap()),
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
        image_size: Some("8G".parse().unwrap()),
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
        let err = validate_device_dts(&[entry.to_string()], "rockchip/b.dtb", "h96").unwrap_err();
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
            Err(ConfigError::Unsupported {
                what: "suite",
                value,
                supported,
                ..
            }) => {
                assert_eq!(value, bad);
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
        ConfigError::Unsupported {
            what: "suite",
            value,
            ..
        } => assert_eq!(value, "sid"),
        other => panic!("expected Unsupported, got {other}"),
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

    let libreboot = resolve_device(&root, "asus-c201-libreboot", &Overrides::default()).unwrap();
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
    for bad in ["video,render", "9video", ""] {
        let err = resolve_device(
            &repo_root(),
            "turing-rk1",
            &Overrides {
                groups: Some(vec!["render".into(), bad.into()]),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(
            matches!(&err, ConfigError::InvalidField { what: "group", value, .. } if value == bad),
            "{bad:?}: {err}"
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
        let value: toml::Value = toml::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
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
    let b = resolve_recipe(&root, "turing-rk1/media-accel-forky", &Overrides::default()).unwrap();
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
        ConfigError::DistroKernelCompilesNothing {
            kind,
            name,
            kernel,
            what,
        } => {
            assert_eq!((kind, name.as_str()), ("feature", "cap"));
            assert_eq!(kernel, "k");
            assert_eq!(what, "config_fragments");
        }
        other => panic!("expected DistroKernelCompilesNothing, got {other:?}"),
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
        root.base().unwrap().default_suite.as_deref(),
        Some("forky"),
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
        ConfigError::Unsupported {
            what: "board profile",
            value,
            ..
        } => assert_eq!(value, "mickey"),
        other => panic!("expected Unsupported, got {other}"),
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
    let cs10 = resolve_recipe(&root, "asus-chromebit-cs10/forky", &Overrides::default()).unwrap();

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
            ConfigError::Unsupported { supported, .. } => {
                assert!(supported.contains(profile));
            }
            other => panic!("expected Unsupported, got {other:?}"),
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
        ConfigError::Unsupported {
            name,
            value,
            supported,
            ..
        } => {
            assert_eq!(name, "asus-c201");
            assert_eq!(value, "kevin");
            assert!(supported.contains("speedy"));
        }
        other => panic!("expected Unsupported, got {other:?}"),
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
        ConfigError::SelectionNotApplicable {
            boot_method,
            what,
            value,
            ..
        } => {
            assert_eq!(boot_method, "depthcharge");
            assert_eq!((what, value.as_str()), ("loader", "efi"));
        }
        other => panic!("expected SelectionNotApplicable, got {other:?}"),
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
    assert!(size.is_multiple_of(1 << 20), "{size}");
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
    assert!(matches!(
        err,
        ConfigError::Unsupported { what: "kernel", .. }
    ));
}

#[test]
fn unsupported_boot_method_is_rejected() {
    let root = repo_root();
    let ov = Overrides {
        boot_method: Some(BootMethod::Depthcharge),
        ..Default::default()
    };
    let err = resolve_device(&root, "turing-rk1", &ov).unwrap_err();
    assert!(matches!(
        err,
        ConfigError::Unsupported {
            what: "boot method",
            ..
        }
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

/// A hardware layer's features are in every image for its boards, ahead of the build's
/// own, and a selection replaces only the build's.
#[test]
fn a_layers_features_come_before_the_builds_own() {
    let root = repo_root();
    let features = |reference: &str| {
        let build = resolve_recipe(&root, reference, &Overrides::default()).unwrap();
        image_of(&build).features.clone()
    };
    assert_eq!(features("h96-max-m9/forky"), ["wifi"]);
    assert_eq!(
        features("h96-max-m9/forky+media-accel-v4l2"),
        ["wifi", "media-accel-v4l2"]
    );
    // Selecting it again would give one build two references, and so two locks.
    let err = resolve_recipe(&root, "h96-max-m9/forky+wifi", &Overrides::default())
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("soc 'rk3576' lists it") && err.contains("the build's own selection"),
        "{err}"
    );
    // A board without a radio can still select it, for a USB adapter.
    assert_eq!(features("turing-rk1/forky+wifi"), ["wifi"]);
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
            kind,
            name,
            kernel,
            what,
        } => {
            assert_eq!((kind, name.as_str()), ("device", "dev"));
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
    // A driver built at the root of its repo, with its patches there too.
    let at_root = KmodLayer {
        subdir: ".".into(),
        patch_dir: ".".into(),
        ..valid_kmod()
    };
    validate_kmod(&at_root, "aic8800").unwrap();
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
            assert!(why.contains("not a Debian package name"), "{why}");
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
        matches!(err, ConfigError::Parse { .. }) && err.to_string().contains("idbloader_offset"),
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
        ConfigError::ConflictingDeclaration {
            what: "apt source",
            ..
        }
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

/// The scopes join in order of increasing specificity, tagged with the
/// layer that stated each — checked against the shipped config, so the ordering
/// rule is verified against real caveats rather than a fixture that agrees with
/// it by construction.
#[test]
fn caveats_join_silicon_then_board_then_build_point() {
    let root = repo_root();
    // A libre C201: the SoC states an HDMI limit, the board a display-controller
    // one, the kernel the radio that linux-libre cannot use, and the recipe the
    // firmware it is untested on.
    let build = resolve_recipe(&root, "asus-c201/libre-forky", &Overrides::default()).unwrap();
    let scopes: Vec<CaveatScope> = build.caveats.iter().map(|c| c.scope).collect();
    assert_eq!(
        scopes,
        [
            CaveatScope::Soc,
            CaveatScope::Device,
            CaveatScope::Kernel,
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

    // The kernel's caveat follows the kernel: to another board's libre recipe, and to no
    // sibling recipe on this board that builds another tree.
    let sibling = resolve_recipe(&root, "asus-c201/mainline-forky", &Overrides::default()).unwrap();
    let radio = |b: &ResolvedBuild| b.caveats.iter().any(|c| c.text.contains("BCM4354"));
    assert!(radio(&build), "{:#?}", build.caveats);
    assert!(!radio(&sibling), "{:#?}", sibling.caveats);
    let libreboot = resolve_recipe(
        &root,
        "asus-c201-libreboot/libre-forky",
        &Overrides::default(),
    )
    .unwrap();
    assert!(radio(&libreboot), "{:#?}", libreboot.caveats);
    // ...while the hardware's are kept unchanged, because they are the board's.
    let hardware = |b: &ResolvedBuild| {
        b.caveats
            .iter()
            .filter(|c| matches!(c.scope, CaveatScope::Soc | CaveatScope::Device))
            .map(|c| c.text.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(hardware(&sibling), hardware(&build));
}

/// Every conditional package entry in the shipped layers is for a suite that a shipped
/// recipe builds, or for one of the archive's permanent names.
#[test]
fn no_shipped_layer_names_a_suite_that_nothing_builds() {
    assert_eq!(unreachable_suites(&repo_root()).unwrap(), []);
}

/// A recipe is a delta from its board's defaults. A key that restates one hides what is
/// special about the build, and keeps the old value when the default moves.
#[test]
fn no_shipped_recipe_restates_a_default() {
    let root = repo_root();
    let resolve = |table: &toml::Table| {
        let recipe: Recipe = table.clone().try_into().unwrap();
        let build = resolve_device(&root, &recipe.device, &recipe.axes()).unwrap();
        (
            serde_json::to_value(build).unwrap(),
            serde_json::to_value(&recipe.data_volumes).unwrap(),
            recipe.selftest_on_boot,
        )
    };
    let mut restated = Vec::new();
    for name in root.list_recipes().unwrap() {
        let path = root.search_paths()[0].join(format!("recipes/{name}.toml"));
        let table: toml::Table = std::fs::read_to_string(path).unwrap().parse().unwrap();
        let authored = resolve(&table);
        for key in table
            .keys()
            .filter(|k| !["device", "support"].contains(&k.as_str()))
        {
            let mut without = table.clone();
            without.remove(key);
            if resolve(&without) == authored {
                restated.push(format!("{name}: {key} = {}", table[key]));
            }
        }
    }
    assert_eq!(restated, Vec::<String>::new(), "remove these keys");
}

/// The suite in a recipe's name is the suite it builds, whether the recipe states it or
/// leaves it to a default that can move.
#[test]
fn a_recipe_named_for_a_suite_builds_that_suite() {
    let root = repo_root();
    let mut checked = 0;
    for name in root.list_recipes().unwrap() {
        let leaf = name.rsplit(['/', '-']).next().unwrap();
        if !["trixie", "forky", "sid", "resolute"].contains(&leaf) {
            continue;
        }
        let build = resolve_recipe(&root, &name, &Overrides::default()).unwrap();
        assert_eq!(image_of(&build).suite, leaf, "{name}");
        checked += 1;
    }
    assert!(checked > 20, "only {checked} recipes are named for a suite");
}
