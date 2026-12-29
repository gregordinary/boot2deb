use super::*;
use crate::lock::*;
use crate::testsupport::*;

/// The row of `label` in a manifest.
fn source<'a>(prov: &'a ProvenanceManifest, label: &str) -> &'a SourceProvenance {
    let found = prov.sources.iter().find(|s| s.pin.kind.label() == label);
    found.unwrap_or_else(|| panic!("no {label} row"))
}

/// A manifest records every pin of its lock, as the lock states it. The document reads
/// back to the value that wrote it with all of them present.
#[test]
fn every_pin_of_the_lock_is_recorded() {
    let lock = full_lock();
    let prov = manifest_of(&lock);
    let pins: Vec<_> = prov.sources.iter().map(|s| s.pin.clone()).collect();
    assert_eq!(pins, lock.source_pins());
    assert_eq!(prov.blobs, lock.blob_pins());
    // A git pin has the repository it was fetched from, whatever its kind.
    for source in &prov.sources {
        let git = source.pin.kind.is_fetched_from_git();
        assert!(!git || source.pin.git().is_some(), "{source:?}");
    }
    let text = prov.to_toml_string().unwrap();
    for row in [
        "axis = \"kmod:rga3\"",
        "axis = \"u-boot-patches\"",
        "ref = \"uboot-ref\"",
    ] {
        assert!(text.contains(row), "missing {row}: {text}");
    }
    assert_eq!(
        ProvenanceManifest::from_toml_str(&text, "full.provenance.toml").unwrap(),
        prov
    );

    // A board with no module and a pristine u-boot records neither.
    let text = manifest_of(&sample_lock()).to_toml_string().unwrap();
    assert!(!text.contains("kmod:"), "{text}");
    assert!(!text.contains("u-boot-patches"), "{text}");
}

/// An archive a feature adds is recorded under its `[[apt_sources]]` name, matched on
/// the URL the resolve and the config share. The distribution's own archive and the
/// build's pool have no such name.
#[test]
fn an_archive_a_feature_adds_is_recorded_under_its_name() {
    let root = repo_root();
    let build = crate::resolve_recipe(
        &root,
        "turing-rk1/forky+media-accel-rockchip+jellyfin+jellyfin-rockchip+vulkan+avs-decode",
        &crate::Overrides::default(),
    )
    .unwrap();
    let source = build.image.as_ref().unwrap().apt_sources[0].clone();
    let mut archives = sample_archives();
    archives.push(ArchiveProvenance {
        mirror: Some(format!("{}/", source.uri.trim_end_matches('/'))),
        ..archives[0].clone()
    });
    let lock = sample_lock();
    let prov = assembled(
        build,
        &lock,
        &BuildFacts {
            archives: &archives,
            ..build_facts()
        },
    );
    assert_eq!(
        prov.archives
            .iter()
            .map(|a| a.apt_source.as_deref())
            .collect::<Vec<_>>(),
        [None, None, Some(source.name.as_str())]
    );
}

#[test]
fn a_restored_step_is_named_in_the_document_and_an_all_compiled_build_has_no_list() {
    // The three provisioned-root blocks describe the roots that stood up *for this
    // run*. Where a step's outputs came from an earlier one, that has to be legible
    // — otherwise the blocks read as a claim about every `.deb` in the image.
    let text = sample_manifest().to_toml_string().unwrap();
    assert!(text.contains("[[restored_nodes]]"), "{text}");
    assert!(text.contains("step = \"uboot\""), "{text}");
    assert!(text.contains("outcome = \"partly restored\""), "{text}");

    // A build that compiled everything writes no list at all, rather than an empty
    // one — there is nothing for a reader to reconcile against the root blocks.
    let mut compiled_everything = sample_manifest();
    compiled_everything.restored_nodes.clear();
    assert!(!compiled_everything
        .to_toml_string()
        .unwrap()
        .contains("restored_nodes"));
}

/// The identity document ships **inside** the image, so it must not contain the
/// account record the provenance manifest keeps. The two documents are assembled from
/// overlapping inputs, so this asserts the boundary rather than trusting it: a field
/// added to `SystemIdentity` by copying a line from `assemble` fails here.
#[test]
fn the_on_device_identity_contains_no_secret() {
    let lock = sample_lock();
    let text = identity_of(sample_build(), &lock).to_toml_string().unwrap();
    // The banner *documents* that the file contains no secret, so it says the words.
    // What must not contain them is the data.
    let body: String = text
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect();

    for forbidden in ["password", "credentials", "shadow", "secret"] {
        assert!(
            !body.contains(forbidden),
            "identity data contains `{forbidden}`, which must not ship inside an image:\n{text}"
        );
    }
    // And it is genuinely a subset: the manifest *does* contain the account record,
    // so the two documents are being compared, not two spellings of the same thing.
    let facts = BuildFacts {
        builder_commit: Some("deadbeef1234"),
        qemu: Some(QemuProvenance {
            resolved: None,
            interpreter: "/usr/bin/qemu-aarch64-static".into(),
            sha256: "d1e8a70b5ccab1dc2f56bbf7e99f064a7ef7d3e7f0b9b26a20a4b0c7e5c0a911".into(),
            version: Some("qemu-aarch64 version 9.2.0 (Debian 1:9.2.0+ds-1)".into()),
        }),
        ..build_facts()
    };
    let manifest = assembled(sample_build(), &lock, &facts)
        .to_toml_string()
        .unwrap();
    assert!(
        manifest.contains("[credentials]"),
        "the manifest is the document that has it"
    );
}

