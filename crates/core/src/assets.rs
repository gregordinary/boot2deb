//! Where the files a build reads from the config tree are.
//!
//! A layer refers to a fragment, a device-tree source, a module patch or a keyring by a
//! short name. An overlay tree has no name and is found by its layer. The rules that turn
//! both into paths along the search path are here, each stated once.
//!
//! [`BuildAssets::resolve`] applies all of them to one resolved build. `build` compiles
//! from the value it returns, and `affected` records the same lookups to learn what a
//! change to the tree affects. The two therefore agree about what a build reads.
//!
//! Every path is as absolute as the search path is.

use crate::error::ConfigError;
use crate::loader::ConfigRoot;
use crate::model::ResolvedBuild;
use std::path::PathBuf;

/// Every file and directory of the config tree that a build's stages read.
///
/// The lock's own siblings are not in it. Neither are the archive keyrings, because a build
/// can be given another copy of one ([`archive_keyring`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildAssets {
    /// The kernel's config fragments, in merge order. Empty for a kernel that is not
    /// compiled.
    pub fragments: Vec<PathBuf>,
    /// The board's own device-tree sources, in the order the device lists them.
    pub device_dts: Vec<PathBuf>,
    /// Each out-of-tree module's local patches, in apply order, keyed by module name.
    pub kmod_local_patches: Vec<(String, Vec<PathBuf>)>,
    /// The signing keyring of each of the image's apt sources, in the same order as
    /// [`ResolvedImage::apt_sources`](crate::ResolvedImage::apt_sources).
    pub apt_keyrings: Vec<PathBuf>,
    /// The overlay trees laid in before any package is installed, in merge order.
    pub preinstall_overlays: Vec<PathBuf>,
    /// The overlay trees laid in after every package, in merge order.
    pub overlays: Vec<PathBuf>,
}

impl BuildAssets {
    /// Find every asset of `build` along the search path of `root`.
    ///
    /// A build that makes no image has no overlay trees and no apt sources.
    ///
    /// # Errors
    ///
    /// [`ConfigError::AssetNotFound`] or [`ConfigError::AptKeyringNotVendored`] for a file
    /// that a layer uses and no root has, and [`ConfigError::KeyringOutsideTree`] for a
    /// keyring that links out of the tree. The keyrings' contents are not checked here.
    pub fn resolve(root: &ConfigRoot, build: &ResolvedBuild) -> Result<Self, ConfigError> {
        let mut apt_keyrings = Vec::new();
        for source in build.image.iter().flat_map(|i| &i.apt_sources) {
            let keyring = apt_source_keyring(root, &source.signed_by)?.ok_or_else(|| {
                ConfigError::AptKeyringNotVendored {
                    apt_source: source.name.clone(),
                    keyring: source.signed_by.clone(),
                }
            })?;
            apt_keyrings.push(keyring);
        }
        let overlays = |stage| match build.produces_image() {
            true => overlay_dirs(root, build, stage),
            false => Vec::new(),
        };
        Ok(Self {
            fragments: fragment_paths(root, build)?,
            device_dts: device_dts_paths(root, build)?,
            kmod_local_patches: kmod_local_patches(root, build)?,
            apt_keyrings,
            preinstall_overlays: overlays(OverlayStage::PreInstall),
            overlays: overlays(OverlayStage::Customize),
        })
    }
}

/// The error for a file that a layer uses and no root has.
fn not_found(what: &str, rel: &str) -> ConfigError {
    ConfigError::AssetNotFound {
        what: what.to_string(),
        path: rel.to_string(),
    }
}

/// Resolve a build's kernel fragment names to `fragments/<name>.config` paths along the
/// config search path. A missing one is an error.
///
/// An overlay can ship the fragments for a device or kernel that it adds. The copy with
/// the highest precedence wins.
pub fn fragment_paths(
    root: &ConfigRoot,
    build: &ResolvedBuild,
) -> Result<Vec<PathBuf>, ConfigError> {
    // A distro kernel merges no fragments — Debian defines its config — so it resolves
    // to an empty list rather than an error.
    let Some(kernel) = build.image.as_ref().and_then(|i| i.kernel.compiled()) else {
        return Ok(Vec::new());
    };
    let mut paths = Vec::new();
    for name in &kernel.config_fragments {
        let rel = format!("fragments/{name}.config");
        let path = root
            .find_asset(&rel)
            .ok_or_else(|| not_found("fragment", &rel))?;
        paths.push(path);
    }
    Ok(paths)
}

