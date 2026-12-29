//! Fixtures the tests of all three crates share: a lock, the build it pins, the facts of a
//! run, and the records made from them.
//!
//! Built for this crate's own tests and behind the `testsupport` feature, which the other
//! crates enable among their dev-dependencies alone.

use crate::lock::*;
use crate::model::{ImageBuild, ResolvedBuild, ResolvedImage};
use crate::provenance::*;
use crate::ConfigRoot;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// The directory of the shipped config tree, two levels above this crate.
pub fn repo_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("the crate sits two levels under the config root")
        .to_path_buf()
}

/// The shipped config tree.
pub fn repo_root() -> ConfigRoot {
    ConfigRoot::new(repo_dir())
}

/// Make `dest` a config root whose recipes a test can edit. It has a copy of the shipped
/// `recipes/` and a symlink to each other entry of the shipped tree.
///
/// What a build, cargo or git writes in the tree is left out, so a test neither reads the
/// developer's nor touches it.
pub fn link_config_tree(dest: &Path) -> ConfigRoot {
    let entries = |dir: &Path| {
        let entries = std::fs::read_dir(dir).expect("the tree is readable");
        entries.map(|e| e.expect("the entry is readable").path())
    };
    let name = |path: &Path| path.file_name().expect("an entry has a name").to_owned();
    for shipped in entries(&repo_dir()) {
        let own = ["build", "cache", "target", ".git"];
        if own.iter().any(|n| name(&shipped) == *n) {
            continue;
        }
        let link = dest.join(name(&shipped));
        if name(&shipped) != "recipes" {
            std::os::unix::fs::symlink(&shipped, link).expect("the root is writable");
            continue;
        }
        for device in entries(&shipped).filter(|d| d.is_dir()) {
            let dir = link.join(name(&device));
            std::fs::create_dir_all(&dir).expect("the root is writable");
            for file in entries(&device) {
                std::fs::copy(&file, dir.join(name(&file))).expect("the root is writable");
            }
        }
    }
    ConfigRoot::new(dest)
}

/// The image half of a fixture build.
pub fn image_of(build: &ResolvedBuild) -> &ResolvedImage {
    pair_of(build).image
}

/// A fixture build as the [`ImageBuild`] pair the image stages take.
pub fn pair_of(build: &ResolvedBuild) -> ImageBuild<'_> {
    build
        .as_image()
        .expect("the fixture resolves an image deliverable")
}

/// `pin` as the pin of the tree `name`, whose packages are at their first revision.
pub fn named_pin(name: &str, pin: GitPin) -> PackagePin {
    PackagePin {
        name: name.into(),
        source: pin.source,
        reference: pin.reference,
        commit: pin.commit,
        revision: 1,
        inputs_sha256: "0".repeat(64),
        patches: None,
    }
}

/// The patches a tree is built with: `series`, which come to the digest `hex` repeated to
/// a sha256's length. A short distinct `hex` says which digest an assertion found.
pub fn applied(series: &[&str], hex: &str) -> AppliedSeries {
    AppliedSeries {
        series: series.iter().map(|s| s.to_string()).collect(),
        sha256: hex.repeat(64 / hex.len()),
    }
}

/// A lock of the sample build with the tables its boot chain and media stack pin. Each
/// value is short and distinct, so an assertion can say which pin it expects. They are not
/// the shapes a parsed lock enforces.
pub fn sample_lock() -> Lock {
    let git = |r: &str, c: &str| GitPin {
        source: "s".into(),
        reference: r.into(),
        commit: c.into(),
    };
    Lock {
        kernel: Some(KernelPin {
            id: "rk3588-mainline-7.1".into(),
            source: "ks".into(),
            reference: "v7.1.1".into(),
            commit: "kc".into(),
            revision: 1,
            config_sha256: "d".repeat(64),
            patches: Some(applied(&["rk3588-accel"], "a1")),
        }),
        patches: Some(GitPin {
            source: "https://example.invalid/patches.git".into(),
            reference: "main".into(),
            commit: "pc".into(),
        }),
        uboot: Some(UbootPin {
            source: "us".into(),
            reference: "v2026.04".into(),
            commit: "uc".into(),
            revision: 1,
            config_sha256: "9".repeat(64),
            patches: None,
        }),
        userspace: vec![
            PackagePin {
                patches: Some(applied(&["rk3588-accel"], "a2")),
                ..named_pin("mpp", git("mainline-cma-fix", "mc"))
            },
            named_pin("librga", git("master", "rc")),
            named_pin("libmali", git("master", "lc")),
        ],
        ffmpeg: Some(FfmpegPins {
            revision: 1,
            inputs_sha256: "0".repeat(64),
            patches: Some(applied(&["rk3588-accel"], "a3")),
            base: git("v4l2-request-n8.1", "fbc"),
            rockchip: Some(git("8.1", "frc")),
        }),
        rootfs: Some(RootfsPin {
            distro: "debian".into(),
            suite: "forky".into(),
            manifest_sha256: Some("mh".into()),
            source_date_epoch: 1_790_347_034,
        }),
        blobs: Some(BlobsPin {
            source: "https://example.invalid/rkbin.git".into(),
            reference: "master".into(),
            commit: "c".repeat(40),
            atf: Some("atf@sha256:0".into()),
            tpl: Some("tpl@sha256:1".into()),
            bl32: None,
        }),
        ..Default::default()
    }
}