/// The manifest is made to be shared, so the generated password is in neither its
/// text nor its parsed form: no key in `[credentials]` contains it, and the note says
/// where it is instead.
#[test]
fn the_manifest_contains_no_password() {
    let facts = build_facts();
    let text = assembled(sample_build(), &sample_lock(), &facts)
        .to_toml_string()
        .unwrap();
    let parsed: toml::Value = toml::from_str(&text).unwrap();
    let credentials = parsed["credentials"].as_table().unwrap();
    assert!(!credentials.contains_key("password"), "{text}");
    assert!(!text.contains("password ="), "{text}");
    assert!(
        credentials["note"]
            .as_str()
            .unwrap()
            .contains("credentials file"),
        "{text}"
    );
}

/// The board profile is the reason the file exists: it is not recoverable from the
/// disk, and `depthchargectl` otherwise reads it off the *running* board's HWID —
/// which a tool running somewhere else cannot do.
#[test]
fn the_identity_records_the_depthcharge_board_and_omits_it_otherwise() {
    let lock = sample_lock();

    let dc = identity_of(depthcharge_build(), &lock);
    assert_eq!(dc.image.boot_method, "depthcharge");
    assert_eq!(dc.image.board.as_deref(), Some("speedy"));
    assert!(dc.to_toml_string().unwrap().contains("board = \"speedy\""));

    // A boot method with no board profile records none, rather than an empty string
    // a reader would have to special-case.
    let rk = identity_of(sample_build(), &lock);
    assert_eq!(rk.image.boot_method, "rockchip-rkbin");
    assert_eq!(rk.image.board, None);
    assert!(!rk.to_toml_string().unwrap().contains("board"));

    // The BL31 provider is the u-boot board's counterpart: recorded where the build
    // packed one, absent where the firmware is the board's own.
    assert_eq!(rk.image.bl31.as_deref(), Some("rkbin"));
    assert_eq!(dc.image.bl31, None);
    assert!(!dc.to_toml_string().unwrap().contains("bl31"));
}

/// The document is a wire format read by independently-versioned programs, so the
/// schema version must be present, must serialize ahead of every table (TOML rejects
/// a top-level scalar after one), and the whole thing must re-parse.
#[test]
fn the_identity_is_a_versioned_parseable_document() {
    let text = identity_of(depthcharge_build(), &sample_lock())
        .to_toml_string()
        .unwrap();
    assert!(text.starts_with("# boot2deb image identity"));

    let parsed: toml::Value = toml::from_str(&text).unwrap();
    assert_eq!(parsed["version"].as_integer(), Some(1));
    assert_eq!(parsed["image"]["device"].as_str(), Some("asus-c201"));
    assert_eq!(parsed["image"]["layout"].as_str(), Some("combined"));

    // A distro kernel gives its package and pins no commit; that pairing is what
    // tells a reader an upgrade arrives via apt rather than a hand-placed .deb.
    assert_eq!(parsed["kernel"]["flavor"].as_str(), Some("distro-package"));
    assert_eq!(
        parsed["kernel"]["package"].as_str(),
        Some("linux-image-armmp")
    );

    // `version` must precede `[image]` in the serialized text, not merely exist.
    let v = text.find("version = 1").expect("version scalar");
    assert!(v < text.find("[image]").expect("image table"));
}

/// `[rootfs]` pins which package bytes shipped; `[[archives]]` says what they were
/// selected from, which no other section records. Both halves of that record are
/// checked here: the external mirror keeps its URL and its signer, and the build's
/// own pool keeps neither — its URL is a path on the build host, and it is trusted
/// unsigned, which the empty list states rather than omits.
#[test]
fn the_archive_list_records_what_the_rootfs_was_selected_from() {
    let facts = build_facts();
    let text = assembled(sample_build(), &sample_lock(), &facts)
        .to_toml_string()
        .unwrap();
    let parsed: toml::Value = toml::from_str(&text).unwrap();

    // The plan is named beside the manifest it accompanies, so a reader holding the
    // image can find the document a `reproduce` replays.
    let rootfs = parsed["rootfs"].as_table().unwrap();
    assert_eq!(rootfs["plan"].as_str(), Some("sample.plan"));
    assert_eq!(rootfs["plan_sha256"].as_str(), Some("beef"));

    let rows = parsed["archives"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["index"].as_integer(), Some(0));
    assert_eq!(
        rows[0]["mirror"].as_str(),
        Some("https://deb.debian.org/debian")
    );
    assert_eq!(rows[0]["local"].as_bool(), Some(false));
    assert_eq!(rows[0]["signed_by"].as_array().unwrap().len(), 1);

    assert_eq!(rows[1]["local"].as_bool(), Some(true));
    assert!(
        rows[1].get("mirror").is_none(),
        "the pool's per-run path must not reach the manifest:\n{text}"
    );
    assert!(
        rows[1]["signed_by"].as_array().unwrap().is_empty(),
        "trusted-unsigned is written as an empty list, not omitted:\n{text}"
    );
}

/// A fitted `image_size` records a rule, so the realized size has to be recorded
/// separately or the manifest cannot answer how large its own image is. The two keys
/// are independent by construction: this asserts the recorded bytes come from the
/// build rather than from re-parsing the authored string, which for `fit+20%` is not
/// a number at all.
#[test]
fn a_fitted_image_records_the_size_it_realized_and_not_only_the_rule() {
    let facts = |image_bytes| BuildFacts {
        image_bytes,
        ..build_facts()
    };
    let mut build = sample_build();
    build.image.as_mut().unwrap().image_size = "fit+20%".parse().unwrap();

    let text = assembled(build, &sample_lock(), &facts(917_533_184))
        .to_toml_string()
        .unwrap();
    let parsed: toml::Value = toml::from_str(&text).unwrap();
    assert_eq!(parsed["image"]["image_size"].as_str(), Some("fit+20%"));
    assert_eq!(
        parsed["image"]["image_bytes"].as_integer(),
        Some(917_533_184),
        "the realized size is the build's, not a re-parsing of the rule:\n{text}"
    );
}