/// Resolve a build's `device_dts` entries to files along the config search path. A missing
/// one is an error.
///
/// Resolution has checked that each entry is a relative `.dts` or `.dtsi` path inside the
/// tree. An overlay commonly ships them for a device that it adds, and the copy with the
/// highest precedence wins.
pub fn device_dts_paths(
    root: &ConfigRoot,
    build: &ResolvedBuild,
) -> Result<Vec<PathBuf>, ConfigError> {
    let mut paths = Vec::new();
    for rel in &build.device_dts {
        let path = root
            .find_asset(rel)
            .ok_or_else(|| not_found("device_dts source", rel))?;
        paths.push(path);
    }
    Ok(paths)
}

/// Resolve each kmod's own `local_patches` to files along the config search path, keyed by
/// kmod name and in the order they apply.
///
/// Each entry is a bare file name in `kmods/<name>/patches/`, which resolution has checked.
/// A patch is therefore beside the driver that needs it, and an overlay that ships the same
/// path replaces it. A kmod with no `local_patches` has an empty list.
pub fn kmod_local_patches(
    root: &ConfigRoot,
    build: &ResolvedBuild,
) -> Result<Vec<(String, Vec<PathBuf>)>, ConfigError> {
    let kmods = build
        .image
        .as_ref()
        .map(|i| i.device_kmods.as_slice())
        .unwrap_or(&[]);
    let mut out = Vec::with_capacity(kmods.len());
    for kmod in kmods {
        let mut paths = Vec::with_capacity(kmod.local_patches.len());
        for file in &kmod.local_patches {
            let rel = format!("kmods/{}/patches/{file}", kmod.name);
            let path = root
                .find_asset(&rel)
                .ok_or_else(|| not_found(&format!("kmod '{}' local_patch", kmod.name), &rel))?;
            paths.push(path);
        }
        out.push((kmod.name.clone(), paths));
    }
    Ok(out)
}

/// The directory vendored apt keyrings live in, relative to a config root. The
/// boundary [`apt_source_keyring`] enforces, and the place its messages and
/// [`archive_keyring`]'s point an operator at.
pub const KEYRING_DIR: &str = "blobs/keyrings";

/// Resolve one apt source's `signed_by` to the vendored keyring it refers to, or `None`
/// if no root along the config search path ships it.
///
/// The value is a bare file name. Resolution refuses a separator or a dot segment with
/// [`ConfigError::AptSourceBadField`], so the string cannot point out of the keyring
/// directory. This checks that a symlink does not either: the canonical file must be inside
/// some root's `blobs/keyrings/`. A third-party repository is verified against this file, so
/// a link in the tree must not make an arbitrary host file its trust anchor. A path that
/// leaves the directory is an error, and never falls back to the host.
///
/// The keyring directory of every root is allowed, because an overlay can vendor a keyring
/// for a repository it adds. The Debian archive keyring is different:
/// [`find_trust_anchor`](ConfigRoot::find_trust_anchor) accepts only the shipped one.
pub fn apt_source_keyring(
    root: &ConfigRoot,
    signed_by: &str,
) -> Result<Option<PathBuf>, ConfigError> {
    let rel = format!("{KEYRING_DIR}/{signed_by}");
    let Some(path) = root.find_asset(&rel) else {
        return Ok(None);
    };
    let canonical = path
        .canonicalize()
        .map_err(|e| ConfigError::io(path.display(), e))?;
    let contained = root.search_paths().iter().any(|base| {
        base.join(KEYRING_DIR)
            .canonicalize()
            .map(|dir| canonical.starts_with(dir))
            .unwrap_or(false)
    });
    if !contained {
        return Err(ConfigError::KeyringOutsideTree {
            keyring: signed_by.to_string(),
            resolved: canonical.display().to_string(),
        });
    }
    Ok(Some(path))
}

/// The vendored copy of `keyring`, which a distribution's archive is verified against
/// ([`ResolvedDistro::keyring`](crate::distro::ResolvedDistro::keyring)), or `None` if no
/// root ships it.
///
/// Unlike a third-party source's, it comes from the shipped root alone unless
/// `allow_overlay` is set. See [`find_trust_anchor`](ConfigRoot::find_trust_anchor).
///
/// # Errors
///
/// [`ConfigError::OverlayTrustAnchor`] when an overlay ships one and `allow_overlay` is
/// not set.
pub fn archive_keyring(
    root: &ConfigRoot,
    keyring: &str,
    allow_overlay: bool,
) -> Result<Option<PathBuf>, ConfigError> {
    root.find_trust_anchor(format!("{KEYRING_DIR}/{keyring}"), allow_overlay)
}