/// The checks a build runs on a host that has `e2fsprogs`, which is both of them.
pub fn sample_verified_with() -> Vec<String> {
    vec!["ferrosys-scan".to_string(), "e2fsck".to_string()]
}

/// The archive rows as the rootfs stage reports them: the signed primary mirror and the
/// build's own pool. Every real build has the pair. One row has a URL and a verified
/// signature, and the other has neither.
///
/// The keys are real ones: the primary key of `Debian Archive Automatic Signing Key`, and
/// the subkey that made the signature.
pub fn sample_archives() -> Vec<ArchiveProvenance> {
    vec![
        ArchiveProvenance {
            index: 0,
            mirror: Some("https://deb.debian.org/debian".into()),
            local: false,
            apt_source: None,
            suite: "forky".into(),
            components: vec!["main".into(), "non-free-firmware".into()],
            release_sha256: "a".repeat(64),
            date: Some("Sun, 02 Aug 2026 08:12:34 UTC".into()),
            valid_until: Some("Sun, 09 Aug 2026 08:12:34 UTC".into()),
            signed_by: vec!["B8B80B5B623EAB6AD8775C45B7C5D7D6350947F8".into()],
            signing_key: vec!["4CB50190207B4758A3F73A796ED0E7B82643E131".into()],
        },
        ArchiveProvenance {
            index: 1,
            mirror: None,
            local: true,
            apt_source: None,
            suite: "forky".into(),
            components: vec!["main".into()],
            release_sha256: "b".repeat(64),
            date: Some("Sun, 02 Aug 2026 08:12:34 UTC".into()),
            valid_until: None,
            signed_by: Vec::new(),
            signing_key: Vec::new(),
        },
    ]
}

/// The filesystem record as the image stage reports it: the engine's real pin documents
/// and a real image's geometry. Both pins are multi-line, which decides how the manifest
/// writes them.
pub fn sample_filesystem() -> FilesystemProvenance {
    FilesystemProvenance {
        kind: "ext4".into(),
        policy_pin: "ferrosys-policy-pin 1\n\
              compat 0x0000003c has_journal ext_attr resize_inode dir_index\n\
              block_size 4096\n\
              inode_size 256\n\
              grow max\n\
              errors remount-ro\n"
            .into(),
        reference_geometry_pin: "ferrosys-geometry-pin 1\n\
              block_size 4096\n\
              total_blocks 1048576\n\
              journal_blocks 16384\n"
            .into(),
        geometry: FilesystemGeometry {
            block_size: 4096,
            total_blocks: 520_187,
            total_inodes: 130_048,
            blocks_per_group: 32768,
            inodes_per_group: 8128,
            group_count: 16,
            first_data_block: 0,
            flex_bg_size: 16,
            gdt_blocks: 1,
            reserved_gdt_blocks: 1023,
            inode_table_blocks: 508,
            reserved_blocks: 5201,
            max_grow_blocks: 2_147_483_648,
        },
    }
}