/// A lock pinning nothing but the rootfs — the shape behind a manifest whose every
/// optional section is absent. A distro-kernel board fetches no source at all, so
/// this is a real lock and not only a degenerate one.
fn bare_lock() -> Lock {
    Lock {
        rootfs: Some(RootfsPin {
            distro: "debian".into(),
            suite: "forky".into(),
            manifest: "asus-c201-forky.pkgs.lock".into(),
            manifest_sha256: None,
            source_date_epoch: 1_790_347_034,
        }),
        ..Default::default()
    }
}

/// The manifest is a wire format: `diff` and `sbom` answer questions about builds
/// they did not run by reading it back, and the document is documented as readable
/// by other programs. This pins both directions of that contract, so the writer
/// cannot drift into emitting something the reader rejects.
///
/// Both extremes are exercised. The full document catches a field that serializes
/// to a form it cannot be parsed from; the bare one catches the opposite failure —
/// a skipped absent field the reader would demand — which is what the `default` on
/// every `skip_serializing_if` field provides.
#[test]
fn a_rendered_manifest_parses_back_to_the_value_that_wrote_it() {
    let root = |manifest: &str, arch: &str| ProvisionedRootProvenance {
        suite: "forky".into(),
        architecture: arch.into(),
        manifest: manifest.into(),
        manifest_sha256: "f00d".into(),
        package_count: 312,
    };
    let mut lock = sample_lock();
    lock.extra_debs = vec![crate::model::ExtraDeb {
        url: Some("https://vendor.example/x_1_arm64.deb".into()),
        path: None,
        sha256: "aa".repeat(32),
        targets: vec![crate::model::ExtraDebTarget::Image],
    }];
    let full = assembled(
        sample_build(),
        &lock,
        &BuildFacts {
            builder_commit: Some("deadbeef1234"),
            builder_dirty: true,
            qemu: Some(QemuProvenance {
                resolved: Some("/usr/bin/qemu-aarch64-static".into()),
                interpreter: "/usr/bin/qemu-aarch64-static".into(),
                sha256: "d1".repeat(32),
                version: Some("qemu-aarch64 version 9.2.0".into()),
            }),
            build_sandbox: Some(root("media-accel-forky.sandbox.pkgs", "arm64")),
            cross_sandbox: Some(root("media-accel-forky.cross.pkgs", "amd64")),
            packaging_root: Some(root("media-accel-forky.packaging.pkgs", "amd64")),
            ..build_facts()
        },
    );
    let text = full.to_toml_string().unwrap();
    assert_eq!(
        ProvenanceManifest::from_toml_str(&text, "sample.provenance.toml").unwrap(),
        full
    );

    let bare = assembled(
        depthcharge_build(),
        &bare_lock(),
        &BuildFacts {
            archives: &[],
            ..build_facts()
        },
    );
    // The writer really does skip them; without that this half proves nothing.
    let text = bare.to_toml_string().unwrap();
    assert!(!text.contains("[blobs]"), "{text}");
    assert!(!text.contains("[gpu_firmware]"), "{text}");
    assert!(!text.contains("[[archives]]"), "{text}");
    assert_eq!(
        ProvenanceManifest::from_toml_str(&text, "bare.provenance.toml").unwrap(),
        bare
    );

    // A document that is not a manifest is reported with the file it was read from,
    // so the operator learns which path was wrong rather than only that a parse
    // failed.
    let err = ProvenanceManifest::from_toml_str("device = \"x\"\n", "elsewhere.toml").unwrap_err();
    assert!(err.to_string().contains("elsewhere.toml"), "{err}");
}

/// A Raspberry Pi's lock pins its GPU firmware and no rkbin blobs, and its manifest
/// records exactly that: the `gpu-firmware` source, a blob row for each file, and a
/// document that reads back to the value that wrote it.
#[test]
fn a_gpu_firmware_pin_is_recorded_and_parses_back() {
    let root = repo_root();
    let recipe = "raspberrypi-zero-w/forky";
    let build = crate::resolve_recipe(&root, recipe, &crate::Overrides::default()).unwrap();
    let lock = root
        .lock(&crate::BuildPoint::parse(recipe).unwrap())
        .unwrap();
    let facts = build_facts();
    let prov = assembled(build, &lock, &facts);
    let firmware = lock
        .gpu_firmware
        .as_ref()
        .expect("the recipe pins its GPU firmware");
    let row = source(&prov, "gpu-firmware");
    assert_eq!(row.pin.source.as_ref(), Some(&firmware.source));
    let files: Vec<String> = prov.blobs.iter().map(|b| b.pin()).collect();
    assert_eq!(files, firmware.files);

    let text = prov.to_toml_string().unwrap();
    assert!(text.contains("file = \"bootcode.bin\""), "{text}");
    assert!(!text.contains("rkbin"), "{text}");
    assert_eq!(
        ProvenanceManifest::from_toml_str(&text, "rpi.provenance.toml").unwrap(),
        prov
    );
}