/// Overlay directories for a build's rootfs, in merge order.
///
/// The order is the base, the distro, the SoC, the boot method, the loader, the device
/// lineage, then each feature.
///
/// Each layer is expanded along the config search path, with the shipped copy first. A copy
/// of the same tree in an overlay comes right after it and wins, as an overlay's layer
/// values do. A directory that does not exist adds nothing.
///
/// The distro is the one that the build's suite resolved to ([`ResolvedBuild::distro`]). Its
/// tree has what that distribution's network and services need and the shared base cannot
/// assume. It comes before the hardware, so a board's file wins over it.
///
/// The device adds one tree for each entry in its
/// [`device_lineage`](ResolvedBuild::device_lineage), base-most first. A variant board
/// therefore inherits the files of the board it extends and can replace any of them, as with
/// its TOML keys. A device that extends nothing adds one tree.
///
/// The two hardware layers can also have an [`OVERLAY_NONFREE`] tree. It comes directly after
/// their own, and a [`libre`](crate::ResolvedImage::libre) build leaves it out.
///
/// `stage` selects when the trees are laid into the rootfs ([`OverlayStage`]).
pub fn overlay_dirs(root: &ConfigRoot, b: &ResolvedBuild, stage: OverlayStage) -> Vec<PathBuf> {
    let dir = stage.dir_name();
    // A hardware layer contributes its own tree, then — unless this build is libre —
    // its vendored-blob tree, so a board's own file still wins over what it extends.
    let libre = b.image.as_ref().is_some_and(|i| i.libre);
    let hardware = |prefix: String| {
        let mut trees = vec![format!("{prefix}/{dir}")];
        if !libre && stage == OverlayStage::Customize {
            trees.push(format!("{prefix}/{OVERLAY_NONFREE}"));
        }
        trees
    };
    let mut rels = vec![
        format!("base/{dir}"),
        format!("distros/{}/{dir}", b.distro.name),
    ];
    rels.extend(hardware(format!("socs/{}", b.soc.as_str())));
    rels.push(format!("boot-methods/{}/{dir}", b.boot_method.as_str()));
    if let Some(loader) = b.image.as_ref().and_then(|i| i.loader.as_ref()) {
        rels.push(format!("loaders/{}/{dir}", loader.loader().as_str()));
    }
    for device in &b.device_lineage {
        rels.extend(hardware(format!("devices/{device}")));
    }
    for feature in b.image.iter().flat_map(|i| &i.features) {
        rels.push(format!("features/{feature}/{dir}"));
    }
    rels.iter()
        .flat_map(|rel| root.find_asset_all(rel))
        .collect()
}

/// The tree in which a SoC or device layer vendors nonfree firmware, which is files that
/// Debian does not package.
///
/// It goes into the rootfs exactly like that layer's `overlay/`. A
/// [`libre`](crate::ResolvedImage::libre) image leaves it out, because its kernel could not
/// load the files. In a tree of their own the blobs are one directory to audit, and a libre
/// build cannot miss one through a misspelled path.
///
/// Only the customize stage has one. A driver that binds real hardware reads its firmware
/// long after the initramfs has finished, so nothing needs a blob before the packages.
pub const OVERLAY_NONFREE: &str = "overlay-nonfree";

/// The name of every overlay tree a layer directory can have.
pub const OVERLAY_TREES: [&str; 3] = ["overlay-pre", "overlay", OVERLAY_NONFREE];

