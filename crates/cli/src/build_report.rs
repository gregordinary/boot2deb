//! `resolve`'s report for a person: a [`ResolvedBuild`] as one labeled line for each axis.
//!
//! [`print_build`] prints the sections in the order a reader checks them. They are the
//! device and its hardware, the kernel, the rootfs, the image, the boot method and the
//! sources. Each section is a function of its own, and prints nothing for an axis the build
//! does not have.

use boot2deb_core::hex::short;
use boot2deb_core::model::{
    Bl31, BootMethodLayer, LoaderLayer, ResolvedBoot, ResolvedBuild, ResolvedCompiledKernel,
    ResolvedDepthchargeBoot, ResolvedImage, ResolvedKernel, ResolvedLoader, ResolvedRkbinBoot,
    ResolvedRpiBoot, SocLayer,
};
use boot2deb_core::{ConfigError, ConfigRoot};

/// The layers [`print_build`] describes a build's hardware with. A resolved build names
/// each, and only the layer has its description.
pub(crate) struct Described {
    soc: SocLayer,
    boot_method: BootMethodLayer,
    /// `None` where the build has no loader.
    loader: Option<LoaderLayer>,
}

impl Described {
    /// The layers `build` was resolved from.
    pub(crate) fn load(root: &ConfigRoot, build: &ResolvedBuild) -> Result<Self, ConfigError> {
        let loader = build.image.as_ref().and_then(|i| i.loader.as_ref());
        Ok(Described {
            soc: root.soc(build.soc)?,
            boot_method: root.boot_method(build.boot_method)?,
            loader: loader.map(|l| root.loader(l.loader())).transpose()?,
        })
    }
}

/// Render a [`ResolvedBuild`] as the `resolve` command's human report: every axis
/// of the build point, in the order a reader checks them (device, hardware, kernel,
/// rootfs, image, sources).
///
/// A u-boot-only build reports the axes it does not have once, in words, and then
/// omits their lines entirely. Resolution keeps device defaults in those fields
/// that no node ever reads, so printing them would show an image size and a hostname
/// for an artifact that has neither — and a blank locale line reads as a bug rather
/// than as an axis that does not exist here.
///
/// `layers` gives the SoC, the boot method and the loader their descriptions.
/// `kernel_config` is the digest of a compiled kernel's configuration inputs, which the
/// caller reads from the config tree, printed beside the fragments it covers. The u-boot
/// package's digest is computed here from the build alone, and printed after the boot
/// method's lines.
pub(crate) fn print_build(b: &ResolvedBuild, layers: &Described, kernel_config: Option<&str>) {
    let image = b.image.as_ref();
    println!("device       : {} — {}", b.device, b.description);
    println!(
        "arch / soc   : {} / {} — {}",
        b.arch, b.soc, layers.soc.description
    );
    println!(
        "boot method  : {} — {}",
        b.boot_method,
        layers.boot_method.description()
    );
    if image.is_none() {
        println!("deliverable  : u-boot only — no kernel, suite, rootfs, or image");
    }
    match image.map(|i| &i.kernel) {
        Some(ResolvedKernel::Compiled(k)) => print_compiled_kernel(k, kernel_config),
        Some(ResolvedKernel::Distro(k)) => {
            println!("kernel       : {} (distro-package)", k.id);
            println!(
                "  package    : {} (version pinned in the package manifest)",
                k.package
            );
        }
        // Stated once above; a second "(none)" here would be noise.
        None => {}
    }
    if let Some(i) = image {
        println!("suite        : {} ({})", i.suite, b.distro.name);
    }
    // The archive the cross and packaging roots provision from, only where it is not the
    // build's own: a distribution that publishes only the board's architecture.
    if b.host_distro != b.distro {
        println!(
            "host roots   : {} {} (the cross and packaging roots)",
            b.host_distro.name,
            b.host_distro.release().suite
        );
    }
    // Which suite's `dpkg` archives this build's `.deb`s. Printed only where it is not
    // the image's own — that is the common case and would just restate the line above.
    // Where it differs, it is the only suite this build has, and it decides both which
    // root gets provisioned and the artifact-cache key of every `.deb` archived in it.
    if image.map(|i| i.suite.as_str()) != Some(b.packaging_suite.as_str()) {
        println!(
            "packaged by  : {} (the device default — this deliverable resolves no suite \
             of its own)",
            b.packaging_suite
        );
    }
    if let Some(i) = image {
        print_rootfs(i);
    }
    // The layout is read on both paths: it decides whether the bootloader is written
    // into the image's raw gap or emitted as its own file.
    println!("layout       : {}", b.layout);
    if let Some(i) = image {
        print_disk(i, layers.loader.as_ref());
        print_system(i);
        print_device_tree(b);
    }
    // The boot section is the boot method's, and the methods have nothing in common to
    // print: one compiles a bootloader out of blobs and writes it into a raw gap, one
    // signs a kernel into a partition the firmware picks by its bits, and one formats a
    // FAT volume the GPU firmware reads its configuration from.
    match &b.boot {
        ResolvedBoot::RockchipRkbin(boot) => print_rockchip_boot(b, boot),
        ResolvedBoot::Depthcharge(boot) => print_depthcharge_boot(boot),
        ResolvedBoot::RpiFirmware(boot) => print_rpi_boot(boot),
    }
    // The modules the initramfs must contain, SoC first and then the board's. A build
    // that lists none leaves the choice to initramfs-tools, and prints nothing here.
    if let Some(i) = image.filter(|i| !i.initramfs_modules.is_empty()) {
        println!(
            "initramfs    : {} module(s): {}",
            i.initramfs_modules.len(),
            i.initramfs_modules.join(", ")
        );
    }
    println!("cross-compile: {}", b.cross_compile);
    let Some(i) = image else {
        return;
    };
    print_sources(i);
    // The layers' selftest expectations, one count per declaring layer: the
    // checks themselves live on the image (`/etc/boot2deb/selftest.d/`), so the
    // resolve report says who expects how much rather than repeating every line.
    if !i.expectations.is_empty() {
        let groups = i
            .expectations
            .iter()
            .map(|g| format!("{}-{} ({})", g.scope.as_str(), g.name, g.expect.len()))
            .collect::<Vec<_>>()
            .join(", ");
        println!("expectations : {groups}");
    }
    // Last, and as sentences rather than a field: what this point does *not* do is
    // not an axis of the build, it is what the axes above add up to leaving out.
    if !b.caveats.is_empty() {
        println!("caveats      :");
        for c in &b.caveats {
            println!("  - {c}");
        }
    }
}