/// The identity document is parsed by programs versioned independently of
/// boot2deb, so it round-trips for the same reason the manifest does.
#[test]
fn a_rendered_identity_parses_back_to_the_value_that_wrote_it() {
    let identity = identity_of(depthcharge_build(), &sample_lock());
    let text = identity.to_toml_string().unwrap();
    assert_eq!(
        SystemIdentity::from_toml_str(&text, "image.toml").unwrap(),
        identity
    );

    // A reader of this schema accepts a document a later boot2deb wrote: the
    // version says what it is, and a key this reader does not know is not an error.
    let extended = format!("{text}\n[future]\nkey = \"value\"\n");
    assert_eq!(
        SystemIdentity::from_toml_str(&extended, "image.toml").unwrap(),
        identity
    );
}

/// The pressed marker serializes as a `[pressed]` table and round-trips; an
/// un-pressed identity contains no trace of it, which is what lets a reader take
/// the table's absence as "this file is the canonical artifact".
#[test]
fn the_pressed_marker_is_part_of_the_identity_document() {
    let mut identity = identity_of(depthcharge_build(), &sample_lock());
    assert!(!identity.to_toml_string().unwrap().contains("[pressed]"));

    identity.pressed = Some(IdentityPressed {
        source: "asus-c201-forky".into(),
        fresh_identity: false,
        copies: vec!["/etc/site.conf".into()],
        debs: vec!["myapp_1.0_armhf.deb".into()],
        embedded_image: None,
    });
    let text = identity.to_toml_string().unwrap();
    assert!(text.contains("[pressed]"), "{text}");
    assert!(
        !text.contains("embedded_image"),
        "an absent addition kind is omitted, not null: {text}"
    );
    assert!(
        !text.contains("fresh_identity"),
        "the recipe's own identity is the unmarked case: {text}"
    );
    assert_eq!(
        SystemIdentity::from_toml_str(&text, "image.toml").unwrap(),
        identity
    );
}

/// A press that drew a fresh identity, and added nothing, still says so: the table is
/// what tells a reader the disk's identifiers are not the recipe's.
#[test]
fn a_fresh_identity_is_recorded_in_the_pressed_marker() {
    let mut identity = identity_of(depthcharge_build(), &sample_lock());
    identity.pressed = Some(IdentityPressed {
        source: "asus-c201-forky".into(),
        fresh_identity: true,
        copies: Vec::new(),
        debs: Vec::new(),
        embedded_image: None,
    });
    let text = identity.to_toml_string().unwrap();
    assert!(text.contains("fresh_identity = true"), "{text}");
    assert!(!text.contains("copies"), "{text}");
    assert_eq!(
        SystemIdentity::from_toml_str(&text, "image.toml").unwrap(),
        identity
    );
}

#[test]
fn assembles_and_serializes_to_toml() {
    let build = sample_build();
    let lock = sample_lock();
    let facts = BuildFacts {
        builder_commit: Some("cafef00dbabe"),
        config_commit: Some("0ddba11c0ffe"),
        config_dirty: true,
        qemu: Some(QemuProvenance {
            resolved: None,
            interpreter: "/usr/bin/qemu-aarch64-static".into(),
            sha256: "d1e8a70b5ccab1dc2f56bbf7e99f064a7ef7d3e7f0b9b26a20a4b0c7e5c0a911".into(),
            version: Some("qemu-aarch64 version 9.2.0 (Debian 1:9.2.0+ds-1)".into()),
        }),
        ..build_facts()
    };
    let prov = assembled(build, &lock, &facts);
    assert_eq!(prov.kernel.flavor, "mainline");
    assert_eq!(source(&prov, "kernel").pin.commit.as_deref(), Some("kc"));
    assert_eq!(source(&prov, "ffmpeg-rockchip").pin.reference, "8.1");
    assert_eq!(prov.rootfs.manifest_sha256, build_facts().manifest_sha256);
    assert_eq!(prov.rootfs.package_count, 2);
    assert_eq!(prov.toolchain.host_arch, "x86_64");
    assert!(prov.toolchain.cross);
    // The form of each pin is recorded offline. The sample's all use named refs, and the
    // FFmpeg patches' origin has none, because no build fetches it.
    for source in &prov.sources {
        let form = source
            .pin
            .kind
            .is_fetched_from_git()
            .then_some(PinForm::NamedRef);
        assert_eq!(source.form, form, "{:?}", source.pin.kind);
    }

    let text = prov.to_toml_string().unwrap();
    assert!(text.starts_with("# boot2deb provenance manifest"));
    // Every section is present and the join passed the pins through.
    for needle in [
        "[image]",
        "[kernel]",
        "[[sources]]",
        "[rootfs]",
        "[filesystem]",
        "[[blobs]]",
        "[toolchain]",
        "[built_with]",
        "[credentials]",
        "commit = \"kc\"",
        "form = \"named-ref\"",
        "manifest_sha256 = \"3f2a1b0c",
        "version = \"0.1.0\"",
    ] {
        assert!(
            text.contains(needle),
            "provenance TOML missing {needle}:\n{text}"
        );
    }
    // The emitted document is valid TOML (guards the section field ordering —
    // a scalar after a nested table would be a parse error).
    let parsed: toml::Value = toml::from_str(&text).unwrap();
    assert_eq!(
        parsed["image"]["features"][0].as_str(),
        Some("media-accel-rockchip")
    );
    // The builder stamp: an as-built record of which boot2deb produced the image.
    assert_eq!(parsed["built_with"]["version"].as_str(), Some("0.1.0"));
    assert_eq!(
        parsed["built_with"]["commit"].as_str(),
        Some("cafef00dbabe")
    );
    assert_eq!(parsed["built_with"]["dirty"].as_bool(), Some(false));
    // The config tree is the *other* half of the same question, and it is recorded
    // separately because it moves separately: this fixture builds a config tree that
    // is not the binary's own checkout, which is what an installed boot2deb does
    // every time.
    assert_eq!(
        parsed["built_with"]["config_commit"].as_str(),
        Some("0ddba11c0ffe")
    );
    assert_eq!(parsed["built_with"]["config_dirty"].as_bool(), Some(true));
    // The filesystem record: the on-disk contract the rootfs was formatted to, which
    // no source pin covers. Both of the formatter's pin documents survive the join
    // and the TOML round-trip whole — line breaks included, so each stays the
    // document the formatter emitted rather than a re-spelling of it.
    assert_eq!(parsed["filesystem"]["kind"].as_str(), Some("ext4"));
    assert_eq!(
        parsed["filesystem"]["policy_pin"].as_str(),
        Some(sample_filesystem().policy_pin.as_str())
    );
    assert_eq!(
        parsed["filesystem"]["reference_geometry_pin"].as_str(),
        Some(sample_filesystem().reference_geometry_pin.as_str())
    );
    // And each renders as a readable multi-line string rather than one line of
    // escapes, which is the whole reason they are worth recording verbatim.
    assert!(
        text.contains("policy_pin = \"\"\"\nferrosys-policy-pin 1\n"),
        "the policy pin document must render multi-line:\n{text}"
    );
    assert!(
        text.contains("reference_geometry_pin = \"\"\"\nferrosys-geometry-pin 1\n"),
        "the reference geometry pin document must render multi-line:\n{text}"
    );
    // The realized geometry is written to its own subtable, after the scalars above.
    assert_eq!(
        parsed["filesystem"]["geometry"]["total_blocks"].as_integer(),
        Some(520_187)
    );
    assert_eq!(
        parsed["filesystem"]["geometry"]["reserved_gdt_blocks"].as_integer(),
        Some(1023)
    );
    assert_eq!(
        parsed["filesystem"]["geometry"]["max_grow_blocks"].as_integer(),
        Some(2_147_483_648)
    );
    // No extra_debs in this build → the array-of-tables is omitted entirely.
    assert!(!text.contains("extra_debs"));
}