/// When a layer's overlay tree is laid into the rootfs.
///
/// Most config belongs after the packages, where it wins over the files they shipped. That
/// is [`Customize`](OverlayStage::Customize), the `overlay/` tree.
///
/// [`PreInstall`](OverlayStage::PreInstall), the `overlay-pre/` tree, is for config that a
/// package's own maintainer scripts read while they run. A file that comes later is too
/// late, because the package has already acted. Three things need it:
///
/// - `depthcharge-tools` registers a kernel hook that signs and flashes a ChromeOS kernel
///   partition. With no config present, the hook looks for that partition on the build
///   host's own disks. Its config, with `enable-system-hooks = False`, must exist before the
///   package does.
/// - The initramfs settings (`MODULES=list`) must come before the kernel package. Without
///   them the first initramfs is built with `MODULES=most`, which is three times the size
///   that fits the signed payload.
/// - The service user must own Jellyfin's `/etc/jellyfin/encoding.xml`, which the server
///   rewrites at every start. That uid is allocated when the package is installed, so an
///   overlay cannot assign it. `jellyfin-server.postinst` changes the owner of the whole
///   directory, and that covers a file laid in beforehand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayStage {
    /// `overlay-pre/`, laid in before any package is installed.
    PreInstall,
    /// `overlay/`, laid in after every package, so it wins over package files.
    Customize,
}

impl OverlayStage {
    /// The layer subdirectory this stage reads.
    fn dir_name(self) -> &'static str {
        match self {
            OverlayStage::PreInstall => "overlay-pre",
            OverlayStage::Customize => "overlay",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Overrides;
    use crate::testsupport::{image_of, repo_dir, repo_root};
    use crate::{resolve_device, resolve_recipe};

    /// What `build` and `affected` both read: every kind of asset, found in one call.
    #[test]
    fn a_build_with_every_kind_of_asset_resolves_them_all() {
        let root = repo_root();
        let build = resolve_recipe(&root, "h96-max-m9/media-accel", &Overrides::default());
        let assets = BuildAssets::resolve(&root, &build.unwrap()).unwrap();
        assert!(!assets.fragments.is_empty());
        assert!(!assets.kmod_local_patches.is_empty());
        assert!(!assets.overlays.is_empty());

        // A bootloader-only build reads no overlay tree and no apt keyring.
        let build = resolve_recipe(&root, "turing-rk1/util", &Overrides::default()).unwrap();
        let assets = BuildAssets::resolve(&root, &build).unwrap();
        assert!(assets.overlays.is_empty() && assets.preinstall_overlays.is_empty());
        assert!(assets.apt_keyrings.is_empty());
    }

    #[test]
    fn the_overlay_tree_names_are_the_ones_a_build_looks_for() {
        for stage in [OverlayStage::PreInstall, OverlayStage::Customize] {
            assert!(OVERLAY_TREES.contains(&stage.dir_name()));
        }
    }

    /// Resolution limits `signed_by` to a bare file name, so the string cannot aim the
    /// lookup out of `blobs/keyrings/`. A symlink can, and that is the half checked
    /// here: a link inside the keyring directory pointing at a host file is refused
    /// rather than silently becoming the trust anchor a third-party repo is verified
    /// against.
    #[test]
    fn a_keyring_symlinked_out_of_the_keyring_directory_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let root_dir = tmp.path().join("config");
        std::fs::create_dir_all(root_dir.join(KEYRING_DIR)).unwrap();
        std::fs::create_dir_all(root_dir.join("devices")).unwrap();
        std::fs::write(root_dir.join("base.toml"), "").unwrap();

        // A key elsewhere on the host, and a link to it planted in the keyring dir.
        let outside = tmp.path().join("elsewhere");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("attacker.gpg"), b"KEY").unwrap();
        std::os::unix::fs::symlink(
            outside.join("attacker.gpg"),
            root_dir.join(KEYRING_DIR).join("vendor.gpg"),
        )
        .unwrap();

        let root = ConfigRoot::new(&root_dir);
        let err = apt_source_keyring(&root, "vendor.gpg")
            .expect_err("a keyring resolving outside the keyring directory must fail")
            .to_string();
        assert!(
            err.contains("outside") && err.contains("vendor.gpg"),
            "the failure names the escape and the keyring, got: {err}"
        );

        // A real file in the same place resolves — containment refuses the link, not
        // the directory.
        std::fs::remove_file(root_dir.join(KEYRING_DIR).join("vendor.gpg")).unwrap();
        std::fs::write(root_dir.join(KEYRING_DIR).join("vendor.gpg"), b"KEY").unwrap();
        assert_eq!(
            apt_source_keyring(&root, "vendor.gpg").unwrap(),
            Some(root_dir.join(KEYRING_DIR).join("vendor.gpg"))
        );