/// The sandbox profile as the engine resolves it, with one mount of each shape. There is
/// a bind from the host, a symlink, a tmpfs with options, and a mount with none.
///
/// The posture is the real one. boot2deb selects no hardening feature and applies no
/// resource limit, so a build records `unavailable` and an empty list.
pub fn sample_sandbox() -> SandboxProvenance {
    let mount = |kind: &str, target: &str| SandboxMount {
        kind: kind.into(),
        target: target.into(),
        source: None,
        fstype: None,
        flags: None,
        options: None,
        read_only: None,
    };
    SandboxProvenance {
        posture: SandboxPosture {
            root: "plain".into(),
            identity: "single".into(),
            network: "isolated".into(),
            hostname: "boot2deb".into(),
            pid_namespace: true,
            no_new_privileges: false,
            run_as: None,
            streams: SandboxStreams {
                stdin: "null".into(),
                stdout: "inherit".into(),
                stderr: "inherit".into(),
            },
            hardening: "unavailable".into(),
            seccomp_instructions: None,
            keep_capabilities: None,
            rlimits: Vec::new(),
            landlock_fs: Vec::new(),
            landlock_net: Vec::new(),
            landlock_scope: None,
            landlock_abi: None,
            // A vsock socket refused by its address family, a vhost-vsock device
            // refused by its `ioctl` request, and an io_uring refused whatever its
            // arguments.
            network_filter: vec![
                SandboxSyscallRefusal {
                    syscall: "socket".into(),
                    first_argument: Some(40),
                    second_argument: None,
                    third_argument: None,
                    errno: 97,
                },
                SandboxSyscallRefusal {
                    syscall: "ioctl".into(),
                    first_argument: None,
                    second_argument: Some(0x4008_af60),
                    third_argument: None,
                    errno: 25,
                },
                SandboxSyscallRefusal {
                    syscall: "io_uring_setup".into(),
                    first_argument: None,
                    second_argument: None,
                    third_argument: None,
                    errno: 38,
                },
            ],
        },
        env: [
            ("PATH", "/usr/sbin:/usr/bin:/sbin:/bin"),
            ("HOME", "/root"),
            ("LC_ALL", "C.UTF-8"),
            ("TZ", "UTC"),
            ("DEBIAN_FRONTEND", "noninteractive"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect(),
        mounts: vec![
            mount("procfs", "/proc"),
            SandboxMount {
                flags: Some("0x00000002".into()),
                options: Some("mode=0755".into()),
                ..mount("tmpfs", "/dev")
            },
            SandboxMount {
                source: Some("/dev/null".into()),
                read_only: Some(false),
                ..mount("bind", "/dev/null")
            },
            SandboxMount {
                source: Some("pts/ptmx".into()),
                ..mount("symlink", "/dev/ptmx")
            },
        ],
    }
}

/// The resolved build the sample lock and facts belong to, from the shipped config tree.
pub fn sample_build() -> ResolvedBuild {
    crate::resolve_recipe(
        &repo_root(),
        "turing-rk1/media-accel-forky",
        &crate::Overrides::default(),
    )
    .unwrap()
}

/// The facts of a cross build on an amd64 host, over the sample archives, filesystem and
/// sandbox. A test sets the fields it is about.
pub fn build_facts() -> BuildFacts<'static> {
    static ARCHIVES: LazyLock<Vec<ArchiveProvenance>> = LazyLock::new(sample_archives);
    static VERIFIED: LazyLock<Vec<String>> = LazyLock::new(sample_verified_with);
    BuildFacts {
        restored_nodes: &[],
        outputs: &[],
        host_arch: "x86_64",
        cross: true,
        manifest_sha256: "3f2a1b0c9d8e7f6a5b4c3d2e1f0a9b8c7d6e5f4a3b2c1d0e9f8a7b6c5d4e3f2a",
        package_count: 2,
        manifest: "sample.pkgs.lock",
        plan: "sample.plan",
        image_bytes: 2 << 30,
        plan_sha256: "beef",
        archives: &ARCHIVES,
        user: "debian",
        builder_version: "0.1.0",
        cage_version: "0.4.4",
        builder_commit: Some("abc1234"),
        builder_dirty: false,
        config_commit: None,
        config_dirty: false,
        filesystem: sample_filesystem(),
        rootfs_verified_with: &VERIFIED,
        qemu: None,
        jobs: 8,
        sandbox: sample_sandbox(),
        build_sandbox: None,
        cross_sandbox: None,
        packaging_root: None,
    }
}

/// [`assemble`] over an owned fixture build, so a test writes one expression rather
/// than binding the build to keep its image half alive.
pub fn assembled(build: ResolvedBuild, lock: &Lock, facts: &BuildFacts) -> ProvenanceManifest {
    assemble(
        build.as_image().expect("the fixture builds an image"),
        lock,
        facts,
    )
}

/// [`system_identity`] over an owned fixture build, for the same reason.
pub fn identity_of(build: ResolvedBuild, lock: &Lock) -> SystemIdentity {
    system_identity(build.as_image().expect("the fixture builds an image"), lock)
}

/// A depthcharge build, whose boot method has a board profile.
pub fn depthcharge_build() -> ResolvedBuild {
    crate::resolve_recipe(
        &repo_root(),
        "asus-c201/forky",
        &crate::Overrides::default(),
    )
    .unwrap()
}

/// The two shapes a restored row takes: a step that compiled nothing, and one that
/// compiled a part of what it published.
pub fn sample_restored_nodes() -> Vec<RestoredNode> {
    vec![
        RestoredNode {
            step: "uboot".into(),
            outcome: "restored".into(),
        },
        RestoredNode {
            step: "userspace".into(),
            outcome: "partly restored".into(),
        },
    ]
}

/// A lock with every table a lock can contain, each with values of its own. A reader that
/// drops a pin then fails an assertion. The kernel is the one the sample build resolves to.
pub fn full_lock() -> Lock {
    let mut lock = sample_lock();
    lock.kernel.as_mut().unwrap().id = image_of(&sample_build()).kernel.id().to_string();
    lock.uboot.as_mut().unwrap().patches =
        Some(applied(&["rk3588-uboot-fixes", "turing-rk1-uboot"], "a4"));
    lock.tfa = Some(GitPin {
        source: "https://example.invalid/tf-a.git".into(),
        reference: "v2.16.0".into(),
        commit: "tc".into(),
    });
    lock.kmods = vec![PackagePin {
        name: "rga3".into(),
        source: "https://example.invalid/rga3.git".into(),
        reference: "main".into(),
        commit: "kmc".into(),
        revision: 1,
        inputs_sha256: "0".repeat(64),
        patches: None,
    }];
    lock.apps = vec![AppPin {
        name: "jellyfin".into(),
        source: "https://example.invalid/jellyfin.git".into(),
        reference: "v12.4".into(),
        commit: "jc".into(),
        revision: 1,
        inputs_sha256: "0".repeat(64),
        patches: Some(applied(&["jellyfin"], "a5")),
        dotnet: Some(DotnetPins {
            packaging: GitPin {
                source: "https://example.invalid/jellyfin-packaging.git".into(),
                reference: "v12.4-1".into(),
                commit: "jkc".into(),
            },
            sdk: crate::model::DotnetSdk {
                version: "10.0.401".into(),
                sha512: [("amd64".to_string(), "a".repeat(128))].into(),
            },
            nuget: NugetPin {
                manifest: "x.jellyfin.nuget.lock".into(),
                manifest_sha256: "e".repeat(64),
            },
        }),
    }];
    lock.gpu_firmware = Some(GpuFirmwarePin {
        source: "https://example.invalid/firmware.git".into(),
        reference: "1.20260915".into(),
        commit: "gc".into(),
        files: vec!["start.elf@sha256:2".into()],
    });
    lock.extra_debs = vec![crate::model::ExtraDeb {
        url: Some("https://vendor.example/foo_1.2_arm64.deb".into()),
        path: None,
        sha256: "cc".repeat(32),
        targets: vec![crate::model::ExtraDebTarget::Image],
    }];
    lock.snapshot = Some(SnapshotPin {
        timestamp: "20260628T083000Z".into(),
        mode: SnapshotMode::Off,
    });
    lock
}

/// The manifest a build of a media-accel lock with one extra package writes.
///
/// A document rendered from a manifest is then tested against one that [`assemble`]
/// produces. The manifest contains every section a renderer has a branch for.
pub fn sample_manifest() -> ProvenanceManifest {
    manifest_of(&Lock {
        extra_debs: vec![crate::model::ExtraDeb {
            url: Some("https://vendor.example/foo_1.2_arm64.deb".into()),
            path: None,
            sha256: "cc".repeat(32),
            targets: vec![crate::model::ExtraDebTarget::Image],
        }],
        ..sample_lock()
    })
}

/// The manifest a build of `lock` writes, with two of its steps restored.
pub fn manifest_of(lock: &Lock) -> ProvenanceManifest {
    assembled(
        sample_build(),
        lock,
        &BuildFacts {
            restored_nodes: &sample_restored_nodes(),
            ..build_facts()
        },
    )
}