/// Each pin fetched from git is graded on its own, a `patches` checkout included. Such a
/// checkout is the pin likeliest to be a bare commit, because its commit is a local HEAD.
#[test]
fn every_fetched_pin_is_graded_by_the_form_of_its_ref() {
    let mut lock = full_lock();
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let bare = |pin: &mut PatchesPin| {
        pin.reference = commit.into();
        pin.commit = commit.into();
    };
    bare(lock.uboot_patches.as_mut().unwrap());
    bare(lock.apps[0].patches.as_mut().unwrap());
    let prov = manifest_of(&lock);
    for (label, form) in [
        ("patches", Some(PinForm::NamedRef)),
        ("u-boot-patches", Some(PinForm::BareCommit)),
        ("tf-a", Some(PinForm::NamedRef)),
        ("gpu-firmware", Some(PinForm::NamedRef)),
        ("app:jellyfin", Some(PinForm::NamedRef)),
        ("app:jellyfin:packaging", Some(PinForm::NamedRef)),
        ("app:jellyfin:patches", Some(PinForm::BareCommit)),
        ("app:jellyfin:sdk", None),
        ("app:jellyfin:nuget", None),
    ] {
        assert_eq!(source(&prov, label).form, form, "{label}");
    }
}

/// `[credentials]` is the whole answer to "who can reach this image" short of the
/// secret itself: the account, what `sudo` costs, and every authorized key. Under
/// `nopasswd` the generated password is root, and a key holder needs no password at
/// all, so the account alone would understate the access an image grants.
#[test]
fn credentials_record_the_whole_access_picture() {
    const KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBl5Nn9dY/aLK4WVQ5c4tYlYCkkC1J3Ry+d0nc3TgtDe operator@workstation";
    let build = crate::resolve_recipe(
        &repo_root(),
        "turing-rk1/forky",
        &crate::Overrides {
            sudo: Some(crate::model::SudoPolicy::Password),
            ssh_authorized_keys: Some(vec![KEY.to_string()]),
            ..Default::default()
        },
    )
    .unwrap();
    let facts = build_facts();
    let prov = assembled(build.clone(), &sample_lock(), &facts);
    assert_eq!(prov.credentials.sudo, "password");
    assert_eq!(prov.credentials.authorized_keys, vec![KEY]);

    let text = prov.to_toml_string().unwrap();
    assert!(text.contains("sudo = \"password\""), "{text}");
    assert!(
        text.contains(KEY),
        "the authorized key is recorded:\n{text}"
    );
    // Still valid TOML with a string array inside `[credentials]`.
    let parsed: toml::Value = toml::from_str(&text).unwrap();
    assert_eq!(
        parsed["credentials"]["authorized_keys"][0].as_str(),
        Some(KEY)
    );

    // The *on-disk* identity staged into the image must still contain none of this.
    // A key is not a secret, but `/etc/boot2deb/image.toml` is readable by anyone
    // holding the disk, and an image that inventories its own access rules hands a
    // reader the list of accounts to go after.
    let identity = identity_of(build, &sample_lock()).to_toml_string().unwrap();
    assert!(
        !identity.contains(KEY),
        "identity leaked a key:\n{identity}"
    );
    assert!(!identity.contains("authorized_keys"));
    assert!(!identity.contains("sudo"));
}