        // A keyring no root ships is absent, not an escape: the caller that needs it
        // says so, naming the source that asked.
        assert_eq!(apt_source_keyring(&root, "absent.gpg").unwrap(), None);
    }

    /// A config root whose overlay adds `h96-max-m9-variant`, a device that extends
    /// the shipped H96 and states nothing but its identity.
    ///
    /// The variant is synthetic rather than shipped because the thing under test is
    /// the `extends` merge itself, which must hold whether or not the tree happens to
    /// ship a variant board at the time. The `TempDir` is returned so the caller keeps
    /// the overlay alive for the length of the test.
    fn root_with_variant() -> (tempfile::TempDir, ConfigRoot) {
        let overlay = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(overlay.path().join("devices")).unwrap();
        std::fs::write(
            overlay.path().join("devices/h96-max-m9-variant.toml"),
            "extends     = \"h96-max-m9\"\n\
             description = \"H96 MAX M9 variant, for the extends contract\"\n\
             hostname    = \"h96-max-m9-variant\"\n",
        )
        .unwrap();
        let root = ConfigRoot::with_overlays(repo_dir(), [overlay.path().to_path_buf()]).unwrap();
        (overlay, root)
    }

    /// The distro's tree is the tree of the distribution the suite resolved to, and it
    /// stacks between the base and the hardware. Debian's dhcpcd needs a resolv.conf
    /// that Ubuntu's systemd-resolved manages as a symlink, so either tree on the other
    /// distribution would break its name resolution.
    #[test]
    fn the_suite_picks_the_distro_overlay_tree() {
        let root = repo_root();
        let forky = resolve_recipe(&root, "turing-rk1/forky", &Overrides::default()).unwrap();
        let dirs = overlay_dirs(&root, &forky, OverlayStage::Customize);
        let position = |tree: &std::path::Path| {
            dirs.iter()
                .position(|d| d == tree)
                .unwrap_or_else(|| panic!("{} is missing from {dirs:?}", tree.display()))
        };
        let debian = root
            .find_asset("distros/debian/overlay")
            .expect("Debian ships a customize tree");
        let base = root.find_asset("base/overlay").unwrap();
        let soc = root.find_asset("socs/rk3588/overlay").unwrap();
        assert!(position(&base) < position(&debian));
        assert!(position(&debian) < position(&soc));
        assert!(debian.join("etc/resolv.conf").is_file());
        assert!(!dirs.iter().any(|d| d.ends_with("distros/ubuntu/overlay")));

        // An Ubuntu suite takes Ubuntu's tree instead. A variant board serves resolute
        // here, so the assertion gets to the shipped tree through real resolution.
        let overlay = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(overlay.path().join("devices")).unwrap();
        std::fs::write(
            overlay.path().join("devices/turing-rk1-resolute.toml"),
            "extends          = \"turing-rk1\"\n\
             description      = \"Turing RK1 on Ubuntu, for the distro overlay\"\n\
             hostname         = \"turing-rk1\"\n\
             supported_suites = [\"resolute\"]\n\
             default_suite    = \"resolute\"\n",
        )
        .unwrap();
        let root = ConfigRoot::with_overlays(repo_dir(), [overlay.path().to_path_buf()]).unwrap();
        let b = resolve_device(&root, "turing-rk1-resolute", &Overrides::default()).unwrap();
        assert_eq!(b.distro.name, "ubuntu");
        let dirs = overlay_dirs(&root, &b, OverlayStage::Customize);
        let ubuntu = root
            .find_asset("distros/ubuntu/overlay")
            .expect("Ubuntu ships a customize tree");
        assert!(dirs.contains(&ubuntu), "{dirs:?}");
        assert!(ubuntu.join("etc/netplan/50-boot2deb.yaml").is_file());
        assert!(!ubuntu.join("etc/resolv.conf").exists());
        assert!(!dirs.iter().any(|d| d.ends_with("distros/debian/overlay")));
    }

    #[test]
    fn a_variant_board_lays_in_the_overlay_of_what_it_extends() {
        // The failure this guards is silent and total: a device's overlay tree is found
        // by its *name*, so a variant that ships no tree of its own would get none at
        // all -- no driver tuning, no services, no keymaps -- and still build a
        // plausible image.
        let (_overlay, root) = root_with_variant();
        let variant = resolve_device(&root, "h96-max-m9-variant", &Overrides::default()).unwrap();
        assert_eq!(variant.device_lineage, ["h96-max-m9", "h96-max-m9-variant"]);

        let dirs = overlay_dirs(&root, &variant, OverlayStage::Customize);
        let base_tree = root
            .find_asset("devices/h96-max-m9/overlay")
            .expect("the extended board ships an overlay tree");
        assert!(
            dirs.contains(&base_tree),
            "the extended board's overlay tree is missing from {dirs:?}"
        );

        // The tree contains the files whose absence produced a verbose console and a
        // dead 5 GHz band on this board; name one so the assertion is about reaching
        // real config, not about a directory existing.
        assert!(base_tree.join("etc/modprobe.d/aic8800.conf").is_file());

        // Ordering is the whole contract: what a device extends comes *before* it, so a
        // variant can override a file rather than lose to it. The parent ships the only
        // tree here, so the check is that it precedes where the variant's would sit.
        let parent_at = dirs.iter().position(|d| d == &base_tree).unwrap();
        assert!(
            dirs[..parent_at]
                .iter()
                .all(|d| !d.ends_with("devices/h96-max-m9-variant/overlay")),
            "the variant's own tree must not precede what it extends"
        );

        // And a device that extends nothing still contributes exactly its own tree, so
        // the no-inheritance case is not a special case.
        let base = resolve_device(&root, "h96-max-m9", &Overrides::default()).unwrap();
        assert_eq!(base.device_lineage, ["h96-max-m9"]);
        let base_dirs = overlay_dirs(&root, &base, OverlayStage::Customize);
        assert!(base_dirs.contains(&base_tree));
        assert!(
            !base_dirs
                .iter()
                .any(|d| d.ends_with("devices/h96-max-m9-variant/overlay")),
            "a board must not pick up its variant's tree"
        );
    }

    #[test]
    fn jellyfin_clears_the_ffmpeg_argument_that_outranks_its_configured_encoder() {
        // Another silent-at-build, fatal-at-boot one. `jellyfin-server` puts
        // `--ffmpeg=/usr/lib/jellyfin-ffmpeg/ffmpeg` on the service command line, the
        // `jellyfin` feature declines to install the package owning that path, and
        // Jellyfin reads the command line *before* `<EncoderAppPath>` — so without this
        // tree the seeded encoding.xml is never consulted and the server throws
        // `Failed to find valid ffmpeg` during startup. The build cannot notice: the
        // overlay is found by path, and a misplaced one contributes nothing.
        let root = repo_root();
        let b = resolve_recipe(&root, "turing-rk1/jellyfin-forky", &Overrides::default()).unwrap();
        let dirs = overlay_dirs(&root, &b, OverlayStage::Customize);

        let tree = root
            .find_asset("features/jellyfin/overlay")
            .expect("the jellyfin feature ships a customize tree");
        assert!(
            dirs.contains(&tree),
            "the jellyfin feature's overlay tree is missing from {dirs:?}"
        );

        // Both halves, because either alone is inert: the drop-in only orders a file
        // that has to exist, and the file is only read because the drop-in points to it.
        let dropin = tree.join("etc/systemd/system/jellyfin.service.d/no-bundled-ffmpeg.conf");
        let env = tree.join("etc/default/jellyfin-encoder");
        let dropin_text = std::fs::read_to_string(&dropin).expect("the drop-in is a real file");
        let env_text = std::fs::read_to_string(&env).expect("the env file is a real file");
        assert!(
            dropin_text.contains("EnvironmentFile=/etc/default/jellyfin-encoder"),
            "the drop-in must point at {env:?}"
        );
        assert!(
            env_text.contains(r#"JELLYFIN_FFMPEG_OPT="""#),
            "the argument must be cleared, not repointed -- a path here would outrank \
             the dashboard's own FFmpeg path field"
        );

        // It has to be an `EnvironmentFile=`. systemd applies environment files after
        // `Environment=` whatever order they appear in, so an `Environment=` line would
        // lose to /etc/default/jellyfin and the drop-in would do nothing at all.
        assert!(
            !dropin_text.contains("\nEnvironment="),
            "an Environment= line loses to /etc/default/jellyfin"
        );

        // The glue feature supplies the value the cleared argument falls through to, so
        // the two have to agree on the encoder path or the server still dies.
        let encoding = root
            .find_asset("features/jellyfin-rockchip/overlay-pre")
            .expect("the glue feature ships a pre-install tree")
            .join("etc/jellyfin/encoding.xml");
        let encoding_text = std::fs::read_to_string(&encoding).expect("the seed is a real file");
        assert!(
            encoding_text.contains("<EncoderAppPath>/opt/ffmpeg-rk/bin/ffmpeg</EncoderAppPath>"),
            "the seeded encoder path is what the cleared argument falls through to"
        );
    }

    #[test]
    fn every_veyron_initramfs_leaves_the_hardware_database_out() {
        // Silent the other way round: a hook that is never collected, or that is installed
        // without its execute bit (mkinitramfs skips those without a word), costs
        // nothing at build time and puts udev's hardware database back into the signed
        // payload, about 1.7 MB of the stock 16 MiB limit.
        use std::os::unix::fs::PermissionsExt;
        let root = repo_root();
        let family = root
            .find_asset("socs/rk3288/overlay-pre")
            .expect("the SoC layer ships a pre-install tree");
        let hook = family.join("etc/initramfs-tools/hooks/boot2deb-drop-hwdb");
        let mode = std::fs::metadata(&hook)
            .expect("the hook is a real file")
            .permissions()
            .mode();
        assert!(mode & 0o111 != 0, "{hook:?} is not executable ({mode:o})");
        let body = std::fs::read_to_string(&hook).unwrap();
        assert!(
            body.contains(r#"rm -f "${DESTDIR}/usr/lib/udev/hwdb.bin""#),
            "{hook:?} no longer removes the database from the initramfs tree"
        );

        for device in [
            "asus-c201",
            "asus-c201-libreboot",
            "asus-c100p",
            "asus-chromebit-cs10",
        ] {
            let b = resolve_device(&root, device, &Overrides::default()).unwrap();
            assert!(
                overlay_dirs(&root, &b, OverlayStage::PreInstall).contains(&family),
                "{device} does not collect the RK3288 pre-install tree"
            );
        }
    }

    #[test]
    fn every_veyron_panic_hook_is_reachable_from_its_cmdline() {
        // initramfs-tools' panic() reboots on a `panic=` cmdline word *without* running
        // scripts/panic, so that one word silences the breadcrumb on every failed boot
        // while the board still reboots as if all were well. The timeout has to reach the
        // kernel as a sysctl, and the hook has to do the reboot the word would have.
        use crate::model::ResolvedBoot;
        use std::os::unix::fs::PermissionsExt;
        let root = repo_root();
        let family = root
            .find_asset("socs/rk3288/overlay-pre")
            .expect("the SoC layer ships a pre-install tree");
        let hook = family.join("etc/initramfs-tools/scripts/panic/boot2deb-breadcrumb");
        let mode = std::fs::metadata(&hook)
            .expect("the hook is a real file")
            .permissions()
            .mode();
        assert!(mode & 0o111 != 0, "{hook:?} is not executable ({mode:o})");
        let body = std::fs::read_to_string(&hook).unwrap();
        assert!(
            body.contains("/proc/sys/kernel/panic") && body.contains("reboot -f"),
            "{hook:?} no longer reboots after the kernel's panic timeout"
        );

        for device in [
            "asus-c201",
            "asus-c201-libreboot",
            "asus-c100p",
            "asus-chromebit-cs10",
        ] {
            let b = resolve_device(&root, device, &Overrides::default()).unwrap();
            let ResolvedBoot::Depthcharge(boot) = &b.boot else {
                panic!("{device} is not a depthcharge board");
            };
            let words: Vec<&str> = boot.cmdline.split_whitespace().collect();
            assert!(
                !words.iter().any(|w| w.starts_with("panic=")),
                "{device}'s cmdline {:?} skips every initramfs panic hook",
                boot.cmdline
            );
            assert!(
                words.contains(&"sysctl.kernel.panic=30"),
                "{device}'s cmdline {:?} sets no panic timeout",
                boot.cmdline
            );
        }
    }

    #[test]
    fn a_libre_build_lays_in_no_vendored_blob() {
        // The failure this guards is the one that matters most on this axis and is the
        // least visible: an image advertised as free that quietly contains two Broadcom
        // blobs. Nothing at build time would complain — the files copy fine and the
        // kernel simply never reads them — so the only place it can be caught is here.
        let root = repo_root();
        let blobs = root
            .find_asset("socs/rk3288/overlay-nonfree")
            .expect("the SoC layer vendors the BCM4354 firmware");
        for blob in ["BCM4354.hcd", "brcmfmac4354-sdio.txt"] {
            assert!(blobs.join("usr/lib/firmware/brcm").join(blob).is_file());
        }

        // The blobbed kernel gets them, directly after the tree they belong beside.
        let ov = |kernel: &str| Overrides {
            kernel: Some(kernel.to_string()),
            ..Default::default()
        };
        let blobbed = resolve_device(&root, "asus-c201", &ov("rk3288-mainline-7.4")).unwrap();
        let dirs = overlay_dirs(&root, &blobbed, OverlayStage::Customize);
        assert!(dirs.contains(&blobs), "blobs missing from {dirs:?}");
        let soc = root.find_asset("socs/rk3288/overlay").unwrap();
        assert_eq!(
            dirs.iter().position(|d| d == &blobs),
            dirs.iter().position(|d| d == &soc).map(|i| i + 1),
            "the nonfree tree stacks directly after its own layer's"
        );

        // The libre kernel gets neither the tree nor the package — and still gets the
        // layer's ordinary overlay, so this is a gate and not a lost SoC layer.
        let libre = resolve_device(&root, "asus-c201", &ov("rk3288-libre-7.4")).unwrap();
        assert!(image_of(&libre).libre);
        let dirs = overlay_dirs(&root, &libre, OverlayStage::Customize);
        assert!(!dirs.contains(&blobs), "a libre image contains {blobs:?}");
        assert!(dirs.contains(&soc));
        assert!(!image_of(&libre)
            .rootfs_packages
            .contains(&"firmware-brcm80211".to_string()));
        // The Free firmware is not gated with it: an AR9271 adapter is the only way
        // onto a network here, so its firmware has to be on the image.
        assert!(image_of(&libre)
            .rootfs_packages
            .contains(&"firmware-ath9k-htc".to_string()));
    }

    #[test]
    fn a_variant_board_inherits_the_kmods_of_what_it_extends() {
        // The same failure shape as the overlay tree, one layer over: a variant that
        // states only its identity has to get its Wi-Fi through `extends`. If it did
        // not, the variant would build a plausible image with no wlan0 at all and
        // nothing would say so.
        let (_overlay, root) = root_with_variant();
        let base = resolve_device(&root, "h96-max-m9", &Overrides::default()).unwrap();
        let variant = resolve_device(&root, "h96-max-m9-variant", &Overrides::default()).unwrap();
        assert_eq!(
            image_of(&base).device_kmods,
            image_of(&variant).device_kmods,
            "the variant's kmods must be exactly what it extends"
        );
        assert_eq!(
            image_of(&base)
                .device_kmods
                .iter()
                .map(|k| k.name.as_str())
                .collect::<Vec<_>>(),
            ["aic8800"]
        );
    }

    #[test]
    fn a_variant_board_inherits_the_patch_series_of_what_it_extends() {
        // `device_patch_series` is the field that contains the H96's NPU series, and a
        // variant silently losing it would build a kernel whose `rocket` driver has no
        // RK3576 support compiled in -- an image that boots fine and has no /dev/accel.
        let (_overlay, root) = root_with_variant();
        let series = |name: &str| {
            image_of(&resolve_device(&root, name, &Overrides::default()).unwrap())
                .kernel
                .patch_series()
                .to_vec()
        };
        let base = series("h96-max-m9");
        assert_eq!(base, series("h96-max-m9-variant"));
        assert!(
            base.iter().any(|p| p == "rk3576-npu"),
            "the H96 has its NPU series on the device layer: {base:?}"
        );
    }

    #[test]
    fn kmod_local_patches_resolve_under_the_kmods_tree_in_apply_order() {
        // A local patch is a bare filename resolved against the *kmod's* directory, not
        // the device's — so a second board naming the same kmod reads the same shims
        // rather than reaching into another board's folder. The paths must come out
        // absolute: the kmod stage applies them with `git -C <driver_tree> apply`.
        let root = repo_root();
        let build = resolve_device(&root, "h96-max-m9", &Overrides::default()).unwrap();
        let resolved = kmod_local_patches(&root, &build).unwrap();
        let (name, paths) = resolved.first().expect("the H96 has one kmod");
        assert_eq!(name, "aic8800");
        let names: Vec<&str> = paths
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "0001-quiet-log-level.patch",
                "0002-quiet-bare-printk.patch",
                "0003-suspend-quiesce-sdio.patch"
            ]
        );
        assert!(paths.iter().all(|p| p.is_absolute() && p.is_file()));
        assert!(paths
            .iter()
            .all(|p| p.parent().unwrap().ends_with("kmods/aic8800/patches")));
    }
}