/// A compiled kernel: its source, and the inputs its configuration is made from. A distro
/// kernel has neither, and is described by the package that installs it.
fn print_compiled_kernel(k: &ResolvedCompiledKernel, config: Option<&str>) {
    println!(
        "kernel       : {} ({}, base {})",
        k.id, k.flavor, k.base_defconfig
    );
    println!("  track      : {}", k.track.as_deref().unwrap_or("-"));
    println!(
        "  series     : {}",
        if k.patch_series.is_empty() {
            "none".to_string()
        } else {
            k.patch_series.join(", ")
        }
    );
    println!("  fragments  : {}", k.config_fragments.join(", "));
    // The digest a lock records for these inputs, so a reader can hold the
    // config tree against `[kernel] config_sha256` without building.
    if let Some(digest) = config {
        println!("  config     : sha256 {digest}");
    }
    // The libre axis is a *subtraction* from the image — no nonfree firmware,
    // `main` alone in apt — so the resolve output is where a reader can see it
    // was applied. Printed only when it is on: the ordinary build is the one
    // that needs no remark.
    if k.libre {
        println!("  libre      : yes — no nonfree firmware; apt offers main only");
    }
}

/// What the rootfs is made from: its features, packages, repositories and vendored `.deb`s.
fn print_rootfs(i: &ResolvedImage) {
    println!(
        "features     : {}",
        if i.features.is_empty() {
            "-".to_string()
        } else {
            i.features.join(", ")
        }
    );
    println!("rootfs pkgs  : {}", i.rootfs_packages.join(", "));
    if !i.apt_sources.is_empty() {
        println!(
            "apt sources  : {}",
            i.apt_sources
                .iter()
                .map(|s| format!("{} ({})", s.name, s.uri))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    if !i.extra_debs.is_empty() {
        println!(
            "extra debs   : {}",
            i.extra_debs
                .iter()
                .map(|d| format!("{} ({})", d.locator_label(), short(&d.sha256)))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
}

/// How the image boots its kernel, its size, and the data volumes first boot sets up.
fn print_disk(i: &ResolvedImage, loader: Option<&LoaderLayer>) {
    // A board whose firmware loads the kernel itself has no loader, and prints none.
    if let Some(layer) = loader {
        println!(
            "loader       : {} — {}",
            layer.loader(),
            layer.description()
        );
    }
    if let Some(ResolvedLoader::Efi(efi)) = &i.loader {
        println!(
            "  esp        : {}, with GRUB at /EFI/BOOT/{} and the DTB at /dtb/{}",
            efi.esp_size, efi.arch.removable_file, efi.dtb
        );
    }
    println!("image size   : {}", i.image_size);
    // Printed only when the build declares one: a line reading "none" on every
    // other board would imply an axis most images have no opinion about. Each
    // entry shows the disk it looks for, so the operator can see what first boot
    // will and will not touch before flashing.
    for v in &i.data_volumes {
        let source = match &v.match_ {
            boot2deb_core::datavolume::VolumeMatch::Kind(k) => k.as_str().to_string(),
            boot2deb_core::datavolume::VolumeMatch::Device(d) => d.clone(),
        };
        let create = match v.create {
            boot2deb_core::datavolume::CreatePolicy::IfBlank => "create if blank",
            boot2deb_core::datavolume::CreatePolicy::Never => "never create",
        };
        println!(
            "data volume  : {} on {source} -> {} ({}, {create})",
            v.label,
            v.mount,
            v.fstype.fstab_type()
        );
    }
}

/// What the running system is set up as, and who can reach it.
fn print_system(i: &ResolvedImage) {
    println!("hostname     : {}", i.hostname);
    println!(
        "locale       : {} (generated: {})",
        i.locale,
        i.locales_generate.join(", ")
    );
    println!("timezone     : {}", i.timezone);
    // Naming the source on the empty case rather than printing nothing: "no servers
    // configured" and "no time source" look identical otherwise, and only the
    // first is true.
    println!(
        "ntp servers  : {}",
        if i.ntp_servers.is_empty() {
            format!("(distribution default, through {})", i.time_client)
        } else {
            i.ntp_servers.join(", ")
        }
    );
    // A headless board has no keymap and prints none — an empty line would suggest
    // the setting exists and was left blank, when in fact Debian's default is what
    // ships.
    if let Some(k) = &i.keymap {
        let mut km = k.layout.clone();
        if !k.variant.is_empty() {
            km.push_str(&format!(" ({})", k.variant));
        }
        println!("keymap       : {km} [{}]", k.model);
    }
    // Who can reach the finished image, on one line. The key count rather than the
    // keys: a single line stays scannable, and the keys themselves are in the
    // recipe the reader just resolved.
    let keys = match i.ssh_authorized_keys.len() {
        0 => "no ssh keys".to_string(),
        1 => "1 ssh key".to_string(),
        n => format!("{n} ssh keys"),
    };
    println!(
        "access       : sudo {}, {}, {keys}",
        i.sudo,
        describe_first_boot_password(&i.first_boot_password),
    );
    // The groups are the account's hardware reach, and unlike the keys they are a
    // union across the layers rather than something the reader can find in one
    // file — so print the resolved set itself, not a count.
    println!(
        "groups       : {}",
        if i.groups.is_empty() {
            "login group only".to_string()
        } else {
            i.groups.join(", ")
        }
    );
}

/// The device tree the image boots with, and the board's own kernel arguments.
fn print_device_tree(b: &ResolvedBuild) {
    println!("dtb          : {}", b.kernel_dtb);
    // Only a board with its own (not-yet-upstream) device tree has sources to
    // show; an upstream-DTB board would print an empty line for nothing.
    if !b.device_dts.is_empty() {
        println!("device dts   : {}", b.device_dts.join(", "));
    }
    // Extra kernel arguments only where the board declares them.
    if !b.kernel_cmdline.is_empty() {
        println!("cmdline extra: {}", b.kernel_cmdline);
    }
}

/// A Rockchip bootloader: the u-boot tree, the firmware packed with it, and where each part
/// is on the disk.
fn print_rockchip_boot(b: &ResolvedBuild, boot: &ResolvedRkbinBoot) {
    println!(
        "u-boot       : {} ({})",
        boot.uboot_ref, boot.uboot_defconfig
    );
    println!(
        "u-boot series: {}",
        boot.uboot_series.as_deref().unwrap_or("none (pristine)")
    );
    match &boot.bl31 {
        Bl31::Rkbin { file } => println!("bl31         : rkbin {file}"),
        Bl31::Tfa(src) => println!(
            "bl31         : tf-a {} (PLAT={}, {})",
            src.git_ref, src.plat, src.git
        ),
    }
    match &boot.rkbin.tpl {
        Some(tpl) => println!("ddr init     : rkbin {tpl}"),
        None => println!("ddr init     : u-boot's own TPL"),
    }
    if let Some(bl32) = &boot.rkbin.bl32 {
        println!("rkbin bl32   : {bl32}");
    }
    println!(
        "offsets      : idbloader {}, u-boot.itb {}, partitions {}",
        boot.offsets.idbloader, boot.offsets.uboot_itb, boot.offsets.partitions
    );
    // The digest a lock records for the u-boot package's configuration inputs,
    // so a reader can hold the config tree against `[uboot] config_sha256`
    // without building.
    if let Some(digest) = boot2deb_engine::build::uboot::config_digest(b) {
        println!("u-boot config: sha256 {digest}");
    }
}

/// A ChromeOS kernel partition, which the board's own firmware loads.
fn print_depthcharge_boot(boot: &ResolvedDepthchargeBoot) {
    println!("board profile: {}", boot.board);
    println!(
        "kernel part  : {} @ {} (priority {} tries {} successful {} -> flags {:#018x})",
        boot.kpart.size,
        boot.kpart.offset,
        boot.kpart.priority,
        boot.kpart.tries,
        boot.kpart.successful,
        boot.kpart.flags
    );
    println!("cmdline      : {} (root= derived from fstab)", boot.cmdline);
    println!("offsets      : rootfs {}", boot.rootfs_offset);
    println!(
        "initramfs    : COMPRESS={} (the slot's budget chooses it)",
        boot.initramfs_compress.as_str()
    );
}

/// The FAT volume a Raspberry Pi's GPU firmware boots from.
fn print_rpi_boot(boot: &ResolvedRpiBoot) {
    println!(
        "boot volume  : {} @ {} (MBR, mounted at {})",
        boot.boot_size,
        boot.partition_offset,
        boot2deb_core::model::FIRMWARE_MOUNT_POINT
    );
    println!(
        "gpu firmware : {} ({} {}, {}/)",
        boot.gpu_firmware.files.join(", "),
        boot.gpu_firmware.upstream.git,
        boot.gpu_firmware.upstream.git_ref,
        boot.gpu_firmware.upstream.dir
    );
    if !boot.config_txt.is_empty() {
        println!("config.txt   : {}", boot.config_txt.join("; "));
    }
}

/// The source trees that the media-accel stack and the features' applications compile from.
fn print_sources(i: &ResolvedImage) {
    // Media-accel source trees print only when the build compiles the stack; a base
    // build reports it plainly instead of empty source lines.
    match (i.userspace.is_empty(), &i.ffmpeg) {
        (false, Some(ff)) => {
            // One line per tree this build compiles — which trees appear is itself the
            // useful signal, since it says what this SoC's stack is made of and which
            // optional trees the build asked for.
            for tree in &i.userspace {
                println!("{:<13}: {} ({})", tree.name, tree.git, tree.git_ref);
            }
            println!("ffmpeg base  : {} ({})", ff.base.git, ff.base.git_ref);
            if let Some(rk) = &ff.rockchip {
                println!("ffmpeg rk    : {} ({})", rk.git, rk.git_ref);
            }
        }
        _ => println!("media-accel  : none (no feature builds the transcode stack)"),
    }
    // Each application a feature compiles from source, with what its build is made
    // from: the tree, the series, and for a `dotnet-deb` build the packaging tree and
    // the SDK. Nothing prints for a build that compiles none.
    for app in &i.apps {
        println!("app          : {} {} ({})", app.name, app.git, app.git_ref);
        if !app.patch_series.is_empty() {
            println!("  series     : {}", app.patch_series.join(", "));
        }
        let boot2deb_core::model::AppBuild::DotnetDeb(d) = &app.build;
        println!(
            "  packaging  : {} ({})",
            d.packaging.git, d.packaging.git_ref
        );
        println!("  sdk        : .NET {}", d.sdk.version);
        println!("  deb        : {} (replaces the archive's)", app.deb);
    }
}

/// A resolved first-boot password in a phrase, for the `access` line: the generated
/// length, or a supplied hash's scheme and fingerprint, then what the first login does.
/// Never the hash.
fn describe_first_boot_password(password: &boot2deb_core::model::FirstBootPassword) -> String {
    use boot2deb_core::model::PasswordSource;
    let source = match &password.source {
        PasswordSource::Generated { length } => {
            format!("{length}-char generated first-boot password")
        }
        PasswordSource::Supplied { hash } => format!(
            "supplied first-boot password ({}, {})",
            hash.scheme(),
            hash.fingerprint()
        ),
    };
    format!(
        "{source}, {}",
        boot2deb_core::model::expiry_phrase(password.expire)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `resolve`'s access line gives the generated length, or the supplied hash's scheme
    /// and fingerprint, never the hash.
    #[test]
    fn the_access_line_describes_the_password_without_its_hash() {
        use boot2deb_core::crypthash::CryptHash;
        use boot2deb_core::model::{FirstBootPassword, PasswordSource};
        const HASH: &str =
            "$y$j9T$gvKlIol.znHQIkCtXFT1S0$.30Z0ypfuSvsVWCFep4UYIalkRvfBr.AlJ7HbK6P8a3";
        assert_eq!(
            describe_first_boot_password(&FirstBootPassword {
                source: PasswordSource::Generated { length: 12 },
                expire: true,
            }),
            "12-char generated first-boot password, expires at first login"
        );
        let hash = CryptHash::parse(HASH).unwrap();
        let line = describe_first_boot_password(&FirstBootPassword {
            source: PasswordSource::Supplied { hash: hash.clone() },
            expire: false,
        });
        assert_eq!(
            line,
            format!(
                "supplied first-boot password (yescrypt, {}), does not expire",
                hash.fingerprint()
            )
        );
        assert!(!line.contains("gvKlIol"), "{line}");
    }
}