/// A supplied password is recorded by its source, its expiry and its hash's
/// fingerprint. The hash stays in the operator's config: neither the manifest nor the
/// on-device identity contains it, and the note says there is no credentials file.
#[test]
fn a_supplied_password_is_recorded_by_fingerprint_and_never_by_hash() {
    const HASH: &str = "$y$j9T$gvKlIol.znHQIkCtXFT1S0$.30Z0ypfuSvsVWCFep4UYIalkRvfBr.AlJ7HbK6P8a3";
    let build = crate::resolve_recipe(
        &repo_root(),
        "turing-rk1/forky",
        &crate::Overrides {
            first_boot_password: Some(crate::model::PasswordSourceKind::Supplied),
            first_boot_password_hash: Some(HASH.to_string()),
            first_boot_password_expire: Some(false),
            ..Default::default()
        },
    )
    .unwrap();
    let fingerprint = crate::crypthash::CryptHash::parse(HASH)
        .unwrap()
        .fingerprint();
    let facts = build_facts();
    let prov = assembled(build.clone(), &sample_lock(), &facts);
    let creds = &prov.credentials;
    assert_eq!(
        creds.password_source,
        crate::model::PasswordSourceKind::Supplied
    );
    assert!(!creds.expires);
    assert_eq!(
        creds.hash_fingerprint.as_deref(),
        Some(fingerprint.as_str())
    );
    assert!(creds.note.contains("supplied"), "{}", creds.note);
    assert!(creds.note.contains("does not expire"), "{}", creds.note);
    assert_eq!(
        creds.password_record(),
        build.image.as_ref().unwrap().first_boot_password.record()
    );

    let text = prov.to_toml_string().unwrap();
    assert!(!text.contains(HASH), "{text}");
    assert!(
        !text.contains("gvKlIol.znHQIkCtXFT1S0"),
        "the salt leaked:\n{text}"
    );
    assert!(!text.contains("password ="), "{text}");
    assert!(text.contains("password_source = \"supplied\""), "{text}");
    assert!(text.contains(&fingerprint), "{text}");
    assert_eq!(
        &ProvenanceManifest::from_toml_str(&text, "m.toml")
            .unwrap()
            .credentials,
        creds
    );

    let identity = identity_of(build, &sample_lock()).to_toml_string().unwrap();
    assert!(!identity.contains(HASH), "{identity}");
    assert!(!identity.contains(&fingerprint), "{identity}");
}

#[test]
fn extra_debs_are_joined_and_serialize_after_the_tables() {
    let build = sample_build();
    let mut lock = sample_lock();
    lock.extra_debs = vec![crate::model::ExtraDeb {
        url: Some("https://vendor.example/x_1_arm64.deb".into()),
        path: None,
        sha256: "aa".repeat(32), // a well-formed 64-char hex pin
        targets: vec![crate::model::ExtraDebTarget::Image],
    }];
    let facts = BuildFacts {
        qemu: Some(QemuProvenance {
            resolved: None,
            interpreter: "/usr/bin/qemu-aarch64-static".into(),
            sha256: "d1e8a70b5ccab1dc2f56bbf7e99f064a7ef7d3e7f0b9b26a20a4b0c7e5c0a911".into(),
            version: Some("qemu-aarch64 version 9.2.0 (Debian 1:9.2.0+ds-1)".into()),
        }),
        builder_commit: None,
        ..build_facts()
    };
    let prov = assembled(build, &lock, &facts);
    assert_eq!(prov.extra_debs.len(), 1);
    let text = prov.to_toml_string().unwrap();
    // The array of tables serializes, and the whole document is still valid TOML: the
    // trailing `[[extra_debs]]` does not swallow the `[credentials]` table before it.
    assert!(text.contains("[[extra_debs]]"));
    let parsed: toml::Value = toml::from_str(&text).unwrap();
    assert_eq!(parsed["credentials"]["user"].as_str(), Some("debian"));
    assert_eq!(
        parsed["extra_debs"][0]["sha256"].as_str().unwrap().len(),
        64
    );
    // A build outside a git checkout stamps its version but omits the commit
    // entirely (not an empty string a reader would have to special-case).
    assert_eq!(parsed["built_with"]["version"].as_str(), Some("0.1.0"));
    assert!(
        parsed["built_with"].get("commit").is_none(),
        "no commit for a non-git build"
    );
}

/// The sandbox profile is one fact split across the table/array-of-tables boundary,
/// so both halves have to land, in the right order, with every mount kind's optional
/// fields present or absent as the kind dictates.
#[test]
fn the_sandbox_profile_is_recorded_on_both_sides_of_the_table_boundary() {
    let facts = BuildFacts {
        qemu: Some(QemuProvenance {
            resolved: None,
            interpreter: "/usr/bin/qemu-aarch64-static".into(),
            sha256: "d1e8a70b5ccab1dc2f56bbf7e99f064a7ef7d3e7f0b9b26a20a4b0c7e5c0a911".into(),
            version: Some("qemu-aarch64 version 9.2.0 (Debian 1:9.2.0+ds-1)".into()),
        }),
        ..build_facts()
    };
    let text = assembled(sample_build(), &sample_lock(), &facts)
        .to_toml_string()
        .unwrap();

    // `[sandbox_env]` is a table, so it must precede the mount rows or they would
    // land inside it.
    let env_table = text.find("[sandbox_env]").expect("the env table");
    assert!(env_table < text.find("[[sandbox_mounts]]").expect("the mount rows"));

    let parsed: toml::Value = toml::from_str(&text).unwrap();
    // The network filter's refusals are rows of `[sandbox]` itself, and a refusal
    // whatever its arguments states no argument rather than an empty one.
    let refusals = parsed["sandbox"]["network_filter"].as_array().unwrap();
    assert_eq!(refusals.len(), 3);
    assert_eq!(refusals[0]["first_argument"].as_integer(), Some(40));
    assert!(refusals[0].get("second_argument").is_none());
    assert_eq!(
        refusals[1]["second_argument"].as_integer(),
        Some(0x4008_af60)
    );
    for argument in ["first_argument", "second_argument", "third_argument"] {
        assert!(refusals[2].get(argument).is_none(), "{argument}");
    }
    assert_eq!(refusals[2]["errno"].as_integer(), Some(38));
    // The environment is the whole of what a compile sees, declared by boot2deb
    // rather than composed over the sandbox library's base.
    let env = parsed["sandbox_env"].as_table().unwrap();
    assert_eq!(env.len(), 5);
    assert_eq!(env["LC_ALL"].as_str(), Some("C.UTF-8"));
    assert_eq!(env["PATH"].as_str(), Some("/usr/sbin:/usr/bin:/sbin:/bin"));

    // The mounts keep the order the sandbox establishes them in — a set would lose
    // the fact that `/dev` is a tmpfs the device nodes are then bound into.
    let mounts = parsed["sandbox_mounts"].as_array().unwrap();
    assert_eq!(mounts.len(), 4);
    assert_eq!(mounts[0]["kind"].as_str(), Some("procfs"));
    assert_eq!(mounts[1]["target"].as_str(), Some("/dev"));
    assert_eq!(mounts[1]["flags"].as_str(), Some("0x00000002"));
    assert_eq!(mounts[1]["options"].as_str(), Some("mode=0755"));
    // A bind records its host source and its read-only posture; a symlink records what
    // it points at and has no posture at all.
    assert_eq!(mounts[2]["source"].as_str(), Some("/dev/null"));
    assert_eq!(mounts[2]["read_only"].as_bool(), Some(false));
    assert_eq!(mounts[3]["source"].as_str(), Some("pts/ptmx"));
    assert!(
        mounts[3].get("read_only").is_none(),
        "a symlink is not remounted"
    );
    // A field the kind does not have is absent, not empty — so a reader never has to
    // tell "no flags" apart from "flags 0".
    assert!(
        mounts[0].get("flags").is_none(),
        "procfs passes no flag word"
    );
    assert!(
        mounts[0].get("options").is_none(),
        "procfs passes no data string"
    );
}

/// The compiling toolchain is recorded beside the compiled result, and only where
/// there was one: a build that compiles no target `.deb`s stands up no sandbox, and
/// an empty section would claim a base that never existed.
#[test]
fn the_build_sandbox_is_recorded_when_one_compiled_the_build() {
    let facts = |build_sandbox| BuildFacts {
        build_sandbox,
        ..build_facts()
    };
    let render = |bs| {
        assembled(sample_build(), &sample_lock(), &facts(bs))
            .to_toml_string()
            .unwrap()
    };

    let text = render(Some(ProvisionedRootProvenance {
        suite: "forky".into(),
        architecture: "arm64".into(),
        manifest: "media-accel-forky.sandbox.pkgs".into(),
        manifest_sha256: "f00d".into(),
        package_count: 312,
    }));
    let parsed: toml::Value = toml::from_str(&text).unwrap();
    let bs = parsed["build_sandbox"].as_table().unwrap();
    // The base is bootstrapped for the *target's* arch, not the host's: it compiles
    // the `.deb`s the image installs.
    assert_eq!(bs["architecture"].as_str(), Some("arm64"));
    assert_eq!(bs["package_count"].as_integer(), Some(312));
    assert_eq!(
        bs["manifest"].as_str(),
        Some("media-accel-forky.sandbox.pkgs")
    );

    // A table, so it must precede every array-of-tables — and it is distinct from
    // `[rootfs]`, which records what the image contains rather than what built it.
    let section = text.find("[build_sandbox]").expect("the section");
    assert!(section < text.find("[[").expect("an array-of-tables"));
    assert_ne!(
        bs["manifest"].as_str(),
        parsed["rootfs"]["manifest"].as_str()
    );

    // Absent, not empty, where no sandbox was stood up.
    let none = render(None);
    assert!(!none.contains("[build_sandbox]"), "{none}");
    assert!(toml::from_str::<toml::Value>(&none)
        .unwrap()
        .get("build_sandbox")
        .is_none());
}

/// The root that *archived* the build's `.deb`s is recorded the same way the one
/// that compiled them is, and the two are told apart by what they say rather than by
/// which section they sit in.
///
/// They share a shape, so the risk is that a reader — or a later change — treats
/// them as interchangeable. They are not: this one is host-arch and its suite need
/// not be the image's, both of which show up here.
#[test]
fn the_packaging_root_is_recorded_apart_from_the_sandbox_that_compiled() {
    let facts = |build_sandbox, packaging_root| BuildFacts {
        build_sandbox,
        packaging_root,
        ..build_facts()
    };
    let render = |bs, pr| {
        assembled(sample_build(), &sample_lock(), &facts(bs, pr))
            .to_toml_string()
            .unwrap()
    };
    let root = |arch: &str, suite: &str, manifest: &str| ProvisionedRootProvenance {
        suite: suite.into(),
        architecture: arch.into(),
        manifest: manifest.into(),
        manifest_sha256: "f00d".into(),
        package_count: 77,
    };

    let text = render(
        Some(root("arm64", "forky", "x.sandbox.pkgs")),
        // A bootloader-only build's packaging suite is the device's default, which
        // need not be the image suite beside it — so the two sections can legitimately
        // disagree, and a reader has to be able to see that they do.
        Some(root("amd64", "trixie", "x.packaging.pkgs")),
    );
    let parsed: toml::Value = toml::from_str(&text).unwrap();
    let pr = parsed["packaging_root"].as_table().unwrap();
    // Host-arch, because archiving a staged tree is architecture-independent work
    // and runs natively. This is the field the two roots differ on by construction.
    assert_eq!(pr["architecture"].as_str(), Some("amd64"));
    assert_eq!(pr["suite"].as_str(), Some("trixie"));
    assert_eq!(pr["manifest"].as_str(), Some("x.packaging.pkgs"));
    assert_ne!(
        pr["manifest"].as_str(),
        parsed["build_sandbox"]["manifest"].as_str(),
        "the two roots must publish separate manifests"
    );
    // Both are tables, so both must still precede every array-of-tables.
    let arrays = text.find("[[").expect("an array-of-tables");
    assert!(text.find("[packaging_root]").expect("the section") < arrays);
    assert!(text.find("[build_sandbox]").expect("the section") < arrays);

    // Each is absent on its own terms: a build can archive without compiling (a
    // bootloader-only deliverable) and compile without archiving (every u-boot and
    // kmod artifact restored from the cache).
    let archived_only = render(None, Some(root("amd64", "forky", "x.packaging.pkgs")));
    assert!(!archived_only.contains("[build_sandbox]"));
    assert!(archived_only.contains("[packaging_root]"));
    let compiled_only = render(Some(root("arm64", "forky", "x.sandbox.pkgs")), None);
    assert!(compiled_only.contains("[build_sandbox]"));
    assert!(!compiled_only.contains("[packaging_root]"));
    let neither = render(None, None);
    assert!(!neither.contains("[build_sandbox]"));
    assert!(!neither.contains("[packaging_root]"));
    toml::from_str::<toml::Value>(&neither).expect("still valid TOML with both absent");
}

/// `[cross_sandbox]` records the root that compiled the kernel, and does so on its own
/// terms — present or absent independently of the other two.
///
/// The case worth asserting is the asymmetric one, because it is the common one: a
/// board that compiles a kernel and no media-accel packages publishes a
/// `[cross_sandbox]` and no `[build_sandbox]`, so a reader must not take either
/// section's presence as standing in for the other's.
#[test]
fn the_cross_root_is_recorded_apart_from_the_target_arch_sandbox() {
    let facts = |cross_sandbox, build_sandbox| BuildFacts {
        cross_sandbox,
        build_sandbox,
        ..build_facts()
    };
    let render = |cs, bs| {
        assembled(sample_build(), &sample_lock(), &facts(cs, bs))
            .to_toml_string()
            .unwrap()
    };
    let root = |arch: &str, manifest: &str| ProvisionedRootProvenance {
        suite: "forky".into(),
        architecture: arch.into(),
        manifest: manifest.into(),
        manifest_sha256: "f00d".into(),
        package_count: 168,
    };

    // A kernel-compiling board with no accel stack: the cross root alone.
    let kernel_only = render(Some(root("amd64", "x.cross.pkgs")), None);
    assert!(!kernel_only.contains("[build_sandbox]"));
    let parsed: toml::Value = toml::from_str(&kernel_only).unwrap();
    let cs = parsed["cross_sandbox"].as_table().unwrap();
    // The host's arch, beside a `[rootfs]` recording the target's: the cross root
    // emits the target's objects but is not provisioned at its architecture, and
    // that distinction is the whole reason the compile is not emulated.
    assert_eq!(cs["architecture"].as_str(), Some("amd64"));
    assert_eq!(cs["manifest"].as_str(), Some("x.cross.pkgs"));
    assert!(kernel_only.find("[cross_sandbox]") < kernel_only.find("[["));

    // And both together, each keeping its own architecture and manifest — the two
    // compile roots of a build that has a kernel *and* an accel stack.
    let both = render(
        Some(root("amd64", "x.cross.pkgs")),
        Some(root("arm64", "x.sandbox.pkgs")),
    );
    let parsed: toml::Value = toml::from_str(&both).unwrap();
    assert_eq!(
        parsed["cross_sandbox"]["architecture"].as_str(),
        Some("amd64")
    );
    assert_eq!(
        parsed["build_sandbox"]["architecture"].as_str(),
        Some("arm64")
    );
    assert_ne!(
        parsed["cross_sandbox"]["manifest"].as_str(),
        parsed["build_sandbox"]["manifest"].as_str(),
        "the two compile roots must publish separate manifests"
    );

    // Absent for a board that installs Debian's kernel and boots its own firmware,
    // which compiles neither of the two.
    assert!(!render(None, None).contains("[cross_sandbox]"));
}

/// The provisioning library's version is a coordinate of its own, recorded even
/// where the builder has no commit — which is exactly the case that cannot reach it
/// through a lock file instead.
#[test]
fn the_provisioner_version_is_recorded_beside_a_builder_that_has_no_commit() {
    let stamp = BuiltWithProvenance {
        version: "0.4.2".to_string(),
        commit: None,
        dirty: false,
        config_commit: None,
        config_dirty: false,
        ferroday_cage: "0.4.4".to_string(),
    };
    let text = toml::to_string(&stamp).expect("the stamp serializes");
    assert!(text.contains("ferroday_cage = \"0.4.4\""), "{text}");
    // The builder's own version is not it, so a reader cannot take one for the
    // other — the point of recording both.
    assert!(text.contains("version = \"0.4.2\""), "{text}");
    assert_eq!(
        toml::from_str::<BuiltWithProvenance>(&text).expect("and reads back"),
        stamp
    );
}
